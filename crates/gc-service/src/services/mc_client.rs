//! Meeting Controller gRPC Client.
//!
//! Provides a client for GC→MC communication per ADR-0010 Section 4a.
//! Includes connection pooling via tonic Channel caching.
//!
//! # Security
//!
//! - Service tokens authenticate GC to MC
//! - Connection reuse via channel pooling
//! - Timeouts prevent hanging connections
//! - Error messages are generic to prevent information leakage

use crate::errors::GcError;
use crate::observability::metrics;
use crate::observability::metrics::MC_METHOD_ASSIGN_MEETING_WITH_MH;
use crate::repositories::AssignmentId;
use crate::services::mh_selection::MhAssignmentInfo;
use common::secret::ExposeSecret;
use common::token_manager::TokenReceiver;
use proto_gen::dark_tower::internal::v1::meeting_controller_service_client::MeetingControllerServiceClient;
use proto_gen::dark_tower::internal::v1::{
    AssignMeetingWithMhRequest, AssignMeetingWithMhResponse, MhAssignment,
};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::RwLock;
use tonic::transport::{Channel, Endpoint};
use tonic::Request;
use tracing::{error, instrument, warn};

/// Default timeout for MC RPC calls in seconds.
const MC_RPC_TIMEOUT_SECS: u64 = 10;

/// Default connect timeout in seconds.
const MC_CONNECT_TIMEOUT_SECS: u64 = 5;

/// Reason for MC rejecting an assignment (mirrors proto enum).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McRejectionReason {
    /// Unknown/unspecified reason.
    Unspecified,
    /// MC is at capacity.
    AtCapacity,
    /// MC is draining (graceful shutdown).
    Draining,
    /// MC is unhealthy.
    Unhealthy,
    /// GC sent a malformed assignment request (proto-level contract violation:
    /// empty `mh_assignments`, or an `MhAssignment` with an empty `grpc_endpoint`).
    /// A GC-side defect, not a controller problem — retrying the pool cannot help,
    /// so GC fails fast (see `mc_assignment.rs`) instead of walking candidates.
    InvalidRequest,
}

impl From<i32> for McRejectionReason {
    fn from(value: i32) -> Self {
        match value {
            1 => McRejectionReason::AtCapacity,
            2 => McRejectionReason::Draining,
            3 => McRejectionReason::Unhealthy,
            4 => McRejectionReason::InvalidRequest,
            // Unknown/future values (incl. a `4` from an MC newer than an
            // un-upgraded GC) degrade to Unspecified — never mis-parsed, and
            // `accepted: bool` remains the only gate.
            _ => McRejectionReason::Unspecified,
        }
    }
}

/// Result of an MC assignment attempt.
#[derive(Debug)]
pub enum McAssignmentResult {
    /// MC accepted the assignment.
    Accepted,
    /// MC rejected the assignment.
    Rejected(McRejectionReason),
}

/// MC client with connection pooling.
///
/// Maintains a cache of gRPC channels to avoid connection churn.
pub struct McClient {
    /// Cached channels by endpoint.
    channels: Arc<RwLock<HashMap<String, Channel>>>,
    /// Token receiver for dynamic OAuth tokens from TokenManager.
    token_receiver: TokenReceiver,
    /// Dials an MC endpoint over TLS and verifies it IS an MC (ADR-0041 §2):
    /// endpoints are registered pod IPs, so the certificate is checked for the
    /// MC service name, not for the address.
    connector: common::tls::GrpcTlsConnector,
}

impl McClient {
    /// Create a new MC client.
    ///
    /// # Arguments
    ///
    /// * `token_receiver` - Receiver for dynamically refreshed OAuth tokens
    /// * `connector` - the TLS connector that verifies the MC service
    pub fn new(token_receiver: TokenReceiver, connector: common::tls::GrpcTlsConnector) -> Self {
        Self {
            channels: Arc::new(RwLock::new(HashMap::new())),
            token_receiver,
            connector,
        }
    }

    /// Get or create a channel to an MC endpoint.
    async fn get_channel(&self, endpoint: &str) -> Result<Channel, GcError> {
        // Check cache first
        {
            let channels = self.channels.read().await;
            if let Some(channel) = channels.get(endpoint) {
                return Ok(channel.clone());
            }
        }

        // Create new channel
        let channel = Endpoint::from_shared(endpoint.to_string())
            .map_err(|e| {
                error!(target: "gc.services.mc_client", error = %e, endpoint = %endpoint, "Invalid MC endpoint");
                GcError::ServiceUnavailable("Invalid meeting controller endpoint".to_string())
            })?
            .connect_timeout(Duration::from_secs(MC_CONNECT_TIMEOUT_SECS))
            .timeout(Duration::from_secs(MC_RPC_TIMEOUT_SECS))
            .connect_with_connector(self.connector.clone())
            .await
            .map_err(|e| {
                warn!(target: "gc.services.mc_client", error = %e, endpoint = %endpoint, "Failed to connect to MC");
                GcError::ServiceUnavailable("Meeting controller unavailable".to_string())
            })?;

        // Cache the channel
        {
            let mut channels = self.channels.write().await;
            channels.insert(endpoint.to_string(), channel.clone());
        }

        Ok(channel)
    }

