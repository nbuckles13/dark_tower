//! Meeting Controller gRPC Client for Media Handler.
//!
//! Provides a client for MH→MC communication per R-16/R-17:
//! - `NotifyParticipantConnected` — inform MC when a participant establishes
//!   a WebTransport connection to this MH
//! - `NotifyParticipantDisconnected` — inform MC when a participant's
//!   WebTransport connection drops
//!
//! # Security (ADR-0003)
//!
//! - OAuth 2.0 tokens authenticate MH to MC (via `TokenReceiver`)
//! - Tokens are automatically refreshed by `TokenManager` background task
//! - Token values are never logged
//!
//! # Connection Pattern
//!
//! Like MC's `MhClient`, `McClient` creates a new Channel per call because
//! different meetings may be assigned to different MC instances, each with
//! its own gRPC endpoint.

use crate::errors::MhError;
use crate::observability::metrics;
use common::observability::otel_grpc::client_interceptor;
use common::token_manager::TokenReceiver;
use proto_gen::dark_tower::internal::v1::media_coordination_service_client::MediaCoordinationServiceClient;
use proto_gen::dark_tower::internal::v1::{
    NotifyParticipantConnectedRequest, NotifyParticipantConnectedResponse,
    NotifyParticipantDisconnectedRequest,
};
use std::time::Duration;
use tonic::service::interceptor::InterceptedService;
use tonic::transport::{Channel, Endpoint};
use tonic::Request;
use tracing::{debug, error, instrument, warn};

/// Default timeout for MC RPC calls.
const MC_RPC_TIMEOUT: Duration = Duration::from_secs(10);

/// Default connect timeout for MC.
pub(crate) const MC_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// Maximum number of retry attempts for notification delivery.
pub const MAX_RETRY_ATTEMPTS: u32 = 3;

/// Base delay for exponential backoff between retries.
const RETRY_BASE_DELAY: Duration = Duration::from_secs(1);

/// The time one notification call spends in backoff sleeps when EVERY attempt
/// fails at once (an unreachable endpoint): the floor of its retry budget.
/// Derived from the retry constants, never restated by callers.
#[must_use]
pub fn retry_backoff_floor() -> Duration {
    (0..MAX_RETRY_ATTEMPTS.saturating_sub(1))
        .map(|i| RETRY_BASE_DELAY.saturating_mul(1 << i))
        .sum()
}

/// The worst case one notification call can take: every attempt times out on
/// connect and RPC, plus the backoff sleeps between them.
#[must_use]
pub fn retry_budget_ceiling() -> Duration {
    (MC_CONNECT_TIMEOUT + MC_RPC_TIMEOUT).saturating_mul(MAX_RETRY_ATTEMPTS) + retry_backoff_floor()
}

/// MC client for MH→MC notification RPCs.
///
/// Holds a `TokenReceiver` for Bearer auth. Creates a new gRPC channel
/// per call since MC endpoints vary per meeting assignment.
pub struct McClient {
    /// Token receiver for dynamically refreshed OAuth tokens.
    token_rx: TokenReceiver,
    /// First backoff delay between notification retries. Production is
    /// always [`RETRY_BASE_DELAY`]; only [`McClient::with_retry_base_delay`]
    /// (tests) changes it. The attempt count is never configurable.
    retry_base_delay: Duration,
    /// Dials an MC over TLS and verifies it is an MC (ADR-0041 §2).
    connector: common::tls::GrpcTlsConnector,
}

impl McClient {
    /// Create a new MC client.
    ///
    /// # Arguments
    ///
    /// * `token_rx` - Token receiver for dynamically refreshed OAuth tokens
    /// * `connector` - the TLS connector that verifies the MC service
    ///   (ADR-0041 §2): MC endpoints arrive in `RegisterMeeting` as pod IPs, so
    ///   the certificate is checked for the MC service name, not the address.
    #[must_use]
    pub fn new(token_rx: TokenReceiver, connector: common::tls::GrpcTlsConnector) -> Self {
        Self {
            token_rx,
            retry_base_delay: RETRY_BASE_DELAY,
            connector,
        }
    }

