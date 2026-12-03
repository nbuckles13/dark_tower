//! The CA bundle and the client-side verification built on it (ADR-0041 §2).

use std::path::{Path, PathBuf};
use std::sync::{Arc, PoisonError, RwLock};
use std::time::Duration;

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::client::WebPkiServerVerifier;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, RootCertStore, SignatureScheme};

use super::{
    protocol_versions, provider, read_file, spawn_reload_loop, Events, GrpcTlsConnector,
    HandshakeFailure, Material, Reloadable, Side, TlsError, TlsEvent, TlsEventCallback, ALPN_H2,
};

/// Which name a client verifies the server's certificate for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VerifyName {
    /// The host name in the URL being dialled. For URLs that name a service
    /// (`https://ac-service:8082`).
    Dialled,
    /// This service's DNS name, whatever address is dialled. For endpoints that
    /// are not a service name: a registered pod IP, a `hostNetwork` node IP, a
    /// port-forward on localhost. The caller supplies the name of the service
    /// class it expects, from config.
    Service(String),
}

struct Loaded {
    verifier: Arc<WebPkiServerVerifier>,
    pem: Vec<u8>,
}

/// The internal CA bundle: every CA an internal client trusts. Loaded from the
/// file the bundle `ConfigMap` is mounted at, and re-read when it changes, so a CA
/// can be added or rotated without a restart.
pub struct TrustBundle {
    path: PathBuf,
    loaded: RwLock<Loaded>,
    events: Events,
}

impl std::fmt::Debug for TrustBundle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TrustBundle")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

impl TrustBundle {
    /// Load the bundle and start watching the file. Fails if the file is
    /// missing, is not PEM, or holds no usable CA certificate.
    ///
    /// Must be called from within a tokio runtime (it spawns the reload loop).
    ///
    /// # Errors
    ///
    /// [`TlsError`] naming the file and the reason.
    pub fn load(
        path: impl Into<PathBuf>,
        reload_interval: Duration,
        on_event: Option<TlsEventCallback>,
    ) -> Result<Arc<Self>, TlsError> {
        super::check_reload_interval(reload_interval)?;
        let path = path.into();
        let (loaded, ca_count) = read_bundle(&path)?;
        let events = Events::new(on_event);
        events.emit(TlsEvent::CaBundleLoaded { ca_count });
        let bundle = Arc::new(Self {
            path,
            loaded: RwLock::new(loaded),
            events,
        });
        spawn_reload_loop(&bundle, reload_interval);
        Ok(bundle)
    }

    pub(crate) fn events(&self) -> &Events {
        &self.events
    }

    fn verifier(&self) -> Arc<WebPkiServerVerifier> {
        Arc::clone(
            &self
                .loaded
                .read()
                .unwrap_or_else(PoisonError::into_inner)
                .verifier,
        )
    }

    /// A client config that verifies servers against this bundle for `verify`:
    /// TLS 1.3, no client certificate, the given ALPN protocols.
    ///
    /// The config follows the bundle: a reloaded bundle applies to every config
    /// built from it, on their next handshake.
    ///
    /// # Errors
    ///
    /// [`TlsError::Config`] if the service name is not a valid DNS name or
    /// rustls rejects the configuration.
    pub fn client_config(
        self: &Arc<Self>,
        verify: &VerifyName,
        alpn: &[&[u8]],
    ) -> Result<ClientConfig, TlsError> {
        let expected = match verify {
            VerifyName::Dialled => None,
            VerifyName::Service(name) => Some(service_name(name)?),
        };
        let verifier = BundleVerifier {
            bundle: Arc::clone(self),
            expected,
        };
        // `dangerous()` is rustls's name for "supply your own verifier". This
        // one only ever delegates to the WebPKI verifier; what it adds is the
        // choice of name and the reloadable roots. It never accepts a
        // certificate the WebPKI verifier rejects.
        let mut config = ClientConfig::builder_with_provider(provider())
            .with_protocol_versions(protocol_versions())
            .map_err(|e| TlsError::Config(e.to_string()))?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(verifier))
            .with_no_client_auth();
        config.alpn_protocols = alpn.iter().map(|p| p.to_vec()).collect();
        // No session resumption: a resumed TLS 1.3 handshake does not present a
        // certificate, so it would skip this verifier — and with it a CA removed
        // from the bundle or a certificate that has since expired.
        config.resumption = rustls::client::Resumption::disabled();
        Ok(config)
    }

    /// A tonic connector for gRPC over TLS. Use it with
    /// `Endpoint::connect_with_connector`.
    ///
    /// # Errors
    ///
    /// As [`Self::client_config`].
    pub fn grpc_connector(
        self: &Arc<Self>,
        verify: &VerifyName,
    ) -> Result<GrpcTlsConnector, TlsError> {
        let sni = match verify {
            VerifyName::Dialled => None,
            VerifyName::Service(name) => Some(service_name(name)?),
        };
        Ok(GrpcTlsConnector::new(
            Arc::new(self.client_config(verify, ALPN_H2)?),
            sni,
            self.events.clone(),
        ))
    }

    /// A reqwest builder whose client speaks only HTTPS, verified against this
    /// bundle for `verify`. The caller adds timeouts and builds it.
    ///
    /// # Errors
    ///
    /// As [`Self::client_config`].
    pub fn http_client_builder(
        self: &Arc<Self>,
        verify: &VerifyName,
    ) -> Result<reqwest::ClientBuilder, TlsError> {
        // reqwest does not set ALPN on a preconfigured config, and the workspace
        // reqwest speaks HTTP/1.1 only (no `http2` feature): offer exactly that,
        // so a server that also serves h2 does not select it.
        let config = self.client_config(verify, super::ALPN_HTTP1)?;
        Ok(reqwest::Client::builder()
            .use_preconfigured_tls(config)
            .https_only(true))
    }
}

