//! The one internal TLS stack (ADR-0041 §2).
//!
//! Every internal link is server-authenticated TLS 1.3: the server presents its
//! service class's certificate, the client verifies it against the internal CA
//! bundle **for the service it expects**, and there are no client certificates
//! (clients authenticate with service tokens). Services do not build rustls
//! configs themselves; they use the pieces here:
//!
//! - [`ServerIdentity`] — a service's certificate and key, re-read from their
//!   files when they change. It builds the `rustls::ServerConfig`.
//! - [`TrustBundle`] — the CA bundle, re-read likewise. It builds client
//!   configs, the tonic connector and the reqwest builder.
//! - [`VerifyName`] — which name a client checks the server's certificate for.
//!   This is the heart of the design: the name is the **expected service**, not
//!   necessarily the address dialled, which is what makes pod-IP dialling,
//!   `hostNetwork` and port-forwards work without a certificate per address.
//! - [`TlsListener`] — a TCP listener that completes the handshake before it
//!   yields a connection; usable by axum (`axum::serve`) and tonic
//!   (`serve_with_incoming`).
//! - [`TlsEvent`] — what a service turns into metrics (`common` records none).
//!
//! # Invariants
//!
//! - TLS 1.3 only, ring provider only (ADR-0027). The `tls12` cargo feature is
//!   on in the build graph (reqwest enables it), so the version is pinned in
//!   code, in [`protocol_versions`], and nowhere else.
//! - Verification is never switched off. There is no "insecure" mode.
//! - A failed reload keeps the material already loaded and is reported
//!   ([`TlsEvent::ReloadFailed`]); a missing or unusable file at startup is an
//!   error.

mod connect;
mod identity;
mod listener;
mod trust;

#[cfg(any(test, feature = "test-utils"))]
pub mod testing;

#[cfg(test)]
mod tests;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

pub use connect::{connect_tls, GrpcTlsConnector};
pub use identity::ServerIdentity;
pub use listener::{TlsIncoming, TlsIo, TlsListener, HANDSHAKE_TIMEOUT};
pub use trust::{TrustBundle, VerifyName};

/// ALPN for gRPC (HTTP/2 only).
pub const ALPN_H2: &[&[u8]] = &[b"h2"];
/// ALPN for an HTTP/1.1-only client.
pub const ALPN_HTTP1: &[&[u8]] = &[b"http/1.1"];
/// ALPN for an HTTP listener that serves both HTTP/2 and HTTP/1.1.
pub const ALPN_HTTP: &[&[u8]] = &[b"h2", b"http/1.1"];

/// A reload interval for tests and tooling. Services do not use it: theirs is
/// the `INTERNAL_TLS_RELOAD_INTERVAL_SECONDS` config key
/// ([`parse_reload_interval`]). A renewed certificate is mounted well before the
/// old one expires (ADR-0041 §1: renewed 30 days early), so the interval only
/// bounds how long a process keeps serving the previous one.
pub const DEFAULT_RELOAD_INTERVAL: Duration = Duration::from_secs(30);

/// The longest reload interval a service may be configured with: an hour. A
/// longer one would let a rotated CA go unnoticed for longer than a service
/// token lives.
pub const MAX_RELOAD_INTERVAL_SECONDS: u64 = 3600;

/// Errors loading or building TLS material.
#[derive(Debug, thiserror::Error)]
pub enum TlsError {
    /// A certificate, key or bundle file could not be read.
    #[error("cannot read {what} {}: {source}", path.display())]
    Read {
        /// What the file is ("certificate", "private key", "CA bundle").
        what: &'static str,
        /// The file.
        path: PathBuf,
        /// The underlying error.
        #[source]
        source: std::io::Error,
    },
    /// A file was read but its content is not usable.
    #[error("{}: {reason}", path.display())]
    Invalid {
        /// The file.
        path: PathBuf,
        /// Why it is unusable. Never contains key material.
        reason: String,
    },
    /// A rustls configuration could not be built.
    #[error("TLS configuration: {0}")]
    Config(String),
}

/// Which loaded material an event is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Material {
    /// The service's own certificate and key.
    Certificate,
    /// The CA bundle.
    CaBundle,
}