    /// FOR TESTS: [`Self::new`] with a shorter first backoff, so a test can
    /// drive the real retry path to `MAX_RETRY_ATTEMPTS` without seconds of
    /// wall-clock backoff. Production never calls this.
    #[must_use]
    pub fn with_retry_base_delay(
        token_rx: TokenReceiver,
        retry_base_delay: Duration,
        connector: common::tls::GrpcTlsConnector,
    ) -> Self {
        Self {
            token_rx,
            retry_base_delay,
            connector,
        }
    }

    /// Notify MC that a participant has connected to this MH.
    ///
    /// Creates a new gRPC channel to the specified MC endpoint and sends
    /// a `NotifyParticipantConnected` RPC. The MC validates the Bearer token
    /// cryptographically via JWKS.
    ///
    /// # Arguments
    ///
    /// * `mc_grpc_endpoint` - gRPC endpoint of the target MC
    /// * `meeting_id` - Meeting the participant connected to
    /// * `participant_id` - Participant who connected (from JWT `sub` claim)
    /// * `handler_id` - This MH instance's identifier
    /// * `connection_id` - This WebTransport session's opaque id (see below)
    ///
    /// # `connection_id`
    ///
    /// The per-session uuid minted once at accept. MC keys live connectivity on
    /// `(handler, connection_id)`, so it is what lets a stale disconnect from a
    /// superseded session be told apart from the live one. Two rules, both owed
    /// by the CALLER and both stated at `internal.proto`: never reuse an id
    /// within the process, and send the SAME id on every retry of this call and
    /// on the session's `NotifyParticipantDisconnected`. It is not an identity
    /// and not authorization input — participant identity is `participant_id`
    /// alone, and is never re-derived from this.
    ///
    /// # Returns
    ///
    /// **MC's response, which is load-bearing rather than an ack.** It carries
    /// the `sender_id` MC allocated to `participant_id`, and MH cannot start a
    /// media session without it — see
    /// `crate::webtransport::connection` for the ordering and
    /// `internal.proto`'s `NotifyParticipantConnectedResponse` for the value
    /// semantics. The response's `acknowledged` field answers a *different*
    /// question (received-and-parsed) and must not gate the media session.
    ///
    /// # Errors
    ///
    /// Returns `MhError::McEndpointInvalid` if the endpoint MC was registered
    /// with cannot be dialled — a registration fault, which the media path
    /// counts separately from a reachability fault.
    /// Returns `MhError::Grpc` if the connection or RPC fails.
    #[instrument(skip_all, fields(meeting_id = %meeting_id), target = "mh.grpc.mc_client")]
    pub async fn notify_participant_connected(
        &self,
        mc_grpc_endpoint: &str,
        meeting_id: &str,
        participant_id: &str,
        handler_id: &str,
        connection_id: &str,
    ) -> Result<NotifyParticipantConnectedResponse, MhError> {
        // Built ONCE, outside the retry loop: every attempt clones this value,
        // so every retry carries the same `connection_id` by construction.
        let request = NotifyParticipantConnectedRequest {
            meeting_id: meeting_id.to_string(),
            participant_id: participant_id.to_string(),
            handler_id: handler_id.to_string(),
            connection_id: connection_id.to_string(),
        };

        self.send_with_retry(
            mc_grpc_endpoint,
            meeting_id,
            "connected",
            |mut client, req| {
                Box::pin(async move { client.notify_participant_connected(req).await })
            },
            request,
            client_interceptor(),
        )
        .await
    }

