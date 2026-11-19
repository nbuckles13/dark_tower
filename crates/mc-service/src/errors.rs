//! Meeting Controller error types.
//!
//! Error types map to appropriate signaling `ErrorCode` values for client responses.
//! Internal details are logged server-side but not exposed to clients.

use thiserror::Error;

/// Which admission ceiling refused a new meeting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CapacityLimit {
    /// `MC_MAX_MEETINGS`: live meetings reached the cap (exact).
    Meetings,
    /// `MC_MAX_PARTICIPANTS`: live participants plus the per-meeting estimate
    /// would exceed the cap (an estimate by design).
    Participants,
}

impl CapacityLimit {
    /// Bounded log-field value: `meetings` | `participants`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Meetings => "meetings",
            Self::Participants => "participants",
        }
    }
}

/// The values an admission refusal compared (see [`McError::McCapacityExceeded`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CapacityRefusal {
    /// The ceiling that tripped.
    pub limit: CapacityLimit,
    /// The live count compared (meetings, or participants).
    pub live: u32,
    /// The configured cap it was compared against.
    pub max: u32,
}

/// Meeting Controller error type.
///
/// Maps to signaling `ErrorCode` values:
/// - `SessionBinding` errors: `UNAUTHORIZED` (2)
/// - `NotFound`: `NOT_FOUND` (4)
/// - `Conflict`: `CONFLICT` (5)
/// - Internal, Redis, Config, Grpc: `INTERNAL_ERROR` (6)
/// - `CapacityExceeded`: `CAPACITY_EXCEEDED` (7)
#[derive(Debug, Error)]
#[allow(dead_code)] // Error types used in Phase 6b+
pub enum McError {
    /// Redis operation failed.
    #[error("Redis error: {0}")]
    Redis(String),

    /// gRPC communication error (MC<->GC, MC<->MH).
    #[error("gRPC error: {0}")]
    Grpc(String),

    /// MC is not registered with GC (heartbeat returned NOT_FOUND).
    #[error("Not registered with GC")]
    NotRegistered,

    /// Configuration error.
    #[error("Configuration error: {0}")]
    Config(String),

    /// Caller sent a malformed gRPC request (proto-level contract violation).
    /// E.g., `AssignMeetingWithMh` with empty `mh_assignments` or empty
    /// `grpc_endpoint`. Distinct from `Config` (MC's own configuration) and
    /// `Internal` (unexpected MC failures).
    #[error("Invalid argument: {0}")]
    InvalidArgument(String),

    /// Session binding token validation failed.
    #[error("Session binding error: {0}")]
    SessionBinding(SessionBindingError),

    /// Meeting not found.
    #[error("Meeting not found: {0}")]
    MeetingNotFound(String),

    /// Participant not found.
    #[error("Participant not found: {0}")]
    ParticipantNotFound(String),

    /// Meeting is at capacity.
    #[error("Meeting at capacity: {0}")]
    MeetingCapacityExceeded(String),

    /// MC is at capacity (load shedding): the meeting controller's admission
    /// refused a new meeting. Carries which ceiling tripped and the values it
    /// compared, for the refusal log only (the wire answer stays a bare
    /// `AT_CAPACITY`).
    #[error("MC at capacity")]
    McCapacityExceeded(CapacityRefusal),

    /// MC is draining (graceful shutdown).
    #[error("MC is draining")]
    Draining,

    /// Meeting is migrating to another MC.
    #[error("Meeting is migrating: {new_mc_endpoint}")]
    Migrating { new_mc_endpoint: String },

    /// Fenced out by another MC (split-brain recovery).
    #[error("Fenced out: {0}")]
    FencedOut(String),

    /// Conflict error (e.g., participant already exists).
    #[error("Conflict: {0}")]
    Conflict(String),

