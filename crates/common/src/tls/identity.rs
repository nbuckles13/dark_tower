//! A service's own certificate and key (ADR-0041 §1, §2).

use std::path::{Path, PathBuf};
use std::sync::{Arc, PoisonError, RwLock};
use std::time::Duration;

use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::server::{ClientHello, ResolvesServerCert};
use rustls::sign::CertifiedKey;
use rustls::ServerConfig;

use super::{
    protocol_versions, provider, read_file, spawn_reload_loop, Events, Material, Reloadable,
    TlsError, TlsEvent, TlsEventCallback,
};

/// What is currently loaded.
struct Loaded {
    key: Arc<CertifiedKey>,
    /// The certificate file's bytes, to detect a change. The certificate is
    /// public and changes on every renewal (the key is rotated with it), so the
    /// key file's bytes are never kept for comparison.
    cert_pem: Vec<u8>,
    not_after_unix: i64,
}

/// A service class's server certificate and private key, loaded from the files
/// its certificate Secret is mounted at, and re-read when they change.
///
/// New handshakes use the newest material; established connections are
/// unaffected. A change that cannot be loaded leaves the previous material in
/// use and emits [`TlsEvent::ReloadFailed`].
pub struct ServerIdentity {
    cert_path: PathBuf,
    key_path: PathBuf,
    loaded: RwLock<Loaded>,
    events: Events,
}

impl std::fmt::Debug for ServerIdentity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never the key.
        f.debug_struct("ServerIdentity")
            .field("cert_path", &self.cert_path)
            .field("key_path", &self.key_path)
            .field("not_after_unix", &self.not_after_unix())
            .finish_non_exhaustive()
    }
}

impl ServerIdentity {
    /// Load the certificate chain (leaf first) and key, and start watching the
    /// files. Fails if either file is missing or unusable, or if the key does
    /// not belong to the certificate.
    ///
    /// Must be called from within a tokio runtime (it spawns the reload loop).
    ///
    /// # Errors
    ///
    /// [`TlsError`] naming the file and the reason.
    pub fn load(
        cert_path: impl Into<PathBuf>,
        key_path: impl Into<PathBuf>,
        reload_interval: Duration,
        on_event: Option<TlsEventCallback>,
    ) -> Result<Arc<Self>, TlsError> {
        super::check_reload_interval(reload_interval)?;
        let cert_path = cert_path.into();
        let key_path = key_path.into();
        let loaded = read_identity(&cert_path, &key_path)?;
        let events = Events::new(on_event);
        events.emit(TlsEvent::CertificateLoaded {
            not_after_unix: loaded.not_after_unix,
        });
        let identity = Arc::new(Self {
            cert_path,
            key_path,
            loaded: RwLock::new(loaded),
            events,
        });
        spawn_reload_loop(&identity, reload_interval);
        Ok(identity)
    }

    /// The loaded leaf certificate's expiry, in seconds since the Unix epoch.
    #[must_use]
    pub fn not_after_unix(&self) -> i64 {
        self.loaded
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .not_after_unix
    }

    /// A server config that presents this identity: TLS 1.3, no client
    /// certificate requested, the given ALPN protocols
    /// ([`super::ALPN_H2`], [`super::ALPN_HTTP`]).
    ///
    /// # Errors
    ///
    /// [`TlsError::Config`] if rustls rejects the configuration.
    pub fn server_config(self: &Arc<Self>, alpn: &[&[u8]]) -> Result<Arc<ServerConfig>, TlsError> {
        let mut config = ServerConfig::builder_with_provider(provider())
            .with_protocol_versions(protocol_versions())
            .map_err(|e| TlsError::Config(e.to_string()))?
            .with_no_client_auth()
            .with_cert_resolver(Arc::clone(self) as Arc<dyn ResolvesServerCert>);
        config.alpn_protocols = alpn.iter().map(|p| p.to_vec()).collect();
        Ok(Arc::new(config))
    }
}

impl Reloadable for ServerIdentity {
    fn reload(&self) -> Result<bool, TlsError> {
        let result = (|| {
            let cert_pem = read_file("certificate", &self.cert_path)?;
            if cert_pem
                == self
                    .loaded
                    .read()
                    .unwrap_or_else(PoisonError::into_inner)
                    .cert_pem
            {
                return Ok(None);
            }
            // The two files are swapped together by the kubelet, but two reads
            // can straddle the swap; a mismatched pair is retried once.
            read_identity(&self.cert_path, &self.key_path)
                .or_else(|_| read_identity(&self.cert_path, &self.key_path))
                .map(Some)
        })();
        match result {
            Ok(None) => Ok(false),
            Ok(Some(loaded)) => {
                let not_after_unix = loaded.not_after_unix;
                *self.loaded.write().unwrap_or_else(PoisonError::into_inner) = loaded;
                self.events
                    .emit(TlsEvent::CertificateLoaded { not_after_unix });
                Ok(true)
            }
            Err(error) => {
                self.events.emit(TlsEvent::ReloadFailed {
                    material: Material::Certificate,
                });
                Err(error)
            }
        }
    }
}

impl ResolvesServerCert for ServerIdentity {
    fn resolve(&self, _client_hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        Some(Arc::clone(
            &self
                .loaded
                .read()
                .unwrap_or_else(PoisonError::into_inner)
                .key,
        ))
    }
}

fn invalid(path: &Path, reason: impl Into<String>) -> TlsError {
    TlsError::Invalid {
        path: path.to_path_buf(),
        reason: reason.into(),
    }
}

/// Read and validate a certificate chain and its key.
fn read_identity(cert_path: &Path, key_path: &Path) -> Result<Loaded, TlsError> {
    let cert_pem = read_file("certificate", cert_path)?;
    let chain = CertificateDer::pem_slice_iter(&cert_pem)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| invalid(cert_path, format!("not a PEM certificate chain: {e}")))?;
    let Some(leaf) = chain.first() else {
        return Err(invalid(cert_path, "holds no certificate"));
    };
    let not_after_unix = x509_parser::parse_x509_certificate(leaf.as_ref())
        .map_err(|e| invalid(cert_path, format!("leaf certificate does not parse: {e}")))?
        .1
        .validity()
        .not_after
        .timestamp();

    let key_pem = read_file("private key", key_path)?;
    // The reason never includes the PEM parser's detail: it is about a key file.
    let key = PrivateKeyDer::from_pem_slice(&key_pem)
        .map_err(|_| invalid(key_path, "not a PEM private key"))?;
    // from_der checks that the key matches the leaf certificate.
    let certified = CertifiedKey::from_der(chain, key, &provider()).map_err(|e| {
        invalid(
            key_path,
            format!("unusable with the certificate {}: {e}", cert_path.display()),
        )
    })?;
    Ok(Loaded {
        key: Arc::new(certified),
        cert_pem,
        not_after_unix,
    })
}