    /// Notify MC that a participant has disconnected from this MH.
    ///
    /// Creates a new gRPC channel to the specified MC endpoint and sends
    /// a `NotifyParticipantDisconnected` RPC. The MC validates the Bearer token
    /// cryptographically via JWKS.
    ///
    /// # Arguments
    ///
    /// * `mc_grpc_endpoint` - gRPC endpoint of the target MC
    /// * `meeting_id` - Meeting the participant disconnected from
    /// * `participant_id` - Participant who disconnected
    /// * `handler_id` - This MH instance's identifier
    /// * `connection_id` - The SAME id this session's
    ///   `notify_participant_connected` carried. A disconnect is terminal for
    ///   its id: MC retires only this session's entry, never a sibling session's
    /// * `reason` - Disconnect reason (proto `DisconnectReason` enum value)
    ///
    /// # Errors
    ///
    /// Returns `MhError::McEndpointInvalid` if the endpoint MC was registered
    /// with cannot be dialled — a registration fault, which the media path
    /// counts separately from a reachability fault.
    /// Returns `MhError::Grpc` if the connection or RPC fails.
    #[instrument(skip_all, fields(meeting_id = %meeting_id), target = "mh.grpc.mc_client")]
    pub async fn notify_participant_disconnected(
        &self,
        mc_grpc_endpoint: &str,
        meeting_id: &str,
        participant_id: &str,
        handler_id: &str,
        connection_id: &str,
        reason: i32,
    ) -> Result<(), MhError> {
        let request = NotifyParticipantDisconnectedRequest {
            meeting_id: meeting_id.to_string(),
            participant_id: participant_id.to_string(),
            handler_id: handler_id.to_string(),
            connection_id: connection_id.to_string(),
            reason,
        };

        self.send_with_retry(
            mc_grpc_endpoint,
            meeting_id,
            "disconnected",
            |mut client, req| {
                Box::pin(async move { client.notify_participant_disconnected(req).await })
            },
            request,
            client_interceptor(),
        )
        .await
        .map(|_response| ())
    }