    /// A create for a meeting id whose previous incarnation is still being
    /// released on its media handlers, refused because the queue behind that
    /// teardown is full.
    ///
    /// Its own variant — so its own `error_type` label — because it is the
    /// OPPOSITE investigation from a `Conflict`: `conflict` rising means
    /// clients double-joining (a client defect), this rising means teardowns
    /// are wedging and rejoins are being refused (an MC fault). The WIRE code
    /// is deliberately the same `CONFLICT` (5), so no client changes and no new
    /// client-visible vocabulary; only the operator-facing label splits.
    #[error("Meeting teardown in progress")]
    MeetingTeardownInProgress,

    /// JWT validation failed.
    #[error("JWT validation failed: {0}")]
    JwtValidation(String),

    /// Permission denied.
    #[error("Permission denied: {0}")]
    PermissionDenied(String),

    /// A joiner presented an identity public key of a length that was neither
    /// 0 nor exactly 32 bytes.
    ///
    /// **Absent does NOT produce this variant.** Length 0 is the contract's NO
    /// KEY PUBLISHED state and is admitted, landing on
    /// `mc_join_identity_key_presence_total{presence="absent"}` instead — so
    /// this variant means a client sent *something* and got the encoding wrong
    /// (PEM/JWK/base64 rather than the raw 32 bytes), never that a client has
    /// not implemented the field.
    ///
    /// Carries NO detail — not the length, not which check failed, not the
    /// bytes. Every rejected length produces this one variant, one client
    /// message and one metric label, so nothing is an oracle for the rejection
    /// cause (ADR-0036 §4).
    #[error("Identity key rejected")]
    IdentityKeyInvalid,

    /// The join's `supported_header_versions` lacks the current
    /// `media_protocol::frame::PROTOCOL_VERSION` (story 3 R-22: v3 is the only
    /// version; no allowlist, no floor). The counted signal for "old SDK meets
    /// new MC". Generic to the client: no version is echoed.
    #[error("Header version unsupported")]
    HeaderVersionUnsupported,

    /// `JoinRequest.published_kinds` named an unserved kind (`UNSPECIFIED`,
    /// `VIDEO_SCREEN`, an unknown value) or a duplicate (story 3 R-2).
    /// Rejected, never ignored.
    #[error("Publish kinds rejected")]
    PublishKindInvalid,

    /// The join-carried `receive_capability` failed the same parse as the
    /// post-join path. The specific cause is counted on
    /// `mc_media_receive_capability_declarations_total` (it rides here so ONE
    /// value feeds both counters); the join series counts the class.
    #[error("Receive capability rejected")]
    ReceiveCapabilityInvalid(crate::media_signaling::CapabilityOutcome),

    /// The join would neither publish nor receive: no publish kinds AND zero
    /// slots in the declaration AS SENT (before truncation; story 3 R-2).
    #[error("Join would neither publish nor receive")]
    PublishesAndReceivesNothing,

    /// A reconnect presented a publish set different from the membership's
    /// (story 3 R-2). Refused, never adopted; the roster entry is untouched.
    #[error("Reconnect publish set mismatch")]
    ReconnectPublishSetMismatch,

    /// A media-policy push did not confirm (ADR-0036 §8).
    ///
    /// The handler's reply did not prove that MC's forwarding policy is live:
    /// `applied_generation` was absent or not the value MC sent, or the
    /// transport mode MH echoed disagrees with the one MC declared.
    ///
    /// Fail loud, not warn-and-continue: an applied-not-received echo is what
    /// distinguishes real programming from a partial blackhole reporting
    /// healthy, so a push MC cannot confirm is an error even though the RPC
    /// itself succeeded and `accepted` was true.
    ///
    /// Carries the classification rather than a message string: the bounded
    /// `&'static str` the metric label needs is
    /// [`crate::media_routing::PolicyPushOutcome::label`], and the caller's
    /// retryable-versus-terminal decision needs the outcome itself
    /// ([`crate::media_routing::PolicyPushOutcome::disposition`]). One field
    /// serves both, and a sixth outcome is a compile error rather than a new
    /// unbounded string.
    #[error("Media policy push diverged: {}", .outcome.label())]
    MediaPolicyDivergence {
        /// Which of the four bounded outcomes the response classified as.
        outcome: crate::media_routing::PolicyPushOutcome,
        /// The generation the handler truthfully reports it has APPLIED, read
        /// off the reply the confirm step classified.
        ///
        /// Carried so the pusher can adopt it as a floor after an MC restart
        /// (`PolicyGenerations::adopt_floor`). Present only on this variant: a
        /// structurally rejected push is a gRPC error with no reply body, so
        /// there is no echo to carry. Not part of the display text — a
        /// generation is never a metric label.
        applied_generation: u64,
    },

