//! The stack end to end over loopback, with certificates from the test CA.

#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]

use std::net::SocketAddr;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use rustls::pki_types::pem::PemObject;
use rustls::pki_types::ServerName;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::testing::{TestCa, TlsFiles};
use super::{
    connect_tls, HandshakeFailure, Material, Reloadable, Side, TlsEvent, TlsEventCallback,
    TlsListener, VerifyName, ALPN_H2,
};

const MC: &str = "mc-service.dark-tower.svc.cluster.local";
const MH: &str = "mh-service.dark-tower.svc.cluster.local";

/// Collects the events a service would turn into metrics.
#[derive(Clone, Default)]
struct Recorder(Arc<Mutex<Vec<TlsEvent>>>);

impl Recorder {
    #[allow(clippy::unnecessary_wraps)] // the shape every `on_event` parameter takes
    fn callback(&self) -> Option<TlsEventCallback> {
        Some(self.sink())
    }

    fn sink(&self) -> TlsEventCallback {
        let events = Arc::clone(&self.0);
        Arc::new(move |event| {
            events
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(event);
        })
    }

    fn events(&self) -> Vec<TlsEvent> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Wait (bounded) for an event the other side of a connection emits.
    async fn wait_for(&self, wanted: TlsEvent) {
        for _ in 0..200 {
            if self.events().contains(&wanted) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("never saw {wanted:?}; saw {:?}", self.events());
    }
}

/// An echo server presenting `files`' certificate: every accepted connection
/// gets back the first bytes it sends.
async fn echo_server(files: &TlsFiles, recorder: &Recorder) -> SocketAddr {
    let identity = files.identity(recorder.callback());
    let config = identity
        .server_config(super::ALPN_HTTP)
        .expect("server config");
    let mut listener =
        TlsListener::bind("127.0.0.1:0".parse().unwrap(), config, recorder.callback())
            .await
            .expect("bind");
    let addr = listener.local_addr();
    tokio::spawn(async move {
        loop {
            let (mut io, _) = axum::serve::Listener::accept(&mut listener).await;
            tokio::spawn(async move {
                let mut buf = [0u8; 4];
                if io.read_exact(&mut buf).await.is_ok() {
                    let _ = io.write_all(&buf).await;
                    let _ = io.shutdown().await;
                }
            });
        }
    });
    addr
}

/// Dial `addr` (an IP, as a registered pod endpoint is) expecting `service`.
async fn dial(
    files: &TlsFiles,
    addr: SocketAddr,
    service: &str,
) -> std::io::Result<tokio_rustls::client::TlsStream<tokio::net::TcpStream>> {
    let bundle = files.bundle(None);
    let config = bundle
        .client_config(&VerifyName::Service(service.to_owned()), ALPN_H2)
        .expect("client config");
    connect_tls(
        Arc::new(config),
        &addr.ip().to_string(),
        addr.port(),
        ServerName::try_from(service.to_owned()).unwrap(),
    )
    .await
}

fn failure(error: &std::io::Error) -> HandshakeFailure {
    HandshakeFailure::from_io(error)
}

#[tokio::test]
async fn a_pod_ip_is_dialled_and_verified_as_the_expected_service() {
    let ca = TestCa::new();
    let dir = tempfile::tempdir().unwrap();
    let files = TlsFiles::write(dir.path(), &ca.server_cert(&[MC]), ca.ca_pem());
    let addr = echo_server(&files, &Recorder::default()).await;

    let mut stream = dial(&files, addr, MC).await.expect("handshake");
    assert_eq!(
        stream.get_ref().1.protocol_version(),
        Some(rustls::ProtocolVersion::TLSv1_3)
    );
    stream.write_all(b"ping").await.unwrap();
    let mut reply = [0u8; 4];
    stream.read_exact(&mut reply).await.unwrap();
    assert_eq!(&reply, b"ping");
}

#[tokio::test]
async fn a_server_of_another_class_is_refused() {
    let ca = TestCa::new();
    let dir = tempfile::tempdir().unwrap();
    // The server holds a genuine MH certificate; the caller expects an MC.
    let files = TlsFiles::write(dir.path(), &ca.server_cert(&[MH]), ca.ca_pem());
    let addr = echo_server(&files, &Recorder::default()).await;

    let error = dial(&files, addr, MC)
        .await
        .expect_err("must not verify as MC");
    assert_eq!(failure(&error), HandshakeFailure::WrongName);
}

#[tokio::test]
async fn a_certificate_from_an_unknown_ca_is_refused() {
    let ca = TestCa::new();
    let other_ca = TestCa::new();
    let dir = tempfile::tempdir().unwrap();
    // Right name, wrong CA: the client's bundle trusts only `ca`.
    let files = TlsFiles::write(dir.path(), &other_ca.server_cert(&[MC]), ca.ca_pem());
    let addr = echo_server(&files, &Recorder::default()).await;

    let error = dial(&files, addr, MC).await.expect_err("must not verify");
    assert_eq!(failure(&error), HandshakeFailure::UnknownCa);
}

#[tokio::test]
async fn an_expired_certificate_is_refused() {
    let ca = TestCa::new();
    let dir = tempfile::tempdir().unwrap();
    let files = TlsFiles::write(dir.path(), &ca.expired_server_cert(&[MC]), ca.ca_pem());
    let addr = echo_server(&files, &Recorder::default()).await;

    let error = dial(&files, addr, MC).await.expect_err("must not verify");
    assert_eq!(failure(&error), HandshakeFailure::Expired);
}

#[tokio::test]
async fn a_plaintext_client_gets_nothing_and_is_counted() {
    let ca = TestCa::new();
    let dir = tempfile::tempdir().unwrap();
    let files = TlsFiles::write(dir.path(), &ca.server_cert(&[MC]), ca.ca_pem());
    let recorder = Recorder::default();
    let addr = echo_server(&files, &recorder).await;

    let mut plain = tokio::net::TcpStream::connect(addr).await.unwrap();
    plain
        .write_all(b"GET /health HTTP/1.1\r\nHost: x\r\n\r\n")
        .await
        .unwrap();
    // The server never answers in plaintext: at most a TLS alert, then EOF.
    let mut reply = Vec::new();
    let _ = plain.read_to_end(&mut reply).await;
    assert!(
        !reply.starts_with(b"HTTP/") && !reply.starts_with(b"GET "),
        "plaintext reply: {:?}",
        String::from_utf8_lossy(&reply)
    );
    recorder
        .wait_for(TlsEvent::HandshakeFailed {
            side: Side::Server,
            reason: HandshakeFailure::NotTls,
        })
        .await;
}

#[tokio::test]
async fn a_tls12_only_client_is_refused() {
    let ca = TestCa::new();
    let dir = tempfile::tempdir().unwrap();
    let files = TlsFiles::write(dir.path(), &ca.server_cert(&[MC]), ca.ca_pem());
    let addr = echo_server(&files, &Recorder::default()).await;

    let mut roots = rustls::RootCertStore::empty();
    for cert in rustls::pki_types::CertificateDer::pem_slice_iter(ca.ca_pem().as_bytes()) {
        roots.add(cert.unwrap()).unwrap();
    }
    let config = rustls::ClientConfig::builder_with_provider(super::provider())
        .with_protocol_versions(&[&rustls::version::TLS12])
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let result = connect_tls(
        Arc::new(config),
        "127.0.0.1",
        addr.port(),
        ServerName::try_from(MC).unwrap(),
    )
    .await;
    assert!(result.is_err(), "a TLS 1.2 handshake must not complete");
}

#[tokio::test]
async fn a_renewed_certificate_is_served_without_a_restart() {
    let ca = TestCa::new();
    let dir = tempfile::tempdir().unwrap();
    let files = TlsFiles::write(dir.path(), &ca.server_cert(&[MH]), ca.ca_pem());
    let recorder = Recorder::default();
    let identity = files.identity(recorder.callback());
    let config = identity.server_config(ALPN_H2).unwrap();
    let mut listener = TlsListener::bind("127.0.0.1:0".parse().unwrap(), config, None)
        .await
        .unwrap();
    let addr = listener.local_addr();
    tokio::spawn(async move {
        loop {
            let _ = axum::serve::Listener::accept(&mut listener).await;
        }
    });
    assert!(dial(&files, addr, MC).await.is_err(), "MH cert is not MC");

    // Unchanged files are not a reload.
    assert!(!identity.reload().unwrap());

    // The renewal: new certificate and key in the same files.
    files.write_cert(&ca.server_cert(&[MC]));
    assert!(identity.reload().unwrap());
    dial(&files, addr, MC)
        .await
        .expect("the same listener now serves the new certificate");

    let loaded = recorder
        .events()
        .iter()
        .filter(|e| matches!(e, TlsEvent::CertificateLoaded { .. }))
        .count();
    assert_eq!(loaded, 2, "startup and the reload: {:?}", recorder.events());
}

#[tokio::test]
async fn a_bad_renewal_keeps_the_loaded_certificate_and_is_reported() {
    let ca = TestCa::new();
    let dir = tempfile::tempdir().unwrap();
    let files = TlsFiles::write(dir.path(), &ca.server_cert(&[MC]), ca.ca_pem());
    let recorder = Recorder::default();
    let identity = files.identity(recorder.callback());
    let before = identity.not_after_unix();

    // A certificate whose key file belongs to a different certificate.
    let mismatched = ca.server_cert(&[MC]);
    std::fs::write(files.cert_path(), &mismatched.cert_pem).unwrap();
    assert!(identity.reload().is_err());

    assert_eq!(identity.not_after_unix(), before);
    assert!(recorder.events().contains(&TlsEvent::ReloadFailed {
        material: Material::Certificate
    }));
    let error = identity.reload().expect_err("still mismatched");
    assert!(
        !error.to_string().contains("PRIVATE KEY"),
        "an error must never quote key material"
    );
}

#[tokio::test]
async fn a_ca_added_to_the_bundle_is_trusted_without_a_restart() {
    let ca = TestCa::new();
    let new_ca = TestCa::new();
    let dir = tempfile::tempdir().unwrap();
    // The server already runs on the new CA; the client trusts only the old one.
    let files = TlsFiles::write(dir.path(), &new_ca.server_cert(&[MC]), ca.ca_pem());
    let addr = echo_server(&files, &Recorder::default()).await;

    let recorder = Recorder::default();
    let bundle = files.bundle(recorder.callback());
    let config = Arc::new(
        bundle
            .client_config(&VerifyName::Service(MC.to_owned()), ALPN_H2)
            .unwrap(),
    );
    let connect = |config: Arc<rustls::ClientConfig>| async move {
        connect_tls(
            config,
            "127.0.0.1",
            addr.port(),
            ServerName::try_from(MC).unwrap(),
        )
        .await
    };
    assert!(connect(Arc::clone(&config)).await.is_err());

    // Both CAs in the bundle, as during a CA rotation. The SAME client config
    // follows the bundle.
    files.write_bundle(&format!("{}{}", ca.ca_pem(), new_ca.ca_pem()));
    assert!(bundle.reload().unwrap());
    connect(config).await.expect("the added CA is trusted");
    assert!(recorder
        .events()
        .contains(&TlsEvent::CaBundleLoaded { ca_count: 2 }));

    // The old CA is dropped (rotation finished). The same config, which has
    // already connected to this server, must refuse it now: nothing is resumed
    // past the verifier.
    files.write_bundle(ca.ca_pem());
    assert!(bundle.reload().unwrap());
    let config = Arc::new(
        bundle
            .client_config(&VerifyName::Service(MC.to_owned()), ALPN_H2)
            .unwrap(),
    );
    files.write_bundle(&format!("{}{}", ca.ca_pem(), new_ca.ca_pem()));
    assert!(bundle.reload().unwrap());
    connect(Arc::clone(&config)).await.expect("trusted again");
    files.write_bundle(ca.ca_pem());
    assert!(bundle.reload().unwrap());
    assert!(
        connect(config).await.is_err(),
        "a CA removed from the bundle must stop being trusted, even on a reconnect"
    );

    // An emptied bundle is refused and the loaded one stays.
    files.write_bundle("");
    assert!(bundle.reload().is_err());
    assert!(recorder.events().contains(&TlsEvent::ReloadFailed {
        material: Material::CaBundle
    }));
}

#[tokio::test]
async fn missing_files_are_a_startup_error() {
    let dir = tempfile::tempdir().unwrap();
    let files = TlsFiles::write(dir.path(), &TestCa::new().server_cert(&[MC]), "");
    std::fs::remove_file(files.key_path()).unwrap();
    assert!(super::ServerIdentity::load(
        files.cert_path(),
        files.key_path(),
        super::DEFAULT_RELOAD_INTERVAL,
        None
    )
    .is_err());
    assert!(
        super::TrustBundle::load(files.bundle_path(), super::DEFAULT_RELOAD_INTERVAL, None)
            .is_err(),
        "an empty bundle trusts nothing and must not load"
    );
}

/// gRPC end to end: tonic server on the listener, tonic client through the
/// connector, dialling an IP and expecting a service — and a URL with the
/// `https` scheme, which is what internal gRPC endpoints carry.
#[tokio::test]
async fn grpc_runs_over_the_listener_and_the_connector() {
    use opentelemetry_proto::tonic::collector::trace::v1::trace_service_client::TraceServiceClient;
    use opentelemetry_proto::tonic::collector::trace::v1::trace_service_server::{
        TraceService, TraceServiceServer,
    };
    use opentelemetry_proto::tonic::collector::trace::v1::{
        ExportTraceServiceRequest, ExportTraceServiceResponse,
    };

    struct Collector;
    #[tonic::async_trait]
    impl TraceService for Collector {
        async fn export(
            &self,
            request: tonic::Request<ExportTraceServiceRequest>,
        ) -> Result<tonic::Response<ExportTraceServiceResponse>, tonic::Status> {
            // The peer address still reaches handlers through the TLS listener.
            assert!(request.remote_addr().is_some());
            Ok(tonic::Response::new(ExportTraceServiceResponse::default()))
        }
    }

    let ca = TestCa::new();
    let dir = tempfile::tempdir().unwrap();
    let files = TlsFiles::write(dir.path(), &ca.server_cert(&[MC]), ca.ca_pem());
    let config = files.identity(None).server_config(ALPN_H2).unwrap();
    let listener = TlsListener::bind("127.0.0.1:0".parse().unwrap(), config, None)
        .await
        .unwrap();
    let addr = listener.local_addr();
    tokio::spawn(
        tonic::transport::Server::builder()
            .add_service(TraceServiceServer::new(Collector))
            .serve_with_incoming(listener.into_incoming()),
    );

    let recorder = Recorder::default();
    let bundle = files.bundle(recorder.callback());
    let endpoint = tonic::transport::Endpoint::from_shared(format!("https://{addr}")).unwrap();

    let channel = endpoint
        .clone()
        .connect_with_connector(
            bundle
                .grpc_connector(&VerifyName::Service(MC.to_owned()))
                .unwrap(),
        )
        .await
        .expect("connect");
    TraceServiceClient::new(channel)
        .export(ExportTraceServiceRequest::default())
        .await
        .expect("rpc over TLS");

    // The same endpoint, expected to be an MH: refused, and counted.
    let before = recorder.events().len();
    let refused = endpoint
        .connect_with_connector(
            bundle
                .grpc_connector(&VerifyName::Service(MH.to_owned()))
                .unwrap(),
        )
        .await;
    assert!(refused.is_err());
    // Counted once, not once by the verifier and again by the connector.
    assert_eq!(
        recorder.events().get(before..).unwrap(),
        [TlsEvent::HandshakeFailed {
            side: Side::Client,
            reason: HandshakeFailure::WrongName,
        }]
    );
}

#[tokio::test]
async fn a_silent_server_times_out_and_is_counted() {
    // Accepts TCP and never answers the ClientHello.
    let silent = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = silent.local_addr().unwrap();
    tokio::spawn(async move {
        let mut held = Vec::new();
        loop {
            if let Ok((stream, _)) = silent.accept().await {
                held.push(stream);
            }
        }
    });
    let ca = TestCa::new();
    let dir = tempfile::tempdir().unwrap();
    let files = TlsFiles::write(dir.path(), &ca.server_cert(&[MC]), ca.ca_pem());
    let recorder = Recorder::default();
    let bundle = files.bundle(recorder.callback());
    let connector = bundle
        .grpc_connector(&VerifyName::Service(MC.to_owned()))
        .unwrap();

    tokio::time::pause();
    let result = tower::Service::call(
        &mut connector.clone(),
        format!("https://{addr}").parse().unwrap(),
    )
    .await;
    assert_eq!(result.unwrap_err().kind(), std::io::ErrorKind::TimedOut);
    assert!(recorder.events().contains(&TlsEvent::HandshakeFailed {
        side: Side::Client,
        reason: HandshakeFailure::Timeout,
    }));
}

/// The caller's own connect timeout (tonic's 5 s) is shorter than the
/// connector's and DROPS the dial mid-handshake: still one counted timeout.
#[tokio::test]
async fn a_dial_abandoned_mid_handshake_is_counted_as_a_timeout() {
    let silent = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = silent.local_addr().unwrap();
    tokio::spawn(async move {
        let mut held = Vec::new();
        loop {
            if let Ok((stream, _)) = silent.accept().await {
                held.push(stream);
            }
        }
    });
    let ca = TestCa::new();
    let dir = tempfile::tempdir().unwrap();
    let files = TlsFiles::write(dir.path(), &ca.server_cert(&[MC]), ca.ca_pem());
    let recorder = Recorder::default();
    let bundle = files.bundle(recorder.callback());
    let connector = bundle
        .grpc_connector(&VerifyName::Service(MC.to_owned()))
        .unwrap();

    let dial = tower::Service::call(
        &mut connector.clone(),
        format!("https://{addr}").parse().unwrap(),
    );
    // Long enough for TCP to connect on loopback, far short of HANDSHAKE_TIMEOUT.
    let abandoned = tokio::time::timeout(Duration::from_millis(500), dial).await;
    assert!(abandoned.is_err(), "the caller gave up first");
    let timeouts = recorder
        .events()
        .into_iter()
        .filter(|e| {
            *e == TlsEvent::HandshakeFailed {
                side: Side::Client,
                reason: HandshakeFailure::Timeout,
            }
        })
        .count();
    assert_eq!(timeouts, 1, "exactly one timeout, counted on the drop");
}

#[tokio::test]
async fn a_refused_certificate_is_counted_on_the_http_path_too() {
    let ca = TestCa::new();
    let dir = tempfile::tempdir().unwrap();
    let files = TlsFiles::write(dir.path(), &ca.server_cert(&[MH]), ca.ca_pem());
    let addr = echo_server(&files, &Recorder::default()).await;
    let recorder = Recorder::default();
    let client = files
        .bundle(recorder.callback())
        .http_client_builder(&VerifyName::Service(MC.to_owned()))
        .unwrap()
        .build()
        .unwrap();
    assert!(client.get(format!("https://{addr}/")).send().await.is_err());
    assert!(recorder.events().contains(&TlsEvent::HandshakeFailed {
        side: Side::Client,
        reason: HandshakeFailure::WrongName,
    }));
}

/// A peer that presents a service's genuine certificate without holding its
/// key: the certificate verifies, the handshake signature does not, and the
/// refusal is counted like any other.
#[tokio::test]
async fn a_replayed_certificate_without_its_key_is_refused_and_counted() {
    use rustls::pki_types::{CertificateDer, PrivateKeyDer};
    use rustls::sign::CertifiedKey;

    #[derive(Debug)]
    struct Fixed(Arc<CertifiedKey>);
    impl rustls::server::ResolvesServerCert for Fixed {
        fn resolve(&self, _: rustls::server::ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
            Some(Arc::clone(&self.0))
        }
    }

    let ca = TestCa::new();
    let genuine = ca.server_cert(&[MC]);
    let impostor = ca.server_cert(&[MH]);
    let chain: Vec<_> = CertificateDer::pem_slice_iter(genuine.cert_pem.as_bytes())
        .map(Result::unwrap)
        .collect();
    let key = PrivateKeyDer::from_pem_slice(impostor.key_pem.as_bytes()).unwrap();
    let signer = rustls::crypto::ring::sign::any_supported_type(&key).unwrap();
    // `CertifiedKey::new` does not check that the key matches: that is the point.
    let config = rustls::ServerConfig::builder_with_provider(super::provider())
        .with_protocol_versions(super::protocol_versions())
        .unwrap()
        .with_no_client_auth()
        .with_cert_resolver(Arc::new(Fixed(Arc::new(CertifiedKey::new(chain, signer)))));
    let mut listener = TlsListener::bind("127.0.0.1:0".parse().unwrap(), Arc::new(config), None)
        .await
        .unwrap();
    let addr = listener.local_addr();
    tokio::spawn(async move {
        loop {
            let _ = axum::serve::Listener::accept(&mut listener).await;
        }
    });

    let dir = tempfile::tempdir().unwrap();
    let files = TlsFiles::write(dir.path(), &genuine, ca.ca_pem());
    let recorder = Recorder::default();
    let config = files
        .bundle(recorder.callback())
        .client_config(&VerifyName::Service(MC.to_owned()), &[])
        .unwrap();
    let result = connect_tls(
        Arc::new(config),
        "127.0.0.1",
        addr.port(),
        ServerName::try_from(MC).unwrap(),
    )
    .await;
    assert!(
        result.is_err(),
        "a certificate without its key must not pass"
    );
    // Counted as a bad certificate, not as an unknown CA: the bundle is fine.
    assert_eq!(
        recorder.events().last(),
        Some(&TlsEvent::HandshakeFailed {
            side: Side::Client,
            reason: HandshakeFailure::BadCertificate,
        }),
        "{:?}",
        recorder.events()
    );
}

/// A server that is not there is a connect failure, not a handshake failure:
/// a peer restarting must not look like a TLS problem.
#[tokio::test]
async fn a_refused_connection_is_not_counted_as_a_handshake_failure() {
    let closed = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = closed.local_addr().unwrap();
    drop(closed);
    let ca = TestCa::new();
    let dir = tempfile::tempdir().unwrap();
    let files = TlsFiles::write(dir.path(), &ca.server_cert(&[MC]), ca.ca_pem());
    let recorder = Recorder::default();
    let mut connector = files
        .bundle(recorder.callback())
        .grpc_connector(&VerifyName::Service(MC.to_owned()))
        .unwrap();
    let before = recorder.events().len();
    assert!(
        tower::Service::call(&mut connector, format!("https://{addr}").parse().unwrap())
            .await
            .is_err()
    );
    assert_eq!(recorder.events().len(), before, "{:?}", recorder.events());
}

#[test]
fn a_reload_interval_is_a_bounded_number_of_seconds() {
    use super::parse_reload_interval;
    assert_eq!(
        parse_reload_interval("K", "30"),
        Ok(Duration::from_secs(30))
    );
    assert_eq!(
        parse_reload_interval("K", " 3600 "),
        Ok(Duration::from_secs(3600))
    );
    for bad in ["0", "3601", "30s", "", "-1", "1.5"] {
        let error = parse_reload_interval("K", bad).expect_err(bad);
        assert!(error.starts_with("K must be"), "{error}");
    }
}

#[tokio::test]
async fn a_grpc_url_without_a_port_uses_the_https_default() {
    let ca = TestCa::new();
    let dir = tempfile::tempdir().unwrap();
    let files = TlsFiles::write(dir.path(), &ca.server_cert(&[MC]), ca.ca_pem());
    let mut connector = files
        .bundle(None)
        .grpc_connector(&VerifyName::Service(MC.to_owned()))
        .unwrap();
    // Nothing listens on 127.0.0.1:443 here; what matters is that it was dialled
    // (a connection error), not rejected as an endpoint without a port.
    let error = tower::Service::call(&mut connector, "https://127.0.0.1".parse().unwrap())
        .await
        .unwrap_err();
    assert_ne!(error.kind(), std::io::ErrorKind::InvalidInput, "{error}");
    let error = tower::Service::call(&mut connector, "http://127.0.0.1".parse().unwrap())
        .await
        .unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
}

#[tokio::test]
async fn a_zero_reload_interval_and_an_ip_service_name_are_refused() {
    let ca = TestCa::new();
    let dir = tempfile::tempdir().unwrap();
    let files = TlsFiles::write(dir.path(), &ca.server_cert(&[MC]), ca.ca_pem());
    assert!(
        super::ServerIdentity::load(files.cert_path(), files.key_path(), Duration::ZERO, None)
            .is_err()
    );
    assert!(super::TrustBundle::load(files.bundle_path(), Duration::ZERO, None).is_err());
    assert!(files
        .bundle(None)
        .client_config(&VerifyName::Service("10.0.0.5".to_owned()), ALPN_H2)
        .is_err());
}

/// HTTP end to end: axum on the listener, reqwest from the bundle. A URL that
/// names the service verifies the dialled name; a forwarded address verifies
/// the service it expects; a plain `http://` URL is refused by the client.
#[tokio::test]
async fn http_runs_over_the_listener_and_the_reqwest_builder() {
    use axum::serve::ListenerExt;

    let ca = TestCa::new();
    let dir = tempfile::tempdir().unwrap();
    let files = TlsFiles::write(dir.path(), &ca.server_cert(&["localhost"]), ca.ca_pem());
    let config = files
        .identity(None)
        .server_config(super::ALPN_HTTP)
        .unwrap();
    let listener = TlsListener::bind("127.0.0.1:0".parse().unwrap(), config, None)
        .await
        .unwrap();
    let port = listener.local_addr().port();
    let app = axum::Router::new().route(
        "/health",
        axum::routing::get(
            |axum::extract::ConnectInfo(peer): axum::extract::ConnectInfo<SocketAddr>| async move {
                format!("ok {}", peer.ip())
            },
        ),
    );
    tokio::spawn(async move {
        axum::serve(
            listener.tap_io(|_| {}),
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
    });

    let bundle = files.bundle(None);
    let by_name = bundle
        .http_client_builder(&VerifyName::Dialled)
        .unwrap()
        .build()
        .unwrap();
    let body = by_name
        .get(format!("https://localhost:{port}/health"))
        .send()
        .await
        .expect("https by service name")
        .text()
        .await
        .unwrap();
    assert_eq!(body, "ok 127.0.0.1");

    // The IP is not in the certificate: dialled-name verification fails...
    assert!(by_name
        .get(format!("https://127.0.0.1:{port}/health"))
        .send()
        .await
        .is_err());
    // ...and expected-service verification succeeds (the port-forward case).
    let by_service = bundle
        .http_client_builder(&VerifyName::Service("localhost".to_owned()))
        .unwrap()
        .build()
        .unwrap();
    by_service
        .get(format!("https://127.0.0.1:{port}/health"))
        .send()
        .await
        .expect("https by expected service");

    // No plaintext from this client, whatever the URL says.
    assert!(by_name
        .get(format!("http://localhost:{port}/health"))
        .send()
        .await
        .is_err());
}

mod peer_endpoints {
    use super::super::{require_peer_endpoint, LoopbackPeers};

    #[test]
    fn a_peer_endpoint_is_https_to_an_address_a_peer_can_be_at() {
        for ok in [
            "https://10.244.1.7:50052",
            "https://192.168.3.7:1",
            "https://[fd00:10:244::7]:50052",
        ] {
            assert_eq!(
                require_peer_endpoint("grpc_endpoint", ok, LoopbackPeers::Refused),
                Ok(()),
                "{ok}"
            );
        }
        for bad in [
            // Not TLS.
            "http://10.244.1.7:50052",
            "grpc://10.244.1.7:50052",
            // A name: the resolver would decide where we connect.
            "https://mc-service.dark-tower:50052",
            "https://localhost:50052",
            // No port, user info, not a URL.
            "https://10.244.1.7",
            "https://user@10.244.1.7:50052",
            "https://",
            "",
            // Not the one canonical spelling.
            "https://10.244.1.7:50052/",
            "https://10.244.1.7:50052/path",
            "HTTPS://10.244.1.7:50052",
            "https://10.244.1.7:0",
            "https://10.244.1.7:050052",
            "https://010.244.1.7:50052",
            "https://[FD00:10:244::7]:50052",
            "https://[fd00:10:244:0:0:0:0:7]:50052",
            "https://[::ffff:10.244.1.7]:50052",
            // Never a peer.
            "https://127.0.0.1:50052",
            "https://127.9.9.9:6379",
            "https://[::1]:50052",
            "https://[::ffff:127.0.0.1]:50052",
            "https://169.254.169.254:443",
            "https://[fe80::1]:50052",
            "https://0.0.0.0:50052",
            "https://[::]:50052",
            "https://224.0.0.1:50052",
            "https://[ff02::1]:50052",
            "https://255.255.255.255:50052",
        ] {
            let refused = require_peer_endpoint("grpc_endpoint", bad, LoopbackPeers::Refused);
            let message = refused.expect_err(bad);
            assert!(message.starts_with("grpc_endpoint "), "{message}");
            // The message never echoes the endpoint.
            assert!(bad.len() < 9 || !message.contains(&bad[8..]), "{message}");
        }
    }

    #[test]
    fn allowing_loopback_allows_only_loopback() {
        for ok in ["https://127.0.0.1:50052", "https://[::1]:50052"] {
            assert_eq!(
                require_peer_endpoint("f", ok, LoopbackPeers::Allowed),
                Ok(()),
                "{ok}"
            );
        }
        for bad in [
            "https://169.254.169.254:443",
            "https://0.0.0.0:50052",
            "https://localhost:50052",
            "http://127.0.0.1:50052",
        ] {
            assert!(
                require_peer_endpoint("f", bad, LoopbackPeers::Allowed).is_err(),
                "{bad}"
            );
        }
    }
}
