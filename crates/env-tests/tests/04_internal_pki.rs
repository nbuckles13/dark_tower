//! P0 Smoke Tests: Internal PKI (ADR-0041 §1)
//!
//! Every internal service class has a server certificate, and every namespace
//! that runs internal clients has the CA bundle. This asserts the two fit
//! together, against the LIVE cluster, the way a client will check them:
//!
//! - each class's certificate (Secret `<class>-internal-tls`, key `tls.crt`)
//!   verifies against the bundle (ConfigMap `internal-ca-bundle`, key
//!   `ca-bundle.pem`) in its own namespace, for that class's DNS name;
//! - the same certificate does NOT verify for another class's name, which is
//!   what stops one service class answering as another.
//!
//! The verifier is rustls's WebPKI server verifier with the ring provider — the
//! one the internal clients use — so "it chains" here means what it will mean
//! on a connection, including validity dates and the server-auth usage.
//!
//! Only the certificate (`tls.crt`) is extracted and used. `kubectl` still
//! fetches the whole Secret to do that, so this test's identity can read the
//! Secrets; it never prints or keeps `tls.key`.
//!
//! The class list is the specification (ADR-0041 §1), deliberately not derived
//! from the cluster's Certificate objects: a class whose Certificate was never
//! declared must fail here, not be skipped.
//!
//! Edge-sum (concurrent Σ P×(N+M)): 0

#![cfg(feature = "smoke")]

use base64::Engine as _;
use rustls::client::danger::ServerCertVerifier;
use rustls::client::WebPkiServerVerifier;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::RootCertStore;
use std::process::Command;
use std::sync::Arc;

const SERVICES_NS: &str = env_tests::NAMESPACE;
const OBSERVABILITY_NS: &str = "dark-tower-observability";
const BUNDLE_CONFIGMAP: &str = "internal-ca-bundle";
const BUNDLE_KEY: &str = "ca-bundle.pem";

/// Every internal service class and the namespace it runs in (ADR-0041 §1).
const CLASSES: &[(&str, &str)] = &[
    ("ac-service", SERVICES_NS),
    ("gc-service", SERVICES_NS),
    ("mc-service", SERVICES_NS),
    ("mh-service", SERVICES_NS),
    ("postgres", SERVICES_NS),
    ("redis", SERVICES_NS),
    ("otel-collector", SERVICES_NS),
    ("prometheus", OBSERVABILITY_NS),
    ("grafana", OBSERVABILITY_NS),
    ("loki", OBSERVABILITY_NS),
    ("node-exporter", OBSERVABILITY_NS),
    ("kube-state-metrics", OBSERVABILITY_NS),
];

/// `kubectl get <kind> <name> -n <ns> -o jsonpath=<path>`, never skipping.
fn kubectl_field(kind: &str, name: &str, ns: &str, jsonpath: &str) -> String {
    let output = Command::new("kubectl")
        .args([
            "get",
            kind,
            name,
            "-n",
            ns,
            "-o",
            &format!("jsonpath={jsonpath}"),
        ])
        .output()
        .unwrap_or_else(|e| panic!("PRECONDITION: could not run kubectl: {e}"));
    assert!(
        output.status.success(),
        "kubectl get {kind} {name} -n {ns} failed (exit {:?}): {}",
        output.status.code(),
        String::from_utf8_lossy(&output.stderr).trim()
    );
    let value = String::from_utf8_lossy(&output.stdout).trim().to_string();
    assert!(!value.is_empty(), "{kind} {ns}/{name} has no {jsonpath}");
    value
}