    /// The handler answering a `RegisterMeeting` is not the incarnation MC
    /// dialed (`media_routing::handler_replaced`, ADR-0039 §7). TERMINAL for
    /// the dialed handler's push worker: no retry can reach an incarnation
    /// that is gone, nothing from the reply is credited, and the answering id
    /// is never adopted. Ids are logged, never carried here.
    #[error("RegisterMeeting answered by a different handler incarnation")]
    HandlerReplaced,

    /// Internal error with context.
    #[error("Internal error: {0}")]
    Internal(String),

    /// Token acquisition failed during startup.
    #[error("Token acquisition failed: {0}")]
    TokenAcquisition(String),

    /// Token acquisition timed out during startup.
    #[error("Token acquisition timed out")]
    TokenAcquisitionTimeout,
}

/// Session binding token validation errors (ADR-0023).
#[derive(Debug, Error)]
#[allow(dead_code)] // Error variants used in Phase 6b+
pub enum SessionBindingError {
    /// Binding token has expired (>30s TTL).
    #[error("Binding token expired")]
    TokenExpired,

    /// Binding token HMAC verification failed.
    #[error("Invalid binding token")]
    InvalidToken,

    /// Nonce has already been used (replay attack prevention).
    #[error("Nonce already used")]
    NonceReused,

    /// Correlation ID not found (session doesn't exist).
    #[error("Session not found")]
    SessionNotFound,

    /// User ID mismatch (JWT `user_id` doesn't match binding).
    #[error("User ID mismatch")]
    UserIdMismatch,
}

impl McError {
    /// Returns the signaling `ErrorCode` value for this error.
    #[allow(dead_code)] // Used in Phase 6b+
    pub fn error_code(&self) -> i32 {
        match self {
            McError::Redis(_)
            | McError::Grpc(_)
            | McError::Config(_)
            | McError::InvalidArgument(_)
            | McError::Internal(_)
            | McError::FencedOut(_)
            | McError::NotRegistered
            | McError::TokenAcquisition(_)
            | McError::TokenAcquisitionTimeout
            | McError::MediaPolicyDivergence { .. }
            | McError::HandlerReplaced => {
                6 // INTERNAL_ERROR
            }
            McError::SessionBinding(_) | McError::JwtValidation(_) => 2, // UNAUTHORIZED
            McError::PermissionDenied(_) => 3,                           // FORBIDDEN
            McError::MeetingNotFound(_) | McError::ParticipantNotFound(_) => 4, // NOT_FOUND
            McError::Conflict(_) => 5,                                   // CONFLICT
            McError::MeetingTeardownInProgress => 5,                     // CONFLICT (see variant)
            McError::IdentityKeyInvalid
            | McError::HeaderVersionUnsupported
            | McError::PublishKindInvalid
            | McError::ReceiveCapabilityInvalid(_)
            | McError::PublishesAndReceivesNothing
            | McError::ReconnectPublishSetMismatch => 1, // INVALID_REQUEST
            McError::MeetingCapacityExceeded(_)
            | McError::McCapacityExceeded(_)
            | McError::Draining
            | McError::Migrating { .. } => 7, // CAPACITY_EXCEEDED
        }
    }

    /// Returns the signaling error code as a u16 (for future metric label use).
    ///
    /// Reserved for a future global MC error counter; the consumer (`mc_errors_total`)
    /// was removed 2026-04-26 per ADR-0032 Step 3 follow-up. Cross-service
    /// error-metric strategy is open — see `docs/TODO.md §Observability Debt`.
    /// MC uses signaling codes (not HTTP status codes) since it communicates
    /// via WebTransport, not HTTP.
    #[allow(dead_code)] // Reserved; see doc-comment above.
    #[allow(clippy::cast_sign_loss)] // error_code() returns well-known positive values 2-7
    pub fn status_code(&self) -> u16 {
        self.error_code() as u16
    }

