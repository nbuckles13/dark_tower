//! A test-only CA (ADR-0041 §2): mints certificates at runtime so a service can
//! test its TLS behaviour — plaintext refused, unknown CA, wrong service name,
//! expired certificate — without a cluster or checked-in key material.
//!
//! Compiled only for tests and the `test-utils` feature.

// Test helpers: they panic on any failure by design, and say so here once.
#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::panic,
    clippy::missing_panics_doc,
    clippy::must_use_candidate
)]

use std::path::{Path, PathBuf};
use std::sync::Arc;

use rcgen::{
    BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair,
    KeyUsagePurpose,
};

use super::{ServerIdentity, TlsEventCallback, TrustBundle};

/// A certificate and its private key, PEM-encoded.
#[derive(Clone)]
pub struct TestCert {
    /// The certificate.
    pub cert_pem: String,
    /// Its private key.
    pub key_pem: String,
}

/// A throwaway CA.
pub struct TestCa {
    issuer: Issuer<'static, KeyPair>,
    ca_pem: String,
}

impl Default for TestCa {
    fn default() -> Self {
        Self::new()
    }
}

impl TestCa {
    /// A new CA with its own random key.
    #[must_use]
    pub fn new() -> Self {
        let key = KeyPair::generate().expect("generate CA key");
        let mut params = CertificateParams::new(Vec::<String>::new()).expect("CA params");
        params
            .distinguished_name
            .push(DnType::CommonName, "dark-tower-test-ca");
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
        let ca_pem = params.self_signed(&key).expect("self-sign CA").pem();
        Self {
            issuer: Issuer::new(params, key),
            ca_pem,
        }
    }

    /// The CA certificate, PEM: the content of a bundle that trusts this CA.
    #[must_use]
    pub fn ca_pem(&self) -> &str {
        &self.ca_pem
    }

    /// A server certificate for `dns_names`, valid now.
    #[must_use]
    pub fn server_cert(&self, dns_names: &[&str]) -> TestCert {
        self.server_cert_valid(dns_names, (2020, 2099))
    }

    /// A server certificate for `dns_names` that expired long ago.
    #[must_use]
    pub fn expired_server_cert(&self, dns_names: &[&str]) -> TestCert {
        self.server_cert_valid(dns_names, (2000, 2001))
    }

    /// Valid from 1 January of the first year to 1 January of the second.
    fn server_cert_valid(&self, dns_names: &[&str], years: (i32, i32)) -> TestCert {
        let key = KeyPair::generate().expect("generate leaf key");
        let names: Vec<String> = dns_names.iter().map(|n| (*n).to_owned()).collect();
        let mut params = CertificateParams::new(names).expect("leaf params");
        params.not_before = rcgen::date_time_ymd(years.0, 1, 1);
        params.not_after = rcgen::date_time_ymd(years.1, 1, 1);
        params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        let cert = params.signed_by(&key, &self.issuer).expect("sign leaf");
        TestCert {
            cert_pem: cert.pem(),
            key_pem: key.serialize_pem(),
        }
    }
}

/// The files a service mounts, written to a temporary directory: its
/// certificate and key, and the CA bundle.
pub struct TlsFiles {
    dir: PathBuf,
}

impl TlsFiles {
    /// Write `cert` and a bundle holding `bundle_pem` into `dir`.
    pub fn write(dir: &Path, cert: &TestCert, bundle_pem: &str) -> Self {
        let files = Self {
            dir: dir.to_path_buf(),
        };
        files.write_cert(cert);
        files.write_bundle(bundle_pem);
        files
    }

    /// Replace the certificate and key (a renewal).
    pub fn write_cert(&self, cert: &TestCert) {
        std::fs::write(self.cert_path(), &cert.cert_pem).expect("write cert");
        std::fs::write(self.key_path(), &cert.key_pem).expect("write key");
    }

    /// Replace the bundle.
    pub fn write_bundle(&self, bundle_pem: &str) {
        std::fs::write(self.bundle_path(), bundle_pem).expect("write bundle");
    }

    /// The certificate file.
    #[must_use]
    pub fn cert_path(&self) -> PathBuf {
        self.dir.join("tls.crt")
    }

    /// The key file.
    #[must_use]
    pub fn key_path(&self) -> PathBuf {
        self.dir.join("tls.key")
    }

    /// The bundle file.
    #[must_use]
    pub fn bundle_path(&self) -> PathBuf {
        self.dir.join("ca-bundle.pem")
    }

    /// Load the certificate and key as a service would.
    pub fn identity(&self, on_event: Option<TlsEventCallback>) -> Arc<ServerIdentity> {
        ServerIdentity::load(
            self.cert_path(),
            self.key_path(),
            super::DEFAULT_RELOAD_INTERVAL,
            on_event,
        )
        .expect("load test identity")
    }

    /// Load the bundle as a service would.
    pub fn bundle(&self, on_event: Option<TlsEventCallback>) -> Arc<TrustBundle> {
        TrustBundle::load(self.bundle_path(), super::DEFAULT_RELOAD_INTERVAL, on_event)
            .expect("load test bundle")
    }
}

/// Everything a test needs to run one service over the real TLS stack on
/// loopback: a throwaway CA, a server certificate for `service_name`, the
/// server config presenting it and a bundle that trusts the CA. Clients dial
/// `127.0.0.1` and verify `service_name`, exactly as production dials a pod IP.
///
/// Create it inside a tokio runtime (it loads the files as a service would).
pub struct TestTls {
    service_name: String,
    identity: Arc<ServerIdentity>,
    bundle: Arc<TrustBundle>,
    // Keeps the certificate files alive for the reload loops.
    _dir: tempfile::TempDir,
}

impl TestTls {
    /// A fixture whose server is `service_name`.
    pub fn new(service_name: &str) -> Self {
        let ca = TestCa::new();
        let dir = tempfile::tempdir().expect("tempdir");
        let files = TlsFiles::write(dir.path(), &ca.server_cert(&[service_name]), ca.ca_pem());
        Self {
            service_name: service_name.to_owned(),
            identity: files.identity(None),
            bundle: files.bundle(None),
            _dir: dir,
        }
    }

    /// The bundle that trusts this fixture's CA.
    pub fn bundle(&self) -> Arc<TrustBundle> {
        Arc::clone(&self.bundle)
    }

    /// Serve gRPC on an already-bound loopback listener: the stream tonic's
    /// `serve_with_incoming` takes.
    pub fn grpc_incoming(&self, listener: tokio::net::TcpListener) -> super::TlsIncoming {
        let config = self
            .identity
            .server_config(super::ALPN_H2)
            .expect("server config");
        super::TlsListener::from_tcp(listener, config, None)
            .expect("TLS listener")
            .into_incoming()
    }

    /// A tonic connector that verifies this fixture's service whatever address
    /// is dialled.
    pub fn grpc_connector(&self) -> super::GrpcTlsConnector {
        self.bundle
            .grpc_connector(&super::VerifyName::Service(self.service_name.clone()))
            .expect("grpc connector")
    }
}