    /// Send an RPC with retry and exponential backoff.
    ///
    /// Retries up to `MAX_RETRY_ATTEMPTS` times with delays of 1s, 2s, 4s.
    /// Does not retry on `UNAUTHENTICATED` or `PERMISSION_DENIED` (security:
    /// retrying won't fix auth issues, and repeated attempts could trigger
    /// rate limiting).
    ///
    /// `interceptor` (R-56) injects the active `OTel` context into outbound
    /// metadata; it is `Clone` (stateless — reads `tracing::Span::current()`
    /// at call time) so each retry attempt gets its own clone rather than
    /// sharing one across `try_send` calls.
    async fn send_with_retry<T, R, F, I>(
        &self,
        mc_grpc_endpoint: &str,
        meeting_id: &str,
        event: &str,
        rpc_fn: F,
        request: T,
        interceptor: I,
    ) -> Result<R, MhError>
    where
        T: Clone + prost::Message,
        R: std::fmt::Debug,
        I: tonic::service::Interceptor + Clone + Send + Sync + 'static,
        F: Fn(
            MediaCoordinationServiceClient<InterceptedService<Channel, I>>,
            Request<T>,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<tonic::Response<R>, tonic::Status>> + Send>,
        >,
    {
        let mut delay = self.retry_base_delay;

        for attempt in 1..=MAX_RETRY_ATTEMPTS {
            match self
                .try_send(mc_grpc_endpoint, &request, &rpc_fn, interceptor.clone())
                .await
            {
                Ok(response) => {
                    metrics::record_mc_notification(event, "success");
                    return Ok(response);
                }
                Err(e) => {
                    // Do not retry an error whose outcome cannot change.
                    if is_terminal_error(&e) {
                        warn!(
                            target: "mh.grpc.mc_client",
                            error = %e,
                            meeting_id = %meeting_id,
                            event = %event,
                            "MC notification failed terminally, not retrying"
                        );
                        metrics::record_mc_notification(event, "error");
                        return Err(e);
                    }

                    if attempt == MAX_RETRY_ATTEMPTS {
                        warn!(
                            target: "mh.grpc.mc_client",
                            error = %e,
                            meeting_id = %meeting_id,
                            event = %event,
                            attempts = MAX_RETRY_ATTEMPTS,
                            "MC notification failed after all retries"
                        );
                        metrics::record_mc_notification(event, "error");
                        return Err(e);
                    }

                    debug!(
                        target: "mh.grpc.mc_client",
                        error = %e,
                        meeting_id = %meeting_id,
                        event = %event,
                        attempt = attempt,
                        retry_delay_ms = delay.as_millis(),
                        "MC notification failed, will retry"
                    );

                    tokio::time::sleep(delay).await;
                    delay *= 2;
                }
            }
        }

        // Unreachable: `1..=MAX_RETRY_ATTEMPTS` is non-empty and every arm of
        // the loop body returns. Stated as an error rather than `Ok(())`
        // because there is no response to return here and inventing one would
        // be a silent success on a path that cannot be reached.
        Err(MhError::Internal(
            "MC notification retry loop exited without a terminal outcome".to_string(),
        ))
    }

    /// Attempt a single RPC call to MC.
    async fn try_send<T, R, F, I>(
        &self,
        mc_grpc_endpoint: &str,
        request: &T,
        rpc_fn: &F,
        interceptor: I,
    ) -> Result<R, MhError>
    where
        T: Clone + prost::Message,
        R: std::fmt::Debug,
        I: tonic::service::Interceptor + Clone + Send + Sync + 'static,
        F: Fn(
            MediaCoordinationServiceClient<InterceptedService<Channel, I>>,
            Request<T>,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<tonic::Response<R>, tonic::Status>> + Send>,
        >,
    {
        // Create channel to the specific MC endpoint
        let channel = Endpoint::from_shared(mc_grpc_endpoint.to_string())
            .map_err(|e| {
                error!(
                    target: "mh.grpc.mc_client",
                    error = %e,
                    "Invalid MC endpoint"
                );
                MhError::McEndpointInvalid(format!("Invalid MC endpoint: {e}"))
            })?
            .connect_timeout(MC_CONNECT_TIMEOUT)
            .timeout(MC_RPC_TIMEOUT)
            .connect_with_connector(self.connector.clone())
            .await
            .map_err(|e| {
                debug!(
                    target: "mh.grpc.mc_client",
                    error = %e,
                    "Failed to connect to MC"
                );
                MhError::Grpc(format!("Failed to connect to MC: {e}"))
            })?;

        // R-56: inject the active OTel context as outbound traceparent/tracestate.
        let client = MediaCoordinationServiceClient::with_interceptor(channel, interceptor);

        let grpc_request = self.add_auth(request.clone())?;

        let response = rpc_fn(client, grpc_request).await.map_err(|status| {
            debug!(
                target: "mh.grpc.mc_client",
                error = %status,
                code = ?status.code(),
                "MC notification RPC failed"
            );
            // Map auth status codes to JwtValidation so retry logic can
            // distinguish them without fragile string matching (S-1).
            if status.code() == tonic::Code::Unauthenticated
                || status.code() == tonic::Code::PermissionDenied
            {
                return MhError::JwtValidation("MC rejected service token".to_string());
            }
            MhError::Grpc(format!("MC notification RPC failed: {status}"))
        })?;

        Ok(response.into_inner())
    }

    /// Add authorization header to a request, through the crate's one
    /// header builder ([`super::authorized_request`]).
    fn add_auth<T>(&self, request: T) -> Result<Request<T>, MhError> {
        super::authorized_request(&self.token_rx, request).map_err(|e| {
            error!(
                target: "mh.grpc.mc_client",
                error = %e,
                "Authorization header parse failed"
            );
            e
        })
    }
}

/// Whether retrying this error could ever produce a different result.
///
/// Two classes, both deterministic on the input rather than on the network:
///
/// - `JwtValidation` — mapped from tonic `UNAUTHENTICATED` / `PERMISSION_DENIED`
///   in `try_send`. Retrying will not fix an auth failure, and repeated attempts
///   can trip rate limiting.
/// - `McEndpointInvalid` — the endpoint string the meeting was registered with
///   does not parse. **The retry never even reaches the network**: every attempt
///   re-parses the same string and fails identically, so the only effect of
///   retrying is to burn the backoff. That matters more than it used to: since
///   `NotifyParticipantConnected` became a blocking precondition for a media
///   session, this delay is a connection held open for a fault that cannot
///   resolve, and the decline it is owed is already certain at the first
///   attempt.
fn is_terminal_error(err: &MhError) -> bool {
    matches!(
        err,
        MhError::JwtValidation(_) | MhError::McEndpointInvalid(_)
    )
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn test_mc_rpc_timeout_constants() {
        assert_eq!(MC_RPC_TIMEOUT, Duration::from_secs(10));
        assert_eq!(MC_CONNECT_TIMEOUT, Duration::from_secs(5));
    }

    #[test]
    fn test_retry_constants() {
        assert_eq!(MAX_RETRY_ATTEMPTS, 3);
        assert_eq!(RETRY_BASE_DELAY, Duration::from_secs(1));
    }

    /// Helper to create a mock `TokenReceiver` for testing.
    fn mock_token_receiver() -> TokenReceiver {
        use common::secret::SecretString;
        use std::sync::OnceLock;
        use tokio::sync::watch;

        static TOKEN_SENDER: OnceLock<watch::Sender<SecretString>> = OnceLock::new();

        let sender = TOKEN_SENDER.get_or_init(|| {
            let (tx, _rx) = watch::channel(SecretString::from("test-token"));
            tx
        });

        TokenReceiver::from_test_channel(sender.subscribe())
    }

    #[tokio::test]
    async fn test_mc_client_creation() {
        let token_rx = mock_token_receiver();
        let _client = McClient::new(
            token_rx,
            common::tls::testing::TestTls::new("mc-service.test").grpc_connector(),
        );
    }

    #[tokio::test]
    async fn test_notify_connected_invalid_endpoint() {
        let token_rx = mock_token_receiver();
        let client = McClient::new(
            token_rx,
            common::tls::testing::TestTls::new("mc-service.test").grpc_connector(),
        );

        let result = client
            .notify_participant_connected("", "meeting-1", "user-1", "mh-1", "conn-1")
            .await;

        // Pinned to the exact variant, not `Config | Grpc`: the media path now
        // routes this to `declined_mc_endpoint_unknown` (a registration fault)
        // and everything else to `declined_mc_unavailable` (a reachability
        // fault), so a widened match here would let that split silently invert.
        assert!(
            matches!(&result, Err(MhError::McEndpointInvalid(_))),
            "an empty endpoint is a REGISTRATION fault and must be distinguishable from a \
             reachability failure, got: {result:?}"
        );
    }

    #[tokio::test]
    async fn test_notify_disconnected_invalid_endpoint() {
        let token_rx = mock_token_receiver();
        let client = McClient::new(
            token_rx,
            common::tls::testing::TestTls::new("mc-service.test").grpc_connector(),
        );

        let result = client
            .notify_participant_disconnected("", "meeting-1", "user-1", "mh-1", "conn-1", 1)
            .await;

        assert!(
            matches!(&result, Err(MhError::McEndpointInvalid(_))),
            "Expected Config or Grpc error, got: {result:?}"
        );
    }

    #[tokio::test]
    async fn test_notify_connected_unreachable_endpoint() {
        let token_rx = mock_token_receiver();
        let client = McClient::new(
            token_rx,
            common::tls::testing::TestTls::new("mc-service.test").grpc_connector(),
        );

        let result = client
            .notify_participant_connected(
                "http://127.0.0.1:59997",
                "meeting-1",
                "user-1",
                "mh-1",
                "conn-1",
            )
            .await;

        assert!(
            matches!(&result, Err(MhError::Grpc(msg)) if msg.contains("Failed to connect")),
            "Expected Grpc connection error, got: {result:?}"
        );
    }

    #[tokio::test]
    async fn test_notify_disconnected_unreachable_endpoint() {
        let token_rx = mock_token_receiver();
        let client = McClient::new(
            token_rx,
            common::tls::testing::TestTls::new("mc-service.test").grpc_connector(),
        );

        let result = client
            .notify_participant_disconnected(
                "http://127.0.0.1:59996",
                "meeting-1",
                "user-1",
                "mh-1",
                "conn-1",
                1,
            )
            .await;

        assert!(
            matches!(&result, Err(MhError::Grpc(msg)) if msg.contains("Failed to connect")),
            "Expected Grpc connection error, got: {result:?}"
        );
    }

    #[test]
    fn test_is_terminal_error_jwt_validation() {
        let err = MhError::JwtValidation("MC rejected service token".to_string());
        assert!(is_terminal_error(&err));
    }

    /// An unparsable endpoint is terminal: every retry re-parses the same string
    /// and fails identically without reaching the network, so retrying only
    /// burns the backoff while holding a connection open for a fault that
    /// cannot resolve.
    #[test]
    fn test_is_terminal_error_unusable_endpoint() {
        let err = MhError::McEndpointInvalid("Invalid MC endpoint: invalid URI".to_string());
        assert!(is_terminal_error(&err));
    }

    /// A refused connection is NOT terminal — MC may be mid-restart, which is
    /// the case the retry budget exists for.
    #[test]
    fn test_is_terminal_error_other_grpc() {
        let err = MhError::Grpc("RPC failed: connection refused".to_string());
        assert!(!is_terminal_error(&err));
    }

    #[test]
    fn test_is_terminal_error_non_grpc() {
        let err = MhError::Config("bad config".to_string());
        assert!(!is_terminal_error(&err));
    }
}
