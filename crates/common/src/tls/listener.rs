//! A TCP listener that only yields connections whose TLS handshake completed.

use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use rustls::ServerConfig;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, Semaphore};
use tokio::task::JoinHandle;
use tokio_rustls::server::TlsStream;
use tokio_rustls::TlsAcceptor;
use tonic::transport::server::{Connected, TcpConnectInfo};

use super::{Events, HandshakeFailure, Side, TlsEvent, TlsEventCallback};

/// How long a peer has to complete the handshake before the connection is
/// dropped. Bounds what an idle or plaintext connection can hold open.
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// Completed connections waiting for the server to take them.
const ACCEPT_QUEUE: usize = 64;
/// Connections that may be mid-handshake (or waiting to be handed to the
/// server) at once. A connection accepted beyond this is dropped at once, not
/// queued: peers that connect and say nothing can hold at most this many
/// sockets and tasks, each for at most [`HANDSHAKE_TIMEOUT`], and they never
/// make a real client WAIT behind them — the loop keeps accepting.
const MAX_PENDING_CONNECTIONS: usize = 4096;

/// At most one "dropping new connections" (or "accept failed") log line per
/// this interval.
const DROP_LOG_INTERVAL: Duration = Duration::from_secs(10);
/// Pause after a failed `accept(2)` (for example out of file descriptors), so
/// the loop does not spin.
const ACCEPT_ERROR_BACKOFF: Duration = Duration::from_millis(100);

/// An accepted connection, after its TLS handshake.
#[derive(Debug)]
pub struct TlsIo {
    stream: TlsStream<TcpStream>,
}

impl TlsIo {
    /// The peer's address.
    ///
    /// # Errors
    ///
    /// If the socket is no longer connected.
    pub fn remote_addr(&self) -> io::Result<SocketAddr> {
        self.stream.get_ref().0.peer_addr()
    }
}

impl AsyncRead for TlsIo {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}

impl AsyncWrite for TlsIo {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}

/// tonic's connection info (`Request::remote_addr`), as for a plain TCP listener.
impl Connected for TlsIo {
    type ConnectInfo = TcpConnectInfo;

    fn connect_info(&self) -> Self::ConnectInfo {
        self.stream.get_ref().0.connect_info()
    }
}

/// A listener that accepts TCP connections, completes the TLS handshake on each
/// (concurrently, each bounded by [`HANDSHAKE_TIMEOUT`]) and yields only the
/// ones that succeed. A failed handshake is dropped and reported as
/// [`TlsEvent::HandshakeFailed`]; there is no plaintext fallback.
///
/// - axum: `axum::serve(listener, app)`. For
///   `into_make_service_with_connect_info::<SocketAddr>()`, wrap it with
///   `axum::serve::ListenerExt::tap_io(|_| {})` — axum provides the
///   `ConnectInfo<SocketAddr>` impl for a tapped listener, not a bare custom one.
/// - tonic: `Server::serve_with_incoming_shutdown(listener.into_incoming(), ..)`.
#[derive(Debug)]
pub struct TlsListener {
    connections: mpsc::Receiver<(TlsIo, SocketAddr)>,
    local_addr: SocketAddr,
    accept_loop: JoinHandle<()>,
}

impl TlsListener {
    /// Bind `addr` and start accepting.
    ///
    /// # Errors
    ///
    /// If the address cannot be bound.
    pub async fn bind(
        addr: SocketAddr,
        config: Arc<ServerConfig>,
        on_event: Option<TlsEventCallback>,
    ) -> io::Result<Self> {
        Self::from_tcp(TcpListener::bind(addr).await?, config, on_event)
    }

    /// Start accepting on an already-bound listener.
    ///
    /// # Errors
    ///
    /// If the listener's local address cannot be read.
    pub fn from_tcp(
        tcp: TcpListener,
        config: Arc<ServerConfig>,
        on_event: Option<TlsEventCallback>,
    ) -> io::Result<Self> {
        let local_addr = tcp.local_addr()?;
        let (tx, connections) = mpsc::channel(ACCEPT_QUEUE);
        let acceptor = TlsAcceptor::from(config);
        let events = Events::new(on_event);
        let accept_loop = tokio::spawn(accept_loop(tcp, acceptor, tx, events));
        Ok(Self {
            connections,
            local_addr,
            accept_loop,
        })
    }