    /// Returns a bounded label string for the error variant (for metrics).
    ///
    /// Uses enum variant names, not error message content.
    /// Ensures label cardinality is bounded (ADR-0011).
    #[allow(dead_code)] // Used in Phase 6b+
    pub fn error_type_label(&self) -> &'static str {
        match self {
            McError::Redis(_) => "redis",
            McError::Grpc(_) => "grpc",
            McError::NotRegistered => "not_registered",
            McError::Config(_) => "config",
            McError::InvalidArgument(_) => "invalid_argument",
            McError::SessionBinding(_) => "session_binding",
            McError::MeetingNotFound(_) => "meeting_not_found",
            McError::ParticipantNotFound(_) => "participant_not_found",
            McError::MeetingCapacityExceeded(_) => "meeting_capacity_exceeded",
            McError::McCapacityExceeded(_) => "mc_capacity_exceeded",
            McError::Draining => "draining",
            McError::Migrating { .. } => "migrating",
            McError::FencedOut(_) => "fenced_out",
            McError::Conflict(_) => "conflict",
            McError::MeetingTeardownInProgress => "teardown_in_progress",
            McError::JwtValidation(_) => "jwt_validation",
            McError::PermissionDenied(_) => "permission_denied",
            McError::Internal(_) => "internal",
            McError::TokenAcquisition(_) => "token_acquisition",
            McError::TokenAcquisitionTimeout => "token_acquisition_timeout",
            McError::IdentityKeyInvalid => "identity_key_invalid",
            McError::HeaderVersionUnsupported => "header_version_unsupported",
            McError::PublishKindInvalid => "publish_kind_invalid",
            McError::ReceiveCapabilityInvalid(_) => "receive_capability_invalid",
            McError::PublishesAndReceivesNothing => "publishes_and_receives_nothing",
            McError::ReconnectPublishSetMismatch => "reconnect_publish_set_mismatch",
            McError::MediaPolicyDivergence { .. } => "media_policy_divergence",
            McError::HandlerReplaced => "handler_replaced",
        }
    }

    /// Returns a client-safe error message (no internal details).
    #[allow(dead_code)] // Used in Phase 6b+
    pub fn client_message(&self) -> String {
        match self {
            McError::Redis(_)
            | McError::Grpc(_)
            | McError::Config(_)
            | McError::InvalidArgument(_)
            | McError::Internal(_)
            | McError::NotRegistered
            | McError::TokenAcquisition(_)
            | McError::TokenAcquisitionTimeout
            | McError::MediaPolicyDivergence { .. }
            | McError::HandlerReplaced => "An internal error occurred".to_string(),
            McError::SessionBinding(e) => e.to_string(),
            McError::MeetingNotFound(_) => "Meeting not found".to_string(),
            McError::ParticipantNotFound(_) => "Participant not found".to_string(),
            McError::McCapacityExceeded(_) => "Server is at capacity, please try again".to_string(),
            McError::Draining => "Server is shutting down, please reconnect".to_string(),
            McError::Migrating { .. } => "Meeting is being migrated, please reconnect".to_string(),
            McError::FencedOut(_) => "An internal error occurred".to_string(),
            McError::JwtValidation(_) => "Invalid or expired token".to_string(),
            McError::Conflict(msg) | McError::PermissionDenied(msg) => msg.clone(),
            McError::MeetingTeardownInProgress => {
                "Meeting is restarting, please try again".to_string()
            }
            // Generic by construction: no length, no cause, nothing the caller
            // could use to probe which validation failed.
            // Generic by construction (story 3 R-2): one message for every
            // media-declaration refusal, naming no kind and no check.
            McError::IdentityKeyInvalid
            | McError::HeaderVersionUnsupported
            | McError::PublishKindInvalid
            | McError::ReceiveCapabilityInvalid(_)
            | McError::PublishesAndReceivesNothing
            | McError::ReconnectPublishSetMismatch => "Invalid join request".to_string(),
            McError::MeetingCapacityExceeded(_) => "Meeting is at capacity".to_string(),
        }
    }
}

