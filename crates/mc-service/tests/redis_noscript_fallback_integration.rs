//! `FencedRedisClient::store_meeting_state` EVALSHA -> EVAL fallback on a
//! `NOSCRIPT` reply.
//!
//! The fallback hinges on classifying the server's `-NOSCRIPT` error reply via
//! `redis::ErrorKind`, whose shape changed across redis-rs majors (0.x
//! `ErrorKind::NoScriptError`, 1.x `ErrorKind::Server(ServerErrorKind::NoScript)`).
//! A compile fix alone can't show the classification still matches, so these
//! tests drive the real client against a minimal in-process RESP server that
//! answers `EVALSHA` with whatever reply the test chooses and records every
//! command it receives.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::{Arc, Mutex};

use mc_service::redis::client::FencedRedisClient;
use mc_service::redis::lua_scripts::FENCED_HSET;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

type Commands = Arc<Mutex<Vec<Vec<String>>>>;

/// Reads one RESP array-of-bulk-strings command; `None` on EOF.
async fn read_command<R: AsyncBufReadExt + Unpin>(reader: &mut R) -> Option<Vec<String>> {
    let mut line = String::new();
    if reader.read_line(&mut line).await.ok()? == 0 {
        return None;
    }
    let count: usize = line.trim_end().strip_prefix('*')?.parse().ok()?;
    let mut args = Vec::with_capacity(count);
    for _ in 0..count {
        line.clear();
        reader.read_line(&mut line).await.ok()?;
        let len: usize = line.trim_end().strip_prefix('$')?.parse().ok()?;
        let mut buf = vec![0u8; len + 2]; // payload + CRLF
        reader.read_exact(&mut buf).await.ok()?;
        buf.truncate(len);
        args.push(String::from_utf8(buf).ok()?);
    }
    Some(args)
}

/// Upper-cased command name (first RESP argument).
fn command_name(cmd: &[String]) -> String {
    cmd.first()
        .map(|c| c.to_ascii_uppercase())
        .unwrap_or_default()
}

/// Starts a fake Redis that replies `evalsha_reply` to `EVALSHA`, `:1` (the
/// fenced-HSET success code) to `EVAL`, and `+OK` to anything else (connection
/// setup such as `CLIENT SETINFO`). Returns its URL and the command log.
async fn fake_redis(evalsha_reply: &'static str) -> (String, Commands) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("redis://{}", listener.local_addr().unwrap());
    let commands: Commands = Arc::default();
    let log = Arc::clone(&commands);
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let log = Arc::clone(&log);
            tokio::spawn(async move {
                let (read, mut write) = stream.into_split();
                let mut reader = BufReader::new(read);
                while let Some(cmd) = read_command(&mut reader).await {
                    let reply = match command_name(&cmd).as_str() {
                        "EVALSHA" => evalsha_reply,
                        "EVAL" => ":1\r\n",
                        _ => "+OK\r\n",
                    };
                    log.lock().unwrap().push(cmd);
                    if write.write_all(reply.as_bytes()).await.is_err() {
                        return;
                    }
                }
            });
        }
    });
    (url, commands)
}

/// The script-invocation commands the server saw, in order.
fn script_commands(commands: &Commands) -> Vec<Vec<String>> {
    commands
        .lock()
        .unwrap()
        .iter()
        .filter(|c| matches!(command_name(c).as_str(), "EVALSHA" | "EVAL"))
        .cloned()
        .collect()
}

const FIELDS: &[(&str, &str)] = &[("status", "active"), ("host", "mc-1")];

/// Args after the script/sha: numkeys, both keys, generation, field/value pairs.
fn expected_tail() -> Vec<String> {
    [
        "2",
        "meeting:m-1:generation",
        "meeting:m-1:state",
        "7",
        "status",
        "active",
        "host",
        "mc-1",
    ]
    .map(String::from)
    .to_vec()
}

#[tokio::test]
async fn store_meeting_state_falls_back_to_eval_on_noscript() {
    let (url, commands) = fake_redis("-NOSCRIPT No matching script. Please use EVAL.\r\n").await;
    let client = FencedRedisClient::new_plaintext_for_tests(&url)
        .await
        .unwrap();

    client
        .store_meeting_state("m-1", 7, FIELDS)
        .await
        .expect("NOSCRIPT must fall back to EVAL, not surface as an error");

    let sent = script_commands(&commands);
    assert_eq!(sent.len(), 2, "expected EVALSHA then EVAL, got {sent:?}");

    let sha = redis::Script::new(FENCED_HSET).get_hash().to_string();
    let mut evalsha = vec!["EVALSHA".to_string(), sha];
    evalsha.extend(expected_tail());
    assert_eq!(sent[0], evalsha);

    let mut eval = vec!["EVAL".to_string(), FENCED_HSET.to_string()];
    eval.extend(expected_tail());
    assert_eq!(sent[1], eval);
}