    /// The bound address.
    #[must_use]
    pub const fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// The stream of connections tonic's `serve_with_incoming` takes.
    #[must_use]
    pub fn into_incoming(self) -> TlsIncoming {
        TlsIncoming { listener: self }
    }
}

impl Drop for TlsListener {
    fn drop(&mut self) {
        self.accept_loop.abort();
    }
}

async fn accept_loop(
    tcp: TcpListener,
    acceptor: TlsAcceptor,
    tx: mpsc::Sender<(TlsIo, SocketAddr)>,
    events: Events,
) {
    let pending = Arc::new(Semaphore::new(MAX_PENDING_CONNECTIONS));
    let mut last_drop_log: Option<std::time::Instant> = None;
    let mut dropped_since_log: u64 = 0;
    let mut last_accept_error_log: Option<std::time::Instant> = None;
    let mut accept_errors_since_log: u64 = 0;
    loop {
        let (stream, remote) = match tcp.accept().await {
            Ok(accepted) => accepted,
            Err(error) => {
                // A persistent error (out of file descriptors) recurs every
                // backoff: say it once per interval, with the count.
                accept_errors_since_log += 1;
                if last_accept_error_log.is_none_or(|at| at.elapsed() >= DROP_LOG_INTERVAL) {
                    tracing::warn!(target: "common.tls", %error, failures = accept_errors_since_log, "accept failed");
                    last_accept_error_log = Some(std::time::Instant::now());
                    accept_errors_since_log = 0;
                }
                tokio::time::sleep(ACCEPT_ERROR_BACKOFF).await;
                continue;
            }
        };
        // Held until the connection is handed over or dropped. Never awaited:
        // accepting must not stall behind slow handshakes.
        let Ok(permit) = Arc::clone(&pending).try_acquire_owned() else {
            // The counter carries the rate; the log says it once per interval,
            // so its volume does not scale with a flood.
            dropped_since_log += 1;
            if last_drop_log.is_none_or(|at| at.elapsed() >= DROP_LOG_INTERVAL) {
                tracing::warn!(target: "common.tls", limit = MAX_PENDING_CONNECTIONS, dropped = dropped_since_log, "too many pending TLS handshakes; dropping new connections");
                last_drop_log = Some(std::time::Instant::now());
                dropped_since_log = 0;
            }
            events.emit(TlsEvent::HandshakeFailed {
                side: Side::Server,
                reason: HandshakeFailure::Other,
            });
            continue;
        };
        // What tonic and hyper set on their own TCP listeners; without it small
        // responses wait on Nagle.
        if let Err(error) = stream.set_nodelay(true) {
            tracing::debug!(target: "common.tls", %error, "set_nodelay failed");
        }
        let acceptor = acceptor.clone();
        let tx = tx.clone();
        let events = events.clone();
        // One task per handshake: a slow or silent peer never delays another.
        tokio::spawn(async move {
            let _permit = permit;
            let reason =
                match tokio::time::timeout(HANDSHAKE_TIMEOUT, acceptor.accept(stream)).await {
                    Ok(Ok(stream)) => {
                        // The receiver is gone only when the listener was dropped.
                        let _ = tx.send((TlsIo { stream }, remote)).await;
                        return;
                    }
                    Ok(Err(error)) => HandshakeFailure::from_io(&error),
                    Err(_) => HandshakeFailure::Timeout,
                };
            tracing::debug!(target: "common.tls", reason = reason.as_str(), "inbound TLS handshake failed");
            events.emit(TlsEvent::HandshakeFailed {
                side: Side::Server,
                reason,
            });
        });
    }
}

impl axum::serve::Listener for TlsListener {
    type Io = TlsIo;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        if let Some(connection) = self.connections.recv().await {
            return connection;
        }
        // The accept loop only ends when this listener is dropped, so this
        // should be unreachable. If it is reached the port accepts nothing
        // from here on: say so loudly (probes then fail with a cause on
        // record), and never return a made-up connection.
        tracing::error!(
            target: "common.tls",
            addr = %self.local_addr,
            "TLS accept loop ended; this listener accepts no further connections"
        );
        std::future::pending().await
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        Ok(self.local_addr)
    }
}

/// [`TlsListener`] as a `Stream` of connections, for tonic.
#[derive(Debug)]
pub struct TlsIncoming {
    listener: TlsListener,
}

impl futures::Stream for TlsIncoming {
    type Item = io::Result<TlsIo>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.listener
            .connections
            .poll_recv(cx)
            .map(|next| next.map(|(io, _)| Ok(io)))
    }
}