impl From<SessionBindingError> for McError {
    fn from(err: SessionBindingError) -> Self {
        McError::SessionBinding(err)
    }
}

impl From<common::jwt::JwtError> for McError {
    fn from(err: common::jwt::JwtError) -> Self {
        match err {
            common::jwt::JwtError::ServiceUnavailable(_) => {
                McError::Internal("Authentication service unavailable".to_string())
            }
            _ => McError::JwtValidation("The access token is invalid or expired".to_string()),
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    fn test_refusal() -> CapacityRefusal {
        CapacityRefusal {
            limit: CapacityLimit::Meetings,
            live: 2,
            max: 2,
        }
    }

    #[test]
    fn capacity_limit_labels_are_bounded() {
        assert_eq!(CapacityLimit::Meetings.as_str(), "meetings");
        assert_eq!(CapacityLimit::Participants.as_str(), "participants");
    }
    use common::jwt::JwtError;

    #[test]
    fn test_error_code_mapping() {
        // Internal errors -> 6
        assert_eq!(McError::Redis("conn failed".to_string()).error_code(), 6);
        assert_eq!(
            McError::Grpc("connection refused".to_string()).error_code(),
            6
        );
        assert_eq!(McError::Config("bad config".to_string()).error_code(), 6);
        assert_eq!(
            McError::InvalidArgument("empty grpc_endpoint".to_string()).error_code(),
            6
        );
        assert_eq!(McError::Internal("test".to_string()).error_code(), 6);
        assert_eq!(McError::FencedOut("stale".to_string()).error_code(), 6);
        assert_eq!(McError::NotRegistered.error_code(), 6);

        // Token acquisition errors -> 6 (INTERNAL_ERROR)
        assert_eq!(
            McError::TokenAcquisition("failed".to_string()).error_code(),
            6
        );
        assert_eq!(McError::TokenAcquisitionTimeout.error_code(), 6);

        // Auth errors -> 2
        assert_eq!(
            McError::SessionBinding(SessionBindingError::TokenExpired).error_code(),
            2
        );
        assert_eq!(
            McError::JwtValidation("expired".to_string()).error_code(),
            2
        );

        // Forbidden -> 3
        assert_eq!(
            McError::PermissionDenied("not host".to_string()).error_code(),
            3
        );

        // Not found -> 4
        assert_eq!(
            McError::MeetingNotFound("meeting-123".to_string()).error_code(),
            4
        );
        assert_eq!(
            McError::ParticipantNotFound("participant-456".to_string()).error_code(),
            4
        );

        // Conflict -> 5
        assert_eq!(
            McError::Conflict("already exists".to_string()).error_code(),
            5
        );

        // Capacity exceeded -> 7
        assert_eq!(
            McError::MeetingCapacityExceeded("max 100".to_string()).error_code(),
            7
        );
        assert_eq!(McError::McCapacityExceeded(test_refusal()).error_code(), 7);
        assert_eq!(McError::Draining.error_code(), 7);
        assert_eq!(
            McError::Migrating {
                new_mc_endpoint: "mc2:4433".to_string()
            }
            .error_code(),
            7
        );
    }

    #[test]
    fn test_client_messages_hide_internal_details() {
        // Internal errors should not leak details
        let redis_err = McError::Redis("connection refused at 192.168.1.100:6379".to_string());
        assert!(!redis_err.client_message().contains("192.168"));
        assert_eq!(redis_err.client_message(), "An internal error occurred");

        let config_err = McError::Config("missing secret key".to_string());
        assert!(!config_err.client_message().contains("secret"));
        assert_eq!(config_err.client_message(), "An internal error occurred");

        // NotRegistered should also hide internal details
        let not_registered_err = McError::NotRegistered;
        assert_eq!(
            not_registered_err.client_message(),
            "An internal error occurred"
        );

        // Token errors should hide details
        let token_err =
            McError::TokenAcquisition("AC connection refused at 192.168.1.1".to_string());
        assert!(!token_err.client_message().contains("192.168"));
        assert_eq!(token_err.client_message(), "An internal error occurred");

        let timeout_err = McError::TokenAcquisitionTimeout;
        assert_eq!(timeout_err.client_message(), "An internal error occurred");
    }

    #[test]
    fn test_session_binding_error_conversion() {
        let binding_err = SessionBindingError::TokenExpired;
        let mc_err: McError = binding_err.into();

        assert!(matches!(mc_err, McError::SessionBinding(_)));
        assert_eq!(mc_err.error_code(), 2);
    }

    #[test]
    fn test_status_code_mapping() {
        // status_code() returns signaling error codes as u16 (not HTTP codes)
        // MC uses WebTransport, not HTTP (see status_code() doc comment)

        // Internal errors -> 6
        assert_eq!(McError::Redis("test".to_string()).status_code(), 6);
        assert_eq!(McError::Grpc("test".to_string()).status_code(), 6);
        assert_eq!(McError::Config("test".to_string()).status_code(), 6);
        assert_eq!(
            McError::InvalidArgument("test".to_string()).status_code(),
            6
        );
        assert_eq!(McError::Internal("test".to_string()).status_code(), 6);
        assert_eq!(McError::FencedOut("test".to_string()).status_code(), 6);
        assert_eq!(McError::NotRegistered.status_code(), 6);
        assert_eq!(
            McError::TokenAcquisition("test".to_string()).status_code(),
            6
        );
        assert_eq!(McError::TokenAcquisitionTimeout.status_code(), 6);

        // Auth errors -> 2
        assert_eq!(
            McError::SessionBinding(SessionBindingError::TokenExpired).status_code(),
            2
        );
        assert_eq!(McError::JwtValidation("test".to_string()).status_code(), 2);

        // Forbidden -> 3
        assert_eq!(
            McError::PermissionDenied("test".to_string()).status_code(),
            3
        );

        // Not found -> 4
        assert_eq!(
            McError::MeetingNotFound("test".to_string()).status_code(),
            4
        );
        assert_eq!(
            McError::ParticipantNotFound("test".to_string()).status_code(),
            4
        );

        // Conflict -> 5
        assert_eq!(McError::Conflict("test".to_string()).status_code(), 5);

        // Capacity exceeded -> 7
        assert_eq!(
            McError::MeetingCapacityExceeded("test".to_string()).status_code(),
            7
        );
        assert_eq!(McError::McCapacityExceeded(test_refusal()).status_code(), 7);
        assert_eq!(McError::Draining.status_code(), 7);
        assert_eq!(
            McError::Migrating {
                new_mc_endpoint: "mc2:4433".to_string()
            }
            .status_code(),
            7
        );
    }

    #[test]
    fn test_error_type_label_exhaustive() {
        // Verify all 20 McError variants map to bounded &'static str labels
        assert_eq!(
            McError::Redis("test".to_string()).error_type_label(),
            "redis"
        );
        assert_eq!(McError::Grpc("test".to_string()).error_type_label(), "grpc");
        assert_eq!(McError::NotRegistered.error_type_label(), "not_registered");
        assert_eq!(
            McError::Config("test".to_string()).error_type_label(),
            "config"
        );
        assert_eq!(
            McError::InvalidArgument("test".to_string()).error_type_label(),
            "invalid_argument"
        );
        assert_eq!(
            McError::SessionBinding(SessionBindingError::TokenExpired).error_type_label(),
            "session_binding"
        );
        assert_eq!(
            McError::MeetingNotFound("test".to_string()).error_type_label(),
            "meeting_not_found"
        );
        assert_eq!(
            McError::ParticipantNotFound("test".to_string()).error_type_label(),
            "participant_not_found"
        );
        assert_eq!(
            McError::MeetingCapacityExceeded("test".to_string()).error_type_label(),
            "meeting_capacity_exceeded"
        );
        assert_eq!(
            McError::McCapacityExceeded(test_refusal()).error_type_label(),
            "mc_capacity_exceeded"
        );
        assert_eq!(McError::Draining.error_type_label(), "draining");
        assert_eq!(
            McError::Migrating {
                new_mc_endpoint: "mc2:4433".to_string()
            }
            .error_type_label(),
            "migrating"
        );
        assert_eq!(
            McError::FencedOut("test".to_string()).error_type_label(),
            "fenced_out"
        );
        assert_eq!(
            McError::Conflict("test".to_string()).error_type_label(),
            "conflict"
        );
        assert_eq!(
            McError::JwtValidation("test".to_string()).error_type_label(),
            "jwt_validation"
        );
        assert_eq!(
            McError::PermissionDenied("test".to_string()).error_type_label(),
            "permission_denied"
        );
        assert_eq!(
            McError::Internal("test".to_string()).error_type_label(),
            "internal"
        );
        assert_eq!(
            McError::TokenAcquisition("test".to_string()).error_type_label(),
            "token_acquisition"
        );
        assert_eq!(
            McError::TokenAcquisitionTimeout.error_type_label(),
            "token_acquisition_timeout"
        );
    }

    #[test]
    fn test_display_formatting() {
        assert_eq!(
            format!("{}", McError::Redis("timeout".to_string())),
            "Redis error: timeout"
        );

        assert_eq!(
            format!(
                "{}",
                McError::SessionBinding(SessionBindingError::NonceReused)
            ),
            "Session binding error: Nonce already used"
        );

        assert_eq!(
            format!(
                "{}",
                McError::Migrating {
                    new_mc_endpoint: "mc2.example.com:4433".to_string()
                }
            ),
            "Meeting is migrating: mc2.example.com:4433"
        );

        // Token error display formatting
        assert_eq!(
            format!(
                "{}",
                McError::TokenAcquisition("AC unreachable".to_string())
            ),
            "Token acquisition failed: AC unreachable"
        );
        assert_eq!(
            format!("{}", McError::TokenAcquisitionTimeout),
            "Token acquisition timed out"
        );
    }

    #[test]
    fn test_jwt_error_to_mc_error_token_too_large() {
        let mc_err: McError = JwtError::TokenTooLarge.into();
        assert!(
            matches!(&mc_err, McError::JwtValidation(msg) if msg.contains("invalid or expired"))
        );
    }

    #[test]
    fn test_jwt_error_to_mc_error_malformed_token() {
        let mc_err: McError = JwtError::MalformedToken.into();
        assert!(
            matches!(&mc_err, McError::JwtValidation(msg) if msg.contains("invalid or expired"))
        );
    }

    #[test]
    fn test_jwt_error_to_mc_error_missing_kid() {
        let mc_err: McError = JwtError::MissingKid.into();
        assert!(
            matches!(&mc_err, McError::JwtValidation(msg) if msg.contains("invalid or expired"))
        );
    }

    #[test]
    fn test_jwt_error_to_mc_error_iat_too_far_in_future() {
        let mc_err: McError = JwtError::IatTooFarInFuture.into();
        assert!(
            matches!(&mc_err, McError::JwtValidation(msg) if msg.contains("invalid or expired"))
        );
    }

    #[test]
    fn test_jwt_error_to_mc_error_invalid_signature() {
        let mc_err: McError = JwtError::InvalidSignature.into();
        assert!(
            matches!(&mc_err, McError::JwtValidation(msg) if msg.contains("invalid or expired"))
        );
    }

    #[test]
    fn test_jwt_error_to_mc_error_key_not_found() {
        let mc_err: McError = JwtError::KeyNotFound.into();
        assert!(
            matches!(&mc_err, McError::JwtValidation(msg) if msg.contains("invalid or expired"))
        );
    }

    #[test]
    fn test_jwt_error_to_mc_error_service_unavailable() {
        let mc_err: McError = JwtError::ServiceUnavailable("auth down".to_string()).into();
        assert!(
            matches!(&mc_err, McError::Internal(msg) if msg.contains("Authentication service unavailable")),
            "Expected Internal, got {:?}",
            mc_err
        );
    }
}