#[tokio::test]
async fn store_meeting_state_uses_cached_script_without_eval() {
    let (url, commands) = fake_redis(":1\r\n").await;
    let client = FencedRedisClient::new_plaintext_for_tests(&url)
        .await
        .unwrap();

    client.store_meeting_state("m-1", 7, FIELDS).await.unwrap();

    let sent = script_commands(&commands);
    assert_eq!(
        sent.len(),
        1,
        "cached script must not re-send EVAL: {sent:?}"
    );
    assert_eq!(sent[0][0], "EVALSHA");
}

#[tokio::test]
async fn store_meeting_state_other_error_does_not_fall_back() {
    let (url, commands) = fake_redis("-ERR something else\r\n").await;
    let client = FencedRedisClient::new_plaintext_for_tests(&url)
        .await
        .unwrap();

    let result = client.store_meeting_state("m-1", 7, FIELDS).await;

    assert!(result.is_err(), "a non-NOSCRIPT error must surface");
    let sent = script_commands(&commands);
    assert_eq!(sent.len(), 1, "only NOSCRIPT may trigger EVAL: {sent:?}");
    assert_eq!(sent[0][0], "EVALSHA");
}

// ---------------------------------------------------------------------------
// The production constructor: TLS, with the server verified (ADR-0041 §5).
// ---------------------------------------------------------------------------

mod tls {
    use super::read_command;
    use axum::serve::Listener as _;
    use common::tls::testing::{TestCa, TlsFiles};
    use common::tls::{TlsListener, ALPN_HTTP};
    use mc_service::redis::client::FencedRedisClient;
    use tokio::io::{AsyncWriteExt, BufReader};

    /// A fake Redis behind TLS that answers `+OK` to everything, presenting
    /// `cert_names`. Returns its port and the CA bundle file it chains to.
    async fn tls_fake_redis(cert_names: &[&str]) -> (u16, std::path::PathBuf, tempfile::TempDir) {
        let ca = TestCa::new();
        let dir = tempfile::tempdir().unwrap();
        let files = TlsFiles::write(dir.path(), &ca.server_cert(cert_names), ca.ca_pem());
        let mut listener = TlsListener::bind(
            "127.0.0.1:0".parse().unwrap(),
            files.identity(None).server_config(ALPN_HTTP).unwrap(),
            None,
        )
        .await
        .unwrap();
        let port = listener.local_addr().port();
        tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await;
                tokio::spawn(async move {
                    let (read, mut write) = tokio::io::split(stream);
                    let mut reader = BufReader::new(read);
                    while read_command(&mut reader).await.is_some() {
                        if write.write_all(b"+OK\r\n").await.is_err() {
                            return;
                        }
                    }
                });
            }
        });
        (port, files.bundle_path(), dir)
    }

    /// The server's certificate chains to the bundle and names the host in
    /// the URL: the client connects.
    #[tokio::test]
    async fn connects_to_a_server_it_can_verify() {
        let (port, bundle, _dir) = tls_fake_redis(&["localhost"]).await;
        FencedRedisClient::new(
            &format!("rediss://localhost:{port}"),
            bundle.to_str().unwrap(),
        )
        .await
        .expect("a verified TLS connection");
    }

    /// A certificate for another name, a CA the bundle does not hold, a
    /// plaintext URL and a missing bundle are each refused.
    #[tokio::test]
    async fn refuses_a_server_it_cannot_verify() {
        // Right CA, wrong name: the server is some OTHER internal service.
        let (port, bundle, _dir) = tls_fake_redis(&["gc-service.dark-tower"]).await;
        let wrong_name = FencedRedisClient::new(
            &format!("rediss://localhost:{port}"),
            bundle.to_str().unwrap(),
        )
        .await;
        assert!(wrong_name.is_err(), "a certificate for another name");

        // Right name, but the client trusts a different CA (and only that CA:
        // no system or web roots stand in).
        let (port, _bundle, _dir) = tls_fake_redis(&["localhost"]).await;
        let other_ca_dir = tempfile::tempdir().unwrap();
        let other_ca = TestCa::new();
        let other = TlsFiles::write(
            other_ca_dir.path(),
            &other_ca.server_cert(&["localhost"]),
            other_ca.ca_pem(),
        );
        let unknown_ca = FencedRedisClient::new(
            &format!("rediss://localhost:{port}"),
            other.bundle_path().to_str().unwrap(),
        )
        .await;
        assert!(unknown_ca.is_err(), "a certificate from an unknown CA");

        // A plaintext URL is refused before anything is dialled.
        let (port, bundle, _dir) = tls_fake_redis(&["localhost"]).await;
        let plaintext = FencedRedisClient::new(
            &format!("redis://localhost:{port}"),
            bundle.to_str().unwrap(),
        )
        .await;
        assert!(plaintext.is_err(), "a redis:// URL");

        // No bundle, no connection.
        let missing = FencedRedisClient::new(
            &format!("rediss://localhost:{port}"),
            "/nonexistent/ca-bundle.pem",
        )
        .await;
        assert!(missing.is_err(), "a missing CA bundle");
    }
}