impl Reloadable for TrustBundle {
    fn reload(&self) -> Result<bool, TlsError> {
        let result = (|| {
            let pem = read_file("CA bundle", &self.path)?;
            if pem
                == self
                    .loaded
                    .read()
                    .unwrap_or_else(PoisonError::into_inner)
                    .pem
            {
                return Ok(None);
            }
            read_bundle(&self.path).map(Some)
        })();
        match result {
            Ok(None) => Ok(false),
            Ok(Some((loaded, ca_count))) => {
                *self.loaded.write().unwrap_or_else(PoisonError::into_inner) = loaded;
                self.events.emit(TlsEvent::CaBundleLoaded { ca_count });
                Ok(true)
            }
            Err(error) => {
                self.events.emit(TlsEvent::ReloadFailed {
                    material: Material::CaBundle,
                });
                Err(error)
            }
        }
    }
}

fn invalid(path: &Path, reason: impl Into<String>) -> TlsError {
    TlsError::Invalid {
        path: path.to_path_buf(),
        reason: reason.into(),
    }
}

pub(crate) fn service_name(name: &str) -> Result<ServerName<'static>, TlsError> {
    match ServerName::try_from(name.to_owned()) {
        Ok(name @ ServerName::DnsName(_)) => Ok(name),
        // An IP address is an address, not a service: it must never be the
        // name a certificate is checked for.
        _ => Err(TlsError::Config(format!(
            "'{name}' is not a valid service DNS name"
        ))),
    }
}

fn read_bundle(path: &Path) -> Result<(Loaded, usize), TlsError> {
    let pem = read_file("CA bundle", path)?;
    let mut roots = RootCertStore::empty();
    for cert in CertificateDer::pem_slice_iter(&pem) {
        let cert = cert.map_err(|e| invalid(path, format!("not a PEM certificate list: {e}")))?;
        roots.add(cert).map_err(|e| {
            invalid(
                path,
                format!("holds a certificate that is not a usable CA: {e}"),
            )
        })?;
    }
    let ca_count = roots.len();
    if ca_count == 0 {
        return Err(invalid(path, "holds no CA certificate"));
    }
    let verifier = WebPkiServerVerifier::builder_with_provider(Arc::new(roots), provider())
        .build()
        .map_err(|e| invalid(path, format!("cannot build a verifier: {e}")))?;
    Ok((Loaded { verifier, pem }, ca_count))
}

/// The `WebPKI` verifier over the bundle's current CAs, checking the certificate
/// for the expected service name when one is set, and for the dialled name
/// otherwise.
#[derive(Debug)]
struct BundleVerifier {
    bundle: Arc<TrustBundle>,
    expected: Option<ServerName<'static>>,
}

impl BundleVerifier {
    /// Report a refused certificate. Done HERE so every client built on this
    /// bundle counts it: gRPC, reqwest and raw `connect_tls`.
    fn report(&self, error: &rustls::Error) {
        self.bundle.events().emit(TlsEvent::HandshakeFailed {
            side: Side::Client,
            reason: HandshakeFailure::from_rustls(error),
        });
    }

    /// Report a failed handshake signature: the peer presented a certificate
    /// that verifies but did not prove it holds the key. Counted as
    /// `bad_certificate`, never as `unknown_ca` — the CA bundle is fine and
    /// the operator should not be sent to look at it.
    fn report_signature(&self) {
        self.bundle.events().emit(TlsEvent::HandshakeFailed {
            side: Side::Client,
            reason: HandshakeFailure::BadCertificate,
        });
    }
}

impl ServerCertVerifier for BundleVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let name = self.expected.as_ref().unwrap_or(server_name);
        self.bundle
            .verifier()
            .verify_server_cert(end_entity, intermediates, name, ocsp_response, now)
            .inspect_err(|error| self.report(error))
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.bundle
            .verifier()
            .verify_tls12_signature(message, cert, dss)
            .inspect_err(|_| self.report_signature())
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.bundle
            .verifier()
            .verify_tls13_signature(message, cert, dss)
            .inspect_err(|_| self.report_signature())
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.bundle.verifier().supported_verify_schemes()
    }
}