    /// Assign a meeting to an MC with MH assignments.
    ///
    /// # Arguments
    ///
    /// * `mc_endpoint` - gRPC endpoint of the MC
    /// * `meeting_id` - Meeting being assigned
    /// * `assignment_id` - This attempt's incarnation id (fresh per MC attempt)
    /// * `mh_assignments` - List of MH assignments
    /// * `gc_id` - ID of this GC instance
    ///
    /// # Returns
    ///
    /// Returns `McAssignmentResult::Accepted` if MC accepted, or
    /// `McAssignmentResult::Rejected` with the rejection reason.
    ///
    /// # Errors
    ///
    /// - `GcError::ServiceUnavailable` - MC unreachable or connection failed
    /// - `GcError::Internal` - Unexpected error
    #[instrument(skip_all, fields(mc_endpoint = %mc_endpoint, meeting_id = %meeting_id, gc_id = %gc_id))]
    pub async fn assign_meeting(
        &self,
        mc_endpoint: &str,
        meeting_id: &str,
        assignment_id: AssignmentId,
        mh_assignments: &[MhAssignmentInfo],
        gc_id: &str,
    ) -> Result<McAssignmentResult, GcError> {
        // Start timing before get_channel so connection failures are included in metrics
        let rpc_start = Instant::now();

        let channel = match self.get_channel(mc_endpoint).await {
            Ok(ch) => ch,
            Err(e) => {
                let duration = rpc_start.elapsed();
                metrics::record_grpc_mc_call(MC_METHOD_ASSIGN_MEETING_WITH_MH, "error", duration);
                metrics::record_error("mc_grpc", "connection_failed", 503);
                return Err(e);
            }
        };

        // Build the request
        let proto_assignments: Vec<MhAssignment> =
            mh_assignments.iter().map(MhAssignment::from).collect();

        let request = AssignMeetingWithMhRequest {
            meeting_id: meeting_id.to_string(),
            mh_assignments: proto_assignments,
            requesting_gc_id: gc_id.to_string(),
            assignment_id: assignment_id.to_string(),
        };

        // Add authorization header (token accessed via ExposeSecret from TokenReceiver)
        let mut grpc_request = Request::new(request);
        grpc_request.metadata_mut().insert(
            "authorization",
            format!("Bearer {}", self.token_receiver.token().expose_secret())
                .parse()
                .map_err(|e| {
                    error!(target: "gc.services.mc_client", error = %e, "Invalid service token format");
                    GcError::Internal(format!("Invalid service token format: {}", e))
                })?,
        );

        // Make the RPC call. R-56 surface (c): inject the active OTel context
        // into outbound gRPC metadata via task #24's client interceptor —
        // direct reuse, no new propagation logic here.
        let mut client = MeetingControllerServiceClient::with_interceptor(
            channel,
            common::observability::otel_grpc::client_interceptor(),
        );
        let response = client.assign_meeting_with_mh(grpc_request).await;
        let rpc_duration = rpc_start.elapsed();

        let response = response.map_err(|e| {
            metrics::record_grpc_mc_call(MC_METHOD_ASSIGN_MEETING_WITH_MH, "error", rpc_duration);
            metrics::record_error("mc_grpc", "service_unavailable", 503);
            warn!(target: "gc.services.mc_client", error = %e, mc_endpoint = %mc_endpoint, "MC RPC failed");
            GcError::ServiceUnavailable("Meeting controller unavailable".to_string())
        })?;

        let inner: AssignMeetingWithMhResponse = response.into_inner();

        if inner.accepted {
            metrics::record_grpc_mc_call(MC_METHOD_ASSIGN_MEETING_WITH_MH, "success", rpc_duration);
            tracing::info!(
                target: "gc.services.mc_client",
                meeting_id = %meeting_id,
                mc_endpoint = %mc_endpoint,
                "MC accepted meeting assignment"
            );
            Ok(McAssignmentResult::Accepted)
        } else {
            let reason = McRejectionReason::from(inner.rejection_reason);
            metrics::record_grpc_mc_call(
                MC_METHOD_ASSIGN_MEETING_WITH_MH,
                "rejected",
                rpc_duration,
            );
            tracing::warn!(
                target: "gc.services.mc_client",
                meeting_id = %meeting_id,
                mc_endpoint = %mc_endpoint,
                rejection_reason = ?reason,
                "MC rejected meeting assignment"
            );
            Ok(McAssignmentResult::Rejected(reason))
        }
    }
}