impl Material {
    /// Every value, for zero-initialising a metric labelled by it.
    pub const ALL: &'static [Self] = &[Self::Certificate, Self::CaBundle];

    /// Bounded label value.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Certificate => "certificate",
            Self::CaBundle => "ca_bundle",
        }
    }
}

/// Which end of a handshake this process was.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    /// This process accepted the connection.
    Server,
    /// This process dialled.
    Client,
}

impl Side {
    /// Every value, for zero-initialising a metric labelled by it.
    pub const ALL: &'static [Self] = &[Self::Server, Self::Client];

    /// Bounded label value.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Server => "server",
            Self::Client => "client",
        }
    }
}

/// Why a handshake failed. A closed set, so it is safe as a metric label.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HandshakeFailure {
    /// The certificate is not signed by a CA in the bundle.
    UnknownCa,
    /// The certificate is valid but not for the expected service name.
    WrongName,
    /// The certificate is expired or not yet valid.
    Expired,
    /// Any other certificate problem (bad encoding, wrong usage, revoked).
    BadCertificate,
    /// The peer did not speak TLS (for example a plaintext client).
    NotTls,
    /// The peer rejected us with a TLS alert.
    PeerAlert,
    /// No common protocol version, cipher suite or ALPN protocol.
    NoCommonParameters,
    /// The handshake did not complete in time — or, on the client side, the
    /// caller gave up on the dial while it was in progress.
    Timeout,
    /// The connection failed or closed mid-handshake.
    Io,
    /// Anything else.
    Other,
}

impl HandshakeFailure {
    /// Every value, for zero-initialising a metric labelled by it.
    pub const ALL: &'static [Self] = &[
        Self::UnknownCa,
        Self::WrongName,
        Self::Expired,
        Self::BadCertificate,
        Self::NotTls,
        Self::PeerAlert,
        Self::NoCommonParameters,
        Self::Timeout,
        Self::Io,
        Self::Other,
    ];

    /// Bounded label value.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::UnknownCa => "unknown_ca",
            Self::WrongName => "wrong_name",
            Self::Expired => "expired",
            Self::BadCertificate => "bad_certificate",
            Self::NotTls => "not_tls",
            Self::PeerAlert => "peer_alert",
            Self::NoCommonParameters => "no_common_parameters",
            Self::Timeout => "timeout",
            Self::Io => "io",
            Self::Other => "other",
        }
    }

    /// Classify a rustls error.
    #[must_use]
    pub fn from_rustls(error: &rustls::Error) -> Self {
        use rustls::{CertificateError, Error};
        match error {
            Error::InvalidCertificate(cert) => match cert {
                // BadSignature: a CA with a trusted CA's name but another key.
                CertificateError::UnknownIssuer | CertificateError::BadSignature => Self::UnknownCa,
                CertificateError::NotValidForName
                | CertificateError::NotValidForNameContext { .. } => Self::WrongName,
                CertificateError::Expired
                | CertificateError::ExpiredContext { .. }
                | CertificateError::NotValidYet
                | CertificateError::NotValidYetContext { .. } => Self::Expired,
                _ => Self::BadCertificate,
            },
            Error::InvalidMessage(_) | Error::InappropriateMessage { .. } => Self::NotTls,
            Error::AlertReceived(_) => Self::PeerAlert,
            Error::NoApplicationProtocol | Error::PeerIncompatible(_) => Self::NoCommonParameters,
            _ => Self::Other,
        }
    }

    /// Classify the I/O error a tokio-rustls handshake returns: a rustls error
    /// if one is inside it, otherwise an I/O failure.
    #[must_use]
    pub fn from_io(error: &std::io::Error) -> Self {
        error
            .get_ref()
            .and_then(|inner| inner.downcast_ref::<rustls::Error>())
            .map_or(Self::Io, Self::from_rustls)
    }
}

