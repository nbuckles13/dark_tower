//! Dialling: TCP connect, then the TLS handshake.

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll};

use hyper_util::rt::TokioIo;
use rustls::pki_types::ServerName;
use rustls::ClientConfig;
use tokio::net::TcpStream;
use tokio_rustls::client::TlsStream;
use tokio_rustls::TlsConnector;
use tonic::transport::Uri;

use super::{Events, HandshakeFailure, Side, TlsEvent};

/// Connect to `host:port` and complete the TLS handshake, sending `sni` as the
/// server name. Which name the certificate is verified for is decided by
/// `config` (see [`super::TrustBundle::client_config`]). The TCP connect and
/// the handshake together are bounded by [`super::HANDSHAKE_TIMEOUT`].
///
/// A refused certificate is reported as [`TlsEvent::HandshakeFailed`] by the
/// bundle the config came from. Other failures (timeout, I/O, a peer that does
/// not speak TLS) are reported only through [`GrpcTlsConnector`]; a direct
/// caller sees them in the returned error.
///
/// # Errors
///
/// The TCP or handshake error; `TimedOut` if the bound is exceeded.
pub async fn connect_tls(
    config: Arc<ClientConfig>,
    host: &str,
    port: u16,
    sni: ServerName<'static>,
) -> io::Result<TlsStream<TcpStream>> {
    connect_tls_phased(config, host, port, sni, &AtomicBool::new(false)).await
}

/// [`connect_tls`], setting `handshaking` once the TCP connection is up — so a
/// caller can tell a server that is not there (no handshake ever started) from
/// a handshake that failed.
async fn connect_tls_phased(
    config: Arc<ClientConfig>,
    host: &str,
    port: u16,
    sni: ServerName<'static>,
    handshaking: &AtomicBool,
) -> io::Result<TlsStream<TcpStream>> {
    let connect = async {
        let tcp = TcpStream::connect((host, port)).await?;
        tcp.set_nodelay(true)?;
        handshaking.store(true, Ordering::Relaxed);
        TlsConnector::from(config).connect(sni, tcp).await
    };
    tokio::time::timeout(super::HANDSHAKE_TIMEOUT, connect)
        .await
        .unwrap_or_else(|_| {
            Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "TLS connect timed out",
            ))
        })
}

/// The reason to report for a failed [`connect_tls`], or `None` when the bundle's
/// verifier already reported it (a refused certificate).
fn unreported_failure(error: &io::Error) -> Option<HandshakeFailure> {
    if error.kind() == io::ErrorKind::TimedOut {
        return Some(HandshakeFailure::Timeout);
    }
    let rustls_error = error
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<rustls::Error>());
    if matches!(rustls_error, Some(rustls::Error::InvalidCertificate(_))) {
        return None;
    }
    Some(HandshakeFailure::from_io(error))
}

/// A tonic connector for gRPC over TLS, built by
/// [`super::TrustBundle::grpc_connector`]:
///
/// ```ignore
/// let channel = Endpoint::from_shared(url)?
///     .connect_with_connector(bundle.grpc_connector(&verify)?)
///     .await?;
/// ```
#[derive(Clone, Debug)]
pub struct GrpcTlsConnector {
    config: Arc<ClientConfig>,
    /// The server name to send. `None`: the URL's host.
    sni: Option<ServerName<'static>>,
    events: Events,
}

impl GrpcTlsConnector {
    pub(crate) fn new(
        config: Arc<ClientConfig>,
        sni: Option<ServerName<'static>>,
        events: Events,
    ) -> Self {
        Self {
            config,
            sni,
            events,
        }
    }
}

/// Counts a dial dropped after TCP connected and before the handshake
/// finished. The usual cause is the caller's connect timeout, so it is counted
/// as `timeout`; a dial the caller cancelled for another reason (a shutdown
/// aborting in-flight calls) lands in the same bucket — a drop does not say
/// why.
struct AbandonedHandshake<'a> {
    handshaking: &'a AtomicBool,
    events: &'a Events,
    armed: bool,
}

impl Drop for AbandonedHandshake<'_> {
    fn drop(&mut self) {
        if self.armed && self.handshaking.load(Ordering::Relaxed) {
            self.events.emit(TlsEvent::HandshakeFailed {
                side: Side::Client,
                reason: HandshakeFailure::Timeout,
            });
        }
    }
}

impl tower::Service<Uri> for GrpcTlsConnector {
    type Response = TokioIo<TlsStream<TcpStream>>;
    type Error = io::Error;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, uri: Uri) -> Self::Future {
        let config = Arc::clone(&self.config);
        let sni = self.sni.clone();
        let events = self.events.clone();
        Box::pin(async move {
            let invalid = |what: &str| io::Error::new(io::ErrorKind::InvalidInput, what.to_owned());
            let host = uri.host().ok_or_else(|| invalid("endpoint has no host"))?;
            // An IPv6 literal's host is bracketed in a URI.
            let host = host
                .trim_start_matches('[')
                .trim_end_matches(']')
                .to_owned();
            // As tonic's own connector: the scheme's default port. Only `https`
            // has one here; there is no plaintext default to fall back to.
            let port = match (uri.port_u16(), uri.scheme_str()) {
                (Some(port), _) => port,
                (None, Some("https")) => 443,
                (None, _) => return Err(invalid("endpoint has no port")),
            };
            let sni = match sni {
                Some(name) => name,
                None => ServerName::try_from(host.clone())
                    .map_err(|_| invalid("endpoint host is not a valid server name"))?,
            };
            // A peer that is not there (connection refused, a pod restarting) is a
            // connect failure, not a handshake failure: nothing is counted until
            // the TCP connection is up.
            let handshaking = AtomicBool::new(false);
            // The caller's own connect timeout (tonic's) is usually shorter than
            // HANDSHAKE_TIMEOUT and DROPS this future mid-handshake. That is a
            // handshake that timed out, and it is counted as one.
            let mut abandoned = AbandonedHandshake {
                handshaking: &handshaking,
                events: &events,
                armed: true,
            };
            let result = connect_tls_phased(config, &host, port, sni, &handshaking).await;
            abandoned.armed = false;
            result.map(TokioIo::new).inspect_err(|error| {
                if !handshaking.load(Ordering::Relaxed) {
                    return;
                }
                if let Some(reason) = unreported_failure(error) {
                    events.emit(TlsEvent::HandshakeFailed {
                        side: Side::Client,
                        reason,
                    });
                }
            })
        })
    }
}