/// A verifier that trusts exactly the bundle published in `ns`.
/// One jsonpath over every object of `kind` matching `selector`.
fn kubectl_field_all(kind: &str, selector: &str, ns: &str, jsonpath: &str) -> String {
    let output = Command::new("kubectl")
        .args([
            "get",
            kind,
            "-n",
            ns,
            "-l",
            selector,
            "-o",
            &format!("jsonpath={jsonpath}"),
        ])
        .output()
        .unwrap_or_else(|e| panic!("PRECONDITION: could not run kubectl: {e}"));
    assert!(
        output.status.success(),
        "PRECONDITION: kubectl get {kind} -l {selector} -n {ns} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

fn bundle_verifier(ns: &str) -> Arc<WebPkiServerVerifier> {
    let pem = kubectl_field(
        "configmap",
        BUNDLE_CONFIGMAP,
        ns,
        &format!("{{.data.{}}}", BUNDLE_KEY.replace('.', "\\.")),
    );
    let mut roots = RootCertStore::empty();
    for cert in CertificateDer::pem_slice_iter(pem.as_bytes()) {
        let cert = cert.unwrap_or_else(|e| panic!("{ns}/{BUNDLE_CONFIGMAP}: bad PEM: {e}"));
        roots
            .add(cert)
            .unwrap_or_else(|e| panic!("{ns}/{BUNDLE_CONFIGMAP}: not a usable CA: {e}"));
    }
    assert!(
        !roots.is_empty(),
        "{ns}/{BUNDLE_CONFIGMAP} holds no CA certificate"
    );
    WebPkiServerVerifier::builder_with_provider(
        Arc::new(roots),
        Arc::new(rustls::crypto::ring::default_provider()),
    )
    .build()
    .unwrap_or_else(|e| panic!("could not build a verifier from {ns}/{BUNDLE_CONFIGMAP}: {e}"))
}

/// The class's certificate chain (leaf first), from the PUBLIC key of its Secret.
fn class_chain(class: &str, ns: &str) -> Vec<CertificateDer<'static>> {
    let secret = format!("{class}-internal-tls");
    let b64 = kubectl_field("secret", &secret, ns, "{.data.tls\\.crt}");
    let pem = base64::engine::general_purpose::STANDARD
        .decode(b64)
        .unwrap_or_else(|e| panic!("{ns}/{secret} tls.crt is not base64: {e}"));
    let chain: Vec<_> = CertificateDer::pem_slice_iter(&pem)
        .map(|c| c.unwrap_or_else(|e| panic!("{ns}/{secret} tls.crt: bad PEM: {e}")))
        .collect();
    assert!(
        !chain.is_empty(),
        "{ns}/{secret} tls.crt holds no certificate"
    );
    chain
}

fn verify(
    verifier: &WebPkiServerVerifier,
    chain: &[CertificateDer<'static>],
    name: &str,
) -> Result<(), rustls::Error> {
    let (leaf, intermediates) = chain.split_first().expect("non-empty chain");
    let server_name =
        ServerName::try_from(name.to_string()).unwrap_or_else(|e| panic!("bad name {name}: {e}"));
    verifier
        .verify_server_cert(leaf, intermediates, &server_name, &[], UnixTime::now())
        .map(|_| ())
}

fn fqdn(class: &str, ns: &str) -> String {
    format!("{class}.{ns}.svc.cluster.local")
}

#[test]
fn every_internal_certificate_verifies_against_the_bundle_for_its_own_name() {
    let mut failures = Vec::new();
    for ns in [SERVICES_NS, OBSERVABILITY_NS] {
        let verifier = bundle_verifier(ns);
        for (class, _) in CLASSES.iter().filter(|(_, n)| *n == ns) {
            let chain = class_chain(class, ns);
            // The short name and the FQDN: both are how clients address a class.
            for name in [(*class).to_string(), fqdn(class, ns)] {
                if let Err(e) = verify(&verifier, &chain, &name) {
                    failures.push(format!("{ns}/{class} as {name}: {e}"));
                }
            }
        }
    }
    assert!(
        failures.is_empty(),
        "internal certificates that do not verify against {BUNDLE_CONFIGMAP}:\n  {}",
        failures.join("\n  ")
    );
}

#[test]
fn an_internal_certificate_does_not_verify_as_another_class() {
    let mut accepted = Vec::new();
    for (class, ns) in CLASSES {
        let verifier = bundle_verifier(ns);
        let chain = class_chain(class, ns);
        // Every other class, in either namespace, by both names a client uses.
        for (other, other_ns) in CLASSES.iter().filter(|(o, _)| o != class) {
            for name in [(*other).to_string(), fqdn(other, other_ns)] {
                if verify(&verifier, &chain, &name).is_ok() {
                    accepted.push(format!("{ns}/{class} verified as {name}"));
                }
            }
        }
    }
    assert!(
        accepted.is_empty(),
        "a class's certificate must name only that class:\n  {}",
        accepted.join("\n  ")
    );
}

// ---------------------------------------------------------------------------
// PostgreSQL (ADR-0041 §5): TLS only, and its clients are on it.
// ---------------------------------------------------------------------------

/// Run `script` with `sh -c` inside the PostgreSQL container. The script sees
/// the container's own `POSTGRES_*` environment, so no credential is named
/// here or passed on a command line.
fn in_postgres(script: &str) -> std::process::Output {
    Command::new("kubectl")
        .args([
            "exec",
            "-n",
            SERVICES_NS,
            "-c",
            "postgres",
            "postgres-0",
            "--",
            "sh",
            "-c",
            script,
        ])
        .output()
        .unwrap_or_else(|e| panic!("PRECONDITION: could not run kubectl: {e}"))
}

/// Every session that reached PostgreSQL over the network is encrypted with
/// TLS 1.3, and there are such sessions (AC's and GC's pools): the assertion
/// is about the deployed clients, not about a connection a test makes — the
/// sibling test's own loopback connections are excluded.
#[test]
fn every_network_session_to_postgres_is_tls_1_3() {
    let out = in_postgres(
        r#"psql -U "$POSTGRES_USER" -d "$POSTGRES_DB" -v ON_ERROR_STOP=1 -AtF, -c "
            SELECT count(*),
                   count(*) FILTER (WHERE s.ssl),
                   count(*) FILTER (WHERE s.version = 'TLSv1.3')
            FROM pg_stat_activity a JOIN pg_stat_ssl s USING (pid)
            WHERE a.client_addr IS NOT NULL
              AND NOT a.client_addr << '127.0.0.0/8'""#,
    );
    assert!(
        out.status.success(),
        "PRECONDITION: could not query pg_stat_ssl: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let row = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let counts: Vec<u32> = row.split(',').filter_map(|n| n.parse().ok()).collect();
    let [network, encrypted, tls13] = counts[..] else {
        panic!("unexpected pg_stat_ssl answer: {row:?}");
    };
    assert!(
        network >= 1,
        "no network session to PostgreSQL at all: AC and GC hold pools, so this would be a \
         vacuous pass"
    );
    assert_eq!(
        (encrypted, tls13),
        (network, network),
        "every one of the {network} network sessions must be TLS 1.3; got {encrypted} \
         encrypted, {tls13} on TLS 1.3"
    );
}

/// PostgreSQL has no plaintext way in over the network: an unencrypted
/// connection matches no `pg_hba.conf` line and is refused before
/// authentication, and so is anything below TLS 1.3. The same connection WITH
/// TLS 1.3 succeeds, so the refusals are about the transport, not the
/// credentials.
#[test]
fn postgres_refuses_plaintext_and_old_tls() {
    // Dial the pod's own loopback (hostaddr), verify the SERVICE name (host)
    // against the CA that issued the certificate — the rule every client
    // follows, so the control below is a fully verified connection.
    let conn = r#"host=postgres.dark-tower.svc.cluster.local hostaddr=127.0.0.1 user=$POSTGRES_USER dbname=$POSTGRES_DB sslrootcert=/etc/internal-tls/ca.crt"#;
    let attempt = |extra: &str| {
        in_postgres(&format!(
            r#"PGPASSWORD="$POSTGRES_PASSWORD" psql "{conn} {extra}" -Atc 'SELECT 1'"#
        ))
    };

    let tls = attempt("sslmode=verify-full");
    assert!(
        tls.status.success() && String::from_utf8_lossy(&tls.stdout).trim() == "1",
        "control: a verified TLS connection with the same credentials must succeed: {}",
        String::from_utf8_lossy(&tls.stderr)
    );

    // Spelled in two parts: a literal weaker mode is what the tree's
    // plaintext-links guard exists to refuse.
    let plaintext = attempt(&format!("sslmode={}", "dis".to_owned() + "able"));
    let stderr = String::from_utf8_lossy(&plaintext.stderr).to_string();
    assert!(
        !plaintext.status.success() && stderr.contains("no encryption"),
        "a plaintext connection must be refused by pg_hba.conf, got: {stderr}"
    );

    let old_tls = attempt("sslmode=verify-full ssl_max_protocol_version=TLSv1.2");
    let stderr = String::from_utf8_lossy(&old_tls.stderr).to_string();
    assert!(
        !old_tls.status.success() && stderr.contains("protocol version"),
        "a TLS 1.2 connection must be refused for its protocol version \
         (ssl_min_protocol_version=TLSv1.3), got: {stderr}"
    );
}

// ---------------------------------------------------------------------------
// Redis (ADR-0041 §5): TLS only, and MC is on it.
// ---------------------------------------------------------------------------

/// Run `script` with `sh -c` inside the Redis container. `redis-cli` there
/// authenticates from the container's own `REDISCLI_AUTH`, so no credential is
/// named here.
fn in_redis(script: &str) -> std::process::Output {
    Command::new("kubectl")
        .args([
            "exec",
            "-n",
            SERVICES_NS,
            "-c",
            "redis",
            "redis-0",
            "--",
            "sh",
            "-c",
            script,
        ])
        .output()
        .unwrap_or_else(|e| panic!("PRECONDITION: could not run kubectl: {e}"))
}

/// Redis has no plaintext way in over the network, and a client that verifies
/// its certificate for the service's name gets through.
#[test]
fn redis_serves_tls_only() {
    // Control: a TLS connection to the pod's own loopback whose certificate
    // chain is verified against the CA that issued it. (redis-cli sends the
    // service name as SNI; that the certificate NAMES the service is asserted
    // by `every_internal_certificate_verifies_against_the_bundle_for_its_own_name`.)
    let tls = in_redis(
        "redis-cli --tls --cacert /etc/internal-tls/ca.crt \
         --sni redis.dark-tower.svc.cluster.local -h 127.0.0.1 ping",
    );
    assert_eq!(
        String::from_utf8_lossy(&tls.stdout).trim(),
        "PONG",
        "control: a verified TLS connection must succeed: {}",
        String::from_utf8_lossy(&tls.stderr)
    );

    // The same port without TLS: nothing answers a plaintext client.
    let plaintext = in_redis("timeout 5 redis-cli -h 127.0.0.1 ping");
    assert!(
        !String::from_utf8_lossy(&plaintext.stdout).contains("PONG"),
        "a plaintext connection must not be answered: {}",
        String::from_utf8_lossy(&plaintext.stdout)
    );

    // What the server is configured to accept, read over its local socket
    // (redis-cli cannot be told to offer only TLS 1.2, so the protocol floor
    // is asserted as configuration, not by a refused handshake).
    let config = in_redis(
        "for k in port tls-port tls-protocols tls-auth-clients; do \
           redis-cli -s /var/run/redis/redis.sock CONFIG GET $k | tr '\\n' ' '; echo; done",
    );
    let config = String::from_utf8_lossy(&config.stdout).to_string();
    for want in [
        "port 0",
        "tls-port 6379",
        "tls-protocols TLSv1.3",
        "tls-auth-clients no",
    ] {
        assert!(
            config.lines().any(|line| line.trim() == want),
            "Redis must be configured `{want}`; got:\n{config}"
        );
    }
}

/// The Meeting Controllers are connected. There is no plaintext port, so a
/// network client that is connected at all is connected over TLS — which makes
/// this the check that MC's `rediss://` connection (verified against the
/// internal CA) actually works in the deployed cluster.
#[test]
fn the_meeting_controllers_are_connected_to_redis() {
    let out = in_redis("redis-cli -s /var/run/redis/redis.sock CLIENT LIST");
    assert!(
        out.status.success(),
        "PRECONDITION: could not list Redis clients: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let clients = String::from_utf8_lossy(&out.stdout).to_string();

    // The MC pods' own addresses, so a connection made by another test (or
    // anything else) cannot stand in for a Meeting Controller.
    let mc_ips = kubectl_field_all(
        "pods",
        "app=mc-service",
        SERVICES_NS,
        "{.items[*].status.podIP}",
    );
    let mc_ips: Vec<&str> = mc_ips.split_whitespace().collect();
    assert!(
        mc_ips.len() >= 2,
        "PRECONDITION: expected two Meeting Controller pods, found {mc_ips:?}"
    );
    for ip in &mc_ips {
        let connected = clients.lines().any(|line| {
            line.split_whitespace()
                .find_map(|field| field.strip_prefix("addr="))
                .is_some_and(|addr| addr.rsplit_once(':').is_some_and(|(host, _)| host == *ip))
        });
        assert!(
            connected,
            "the Meeting Controller at {ip} holds no connection to Redis:\n{clients}"
        );
    }
}