/// Trait for MC client operations (enables mocking).
#[async_trait::async_trait]
pub trait McClientTrait: Send + Sync {
    /// Assign a meeting to an MC, as incarnation `assignment_id`.
    async fn assign_meeting(
        &self,
        mc_endpoint: &str,
        meeting_id: &str,
        assignment_id: AssignmentId,
        mh_assignments: &[MhAssignmentInfo],
        gc_id: &str,
    ) -> Result<McAssignmentResult, GcError>;
}

#[async_trait::async_trait]
impl McClientTrait for McClient {
    async fn assign_meeting(
        &self,
        mc_endpoint: &str,
        meeting_id: &str,
        assignment_id: AssignmentId,
        mh_assignments: &[MhAssignmentInfo],
        gc_id: &str,
    ) -> Result<McAssignmentResult, GcError> {
        self.assign_meeting(
            mc_endpoint,
            meeting_id,
            assignment_id,
            mh_assignments,
            gc_id,
        )
        .await
    }
}

/// Mock MC client module for testing.
///
/// This module provides mock implementations of the MC client for use in tests.
/// Note: This is `pub` to allow integration tests in `tests/` to use it.
pub mod mock {

    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    /// Mock MC client for unit testing.
    pub struct MockMcClient {
        /// Responses to return (cycles through them).
        responses: Vec<McAssignmentResult>,
        /// Number of calls made.
        call_count: AtomicUsize,
        /// Whether to return errors.
        return_error: bool,
        /// How long each call takes before answering (models a slow MC, for
        /// the accept->commit budget).
        delay: Duration,
        /// Every `assignment_id` received, in call order.
        assignment_ids: Mutex<Vec<AssignmentId>>,
    }

    impl MockMcClient {
        /// Create a mock that always accepts.
        pub fn accepting() -> Self {
            Self {
                responses: vec![McAssignmentResult::Accepted],
                call_count: AtomicUsize::new(0),
                return_error: false,
                delay: Duration::ZERO,
                assignment_ids: Mutex::new(Vec::new()),
            }
        }

        /// Create a mock that always rejects with a reason.
        pub fn rejecting(reason: McRejectionReason) -> Self {
            Self {
                responses: vec![McAssignmentResult::Rejected(reason)],
                call_count: AtomicUsize::new(0),
                return_error: false,
                delay: Duration::ZERO,
                assignment_ids: Mutex::new(Vec::new()),
            }
        }

        /// Create a mock that returns custom responses in sequence.
        pub fn with_responses(responses: Vec<McAssignmentResult>) -> Self {
            Self {
                responses,
                call_count: AtomicUsize::new(0),
                return_error: false,
                delay: Duration::ZERO,
                assignment_ids: Mutex::new(Vec::new()),
            }
        }

        /// Create a mock that returns errors.
        pub fn failing() -> Self {
            Self {
                responses: vec![],
                call_count: AtomicUsize::new(0),
                return_error: true,
                delay: Duration::ZERO,
                assignment_ids: Mutex::new(Vec::new()),
            }
        }

        /// Make every call take `delay` before answering.
        #[must_use]
        pub fn with_delay(mut self, delay: Duration) -> Self {
            self.delay = delay;
            self
        }

        /// Get the number of calls made.
        pub fn call_count(&self) -> usize {
            self.call_count.load(Ordering::SeqCst)
        }