/// Something a service may want to count. `common` records no metrics; a
/// service passes a [`TlsEventCallback`] and maps these to its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TlsEvent {
    /// The service certificate was loaded (at startup, and after each change).
    CertificateLoaded {
        /// The leaf certificate's expiry, in seconds since the Unix epoch.
        not_after_unix: i64,
    },
    /// The CA bundle was loaded (at startup, and after each change).
    CaBundleLoaded {
        /// How many CA certificates it holds.
        ca_count: usize,
    },
    /// Changed files could not be loaded; the previous material stays in use.
    ReloadFailed {
        /// Which material.
        material: Material,
    },
    /// A handshake failed.
    HandshakeFailed {
        /// Which end this process was.
        side: Side,
        /// Why.
        reason: HandshakeFailure,
    },
}

/// Receives [`TlsEvent`]s. Must be cheap and must not block.
pub type TlsEventCallback = Arc<dyn Fn(TlsEvent) + Send + Sync>;

/// Optional event sink shared by the pieces of this module.
#[derive(Clone, Default)]
pub(crate) struct Events(Option<TlsEventCallback>);

impl Events {
    pub(crate) fn new(callback: Option<TlsEventCallback>) -> Self {
        Self(callback)
    }

    pub(crate) fn emit(&self, event: TlsEvent) {
        if let Some(callback) = &self.0 {
            callback(event);
        }
    }
}

impl std::fmt::Debug for Events {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(if self.0.is_some() {
            "Events(<callback>)"
        } else {
            "Events(none)"
        })
    }
}

/// The ring provider. The only one (ADR-0027).
pub(crate) fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

/// TLS 1.3 only. The ONE place the protocol version is chosen.
pub(crate) fn protocol_versions() -> &'static [&'static rustls::SupportedProtocolVersion] {
    static VERSIONS: [&rustls::SupportedProtocolVersion; 1] = [&rustls::version::TLS13];
    &VERSIONS
}

/// Material that is re-read from its files when they change.
pub(crate) trait Reloadable: Send + Sync + 'static {
    /// Re-read the files. `Ok(true)` if new material was loaded, `Ok(false)` if
    /// nothing changed. Emits the matching [`TlsEvent`] itself.
    fn reload(&self) -> Result<bool, TlsError>;
}

/// A zero reload interval would panic inside the spawned loop, after `load`
/// returned `Ok`, and silently end reloading. Refuse it up front.
pub(crate) fn check_reload_interval(interval: Duration) -> Result<(), TlsError> {
    if interval.is_zero() {
        return Err(TlsError::Config(
            "the TLS reload interval must be greater than zero".to_owned(),
        ));
    }
    Ok(())
}

/// Check `target`'s files every `interval` (non-zero: [`check_reload_interval`])
/// until it is dropped. A failed reload is logged and reported by `reload`
/// itself; the loop carries on.
pub(crate) fn spawn_reload_loop<T: Reloadable>(target: &Arc<T>, interval: Duration) {
    let weak = Arc::downgrade(target);
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        ticker.tick().await; // the first tick is immediate; the load just happened
        loop {
            ticker.tick().await;
            let Some(target) = weak.upgrade() else {
                return;
            };
            // Small files, but still file I/O: keep it off the async workers.
            match tokio::task::spawn_blocking(move || target.reload()).await {
                Ok(Ok(true)) => tracing::info!(target: "common.tls", "TLS material reloaded"),
                Ok(Ok(false)) => {}
                Ok(Err(error)) => {
                    tracing::warn!(target: "common.tls", %error, "TLS reload failed; keeping the loaded material");
                }
                Err(error) => {
                    tracing::warn!(target: "common.tls", %error, "TLS reload task failed");
                }
            }
        }
    });
}

/// Check that the value of config key `key` is an `https://` URL. Every
/// URL-valued config key for an internal link goes through this at load
/// (ADR-0041 §4): a plaintext scheme is a startup error, never a fallback.
///
/// # Errors
///
/// A message naming the key, for the service's own config error type.
pub fn require_https(key: &str, url: &str) -> Result<(), String> {
    // A URL scheme is case-insensitive.
    if url
        .get(..8)
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("https://"))
    {
        Ok(())
    } else {
        Err(format!(
            "{key} must be an https:// URL: internal links are TLS-only (ADR-0041)"
        ))
    }
}

/// Whether a registered peer endpoint may be a loopback address. `Refused`
/// everywhere a service is deployed (peers are pods, never on the dialler's
/// loopback, in Kind as in production); `Allowed` only by in-process tests,
/// whose mock peers are. Deliberately not a config key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LoopbackPeers {
    #[default]
    Refused,
    Allowed,
}