        /// Every `assignment_id` received, in call order.
        ///
        /// # Panics
        ///
        /// If the internal lock is poisoned (a test thread panicked).
        #[expect(
            clippy::expect_used,
            reason = "test mock: a poisoned lock is a test failure"
        )]
        pub fn received_assignment_ids(&self) -> Vec<AssignmentId> {
            self.assignment_ids.lock().expect("lock").clone()
        }
    }

    #[async_trait::async_trait]
    impl McClientTrait for MockMcClient {
        async fn assign_meeting(
            &self,
            _mc_endpoint: &str,
            _meeting_id: &str,
            assignment_id: AssignmentId,
            _mh_assignments: &[MhAssignmentInfo],
            _gc_id: &str,
        ) -> Result<McAssignmentResult, GcError> {
            let count = self.call_count.fetch_add(1, Ordering::SeqCst);
            if let Ok(mut ids) = self.assignment_ids.lock() {
                ids.push(assignment_id);
            }
            if !self.delay.is_zero() {
                tokio::time::sleep(self.delay).await;
            }

            if self.return_error {
                return Err(GcError::ServiceUnavailable(
                    "Mock MC client error".to_string(),
                ));
            }

            if self.responses.is_empty() {
                return Ok(McAssignmentResult::Accepted);
            }

            // Cycle through responses
            let idx = count % self.responses.len();
            match &self.responses[idx] {
                McAssignmentResult::Accepted => Ok(McAssignmentResult::Accepted),
                McAssignmentResult::Rejected(reason) => Ok(McAssignmentResult::Rejected(*reason)),
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[tokio::test]
        async fn test_mock_accepting() {
            let mock = MockMcClient::accepting();
            let result = mock
                .assign_meeting(
                    "https://mc:50051",
                    "meeting-1",
                    AssignmentId::new_v4(),
                    &[],
                    "gc-1",
                )
                .await
                .unwrap();

            assert!(matches!(result, McAssignmentResult::Accepted));
            assert_eq!(mock.call_count(), 1);
        }

        #[tokio::test]
        async fn test_mock_rejecting() {
            let mock = MockMcClient::rejecting(McRejectionReason::AtCapacity);
            let result = mock
                .assign_meeting(
                    "https://mc:50051",
                    "meeting-1",
                    AssignmentId::new_v4(),
                    &[],
                    "gc-1",
                )
                .await
                .unwrap();

            assert!(matches!(
                result,
                McAssignmentResult::Rejected(McRejectionReason::AtCapacity)
            ));
        }

        #[tokio::test]
        async fn test_mock_failing() {
            let mock = MockMcClient::failing();
            let result = mock
                .assign_meeting(
                    "https://mc:50051",
                    "meeting-1",
                    AssignmentId::new_v4(),
                    &[],
                    "gc-1",
                )
                .await;

            assert!(result.is_err());
        }

        #[tokio::test]
        async fn test_mock_cycling_responses() {
            let mock = MockMcClient::with_responses(vec![
                McAssignmentResult::Rejected(McRejectionReason::AtCapacity),
                McAssignmentResult::Rejected(McRejectionReason::Draining),
                McAssignmentResult::Accepted,
            ]);

            // First call: AtCapacity
            let r1 = mock
                .assign_meeting(
                    "https://mc:50051",
                    "meeting-1",
                    AssignmentId::new_v4(),
                    &[],
                    "gc-1",
                )
                .await
                .unwrap();
            assert!(matches!(
                r1,
                McAssignmentResult::Rejected(McRejectionReason::AtCapacity)
            ));

            // Second call: Draining
            let r2 = mock
                .assign_meeting(
                    "https://mc:50051",
                    "meeting-1",
                    AssignmentId::new_v4(),
                    &[],
                    "gc-1",
                )
                .await
                .unwrap();
            assert!(matches!(
                r2,
                McAssignmentResult::Rejected(McRejectionReason::Draining)
            ));

            // Third call: Accepted
            let r3 = mock
                .assign_meeting(
                    "https://mc:50051",
                    "meeting-1",
                    AssignmentId::new_v4(),
                    &[],
                    "gc-1",
                )
                .await
                .unwrap();
            assert!(matches!(r3, McAssignmentResult::Accepted));

            // Fourth call: cycles back to AtCapacity
            let r4 = mock
                .assign_meeting(
                    "https://mc:50051",
                    "meeting-1",
                    AssignmentId::new_v4(),
                    &[],
                    "gc-1",
                )
                .await
                .unwrap();
            assert!(matches!(
                r4,
                McAssignmentResult::Rejected(McRejectionReason::AtCapacity)
            ));

            assert_eq!(mock.call_count(), 4);
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use common::secret::SecretString;
    use tokio::sync::watch;

    #[test]
    fn test_rejection_reason_from_proto() {
        assert_eq!(McRejectionReason::from(0), McRejectionReason::Unspecified);
        assert_eq!(McRejectionReason::from(1), McRejectionReason::AtCapacity);
        assert_eq!(McRejectionReason::from(2), McRejectionReason::Draining);
        assert_eq!(McRejectionReason::from(3), McRejectionReason::Unhealthy);
        assert_eq!(
            McRejectionReason::from(4),
            McRejectionReason::InvalidRequest
        );
        // Unknown/future values fall through to Unspecified (forward-compat).
        assert_eq!(McRejectionReason::from(99), McRejectionReason::Unspecified);
    }

    #[tokio::test]
    async fn test_mc_client_new() {
        let (_tx, rx) = watch::channel(SecretString::from("test-token"));
        let token_receiver = TokenReceiver::from_watch_receiver(rx);
        let tls = common::tls::testing::TestTls::new("mc-service.test");
        let client = McClient::new(token_receiver, tls.grpc_connector());
        assert_eq!(client.token_receiver.token().expose_secret(), "test-token");
    }
}