/// An address that is never where a peer service is: loopback, link-local
/// (which includes the IPv4 cloud metadata address, 169.254.169.254),
/// unspecified, multicast or broadcast. An IPv4-mapped IPv6 address is
/// unwrapped first.
///
/// Properties of the address only — not a list. A routable address that
/// happens to be special in one environment is NOT refused here: the dialler's
/// egress `NetworkPolicy` bounds those.
#[must_use]
pub fn is_never_a_peer(ip: std::net::IpAddr, loopback: LoopbackPeers) -> bool {
    use std::net::IpAddr;
    let ip = ip.to_canonical();
    if ip.is_loopback() {
        return loopback == LoopbackPeers::Refused;
    }
    match ip {
        IpAddr::V4(v4) => {
            v4.is_link_local() || v4.is_unspecified() || v4.is_multicast() || v4.is_broadcast()
        }
        IpAddr::V6(v6) => {
            v6.is_unspecified() || v6.is_multicast() || (v6.segments()[0] & 0xffc0) == 0xfe80
        }
    }
}

/// Check an endpoint a PEER asserted for itself and this service will dial
/// (an MC's gRPC endpoint at registration): `https://<ip-literal>:<port>`,
/// where the address can be a peer's ([`is_never_a_peer`]).
///
/// The certificate check at the dial is what keeps this service's bearer from
/// a wrong address. This check is about the connection itself: a DNS name
/// would give the registrant a say, through the resolver, in where this
/// service connects, and a loopback or link-local address would point it at
/// its own node.
///
/// # Errors
///
/// A message naming the field, with nothing of the endpoint in it.
pub fn require_peer_endpoint(
    field: &str,
    url: &str,
    loopback: LoopbackPeers,
) -> Result<(), String> {
    require_https(field, url)?;
    let not_canonical = || {
        format!(
            "{field} must be exactly https://<ip-address>:<port> (lowercase scheme, no path, \
             no host name, canonical address)"
        )
    };
    // `[v6]:port` or `v4:port`: what a socket address parser accepts.
    let address: std::net::SocketAddr = url
        .strip_prefix("https://")
        .ok_or_else(not_canonical)?
        .parse()
        .map_err(|_| not_canonical())?;
    // ONE spelling per endpoint: it is stored, compared and used as a cache
    // key as a string. Re-rendering the parsed address rejects a path, a
    // trailing slash, leading zeros and non-canonical IPv6 text.
    let is_mapped =
        matches!(address.ip(), std::net::IpAddr::V6(v6) if v6.to_ipv4_mapped().is_some());
    if address.port() == 0 || is_mapped || format!("https://{address}") != url {
        return Err(not_canonical());
    }
    if is_never_a_peer(address.ip(), loopback) {
        return Err(format!(
            "{field} names an address that is never a peer (loopback, link-local, unspecified, \
             multicast or broadcast)"
        ));
    }
    Ok(())
}

/// Parse a reload interval from config: a whole number of seconds, at least 1
/// and at most [`MAX_RELOAD_INTERVAL_SECONDS`]. Every service reads its
/// `INTERNAL_TLS_RELOAD_INTERVAL_SECONDS` key through this.
///
/// # Errors
///
/// A message naming the key, for the service's own config error type.
pub fn parse_reload_interval(key: &str, raw: &str) -> Result<Duration, String> {
    match raw.trim().parse::<u64>() {
        Ok(seconds) if (1..=MAX_RELOAD_INTERVAL_SECONDS).contains(&seconds) => {
            Ok(Duration::from_secs(seconds))
        }
        _ => Err(format!(
            "{key} must be a whole number of seconds from 1 to {MAX_RELOAD_INTERVAL_SECONDS}, got '{raw}'"
        )),
    }
}

/// Read a file, naming it in the error.
pub(crate) fn read_file(what: &'static str, path: &std::path::Path) -> Result<Vec<u8>, TlsError> {
    std::fs::read(path).map_err(|source| TlsError::Read {
        what,
        path: path.to_path_buf(),
        source,
    })
}
