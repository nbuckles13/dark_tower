//! Meeting handlers for Global Controller.
//!
//! Implements meeting endpoints:
//!
//! - `POST /api/v1/meetings` - Create meeting (user authenticated)
//! - `GET /api/v1/meetings/{code}` - Join meeting (user authenticated)
//! - `POST /api/v1/meetings/{code}/guest-token` - Get guest token (public)
//! - `PATCH /api/v1/meetings/{id}/settings` - Update meeting settings (user authenticated)
//!
//! # Security
//!
//! - User-authenticated endpoints validate JWT with UserClaims (org_id, roles)
//! - Guest endpoint is public. Rate limiting and captcha validation are NOT
//!   IMPLEMENTED (no limiter layer; captcha is only checked non-empty) — see
//!   docs/TODO.md §Rate Limiting
//! - Meeting codes and secrets generated using CSPRNG
//! - Error messages are generic to prevent information leakage

use crate::errors::{GcError, LOCK_CONTENTION_LABEL};
use crate::models::{
    validate_scheduled_start_time, CreateMeetingRequest, CreateMeetingResponse, GuestJoinRequest,
    JoinMeetingResponse, McAssignmentInfo, MeetingResponse, MeetingRow,
    UpdateMeetingSettingsRequest, DEFAULT_MAX_PARTICIPANTS, MIN_PARTICIPANTS,
};
use crate::observability::metrics;
use crate::repositories::{
    map_row_to_meeting, CreateMeetingOutcome, McAssignment, MeetingRefusal, MeetingsRepository,
};
use crate::routes::AppState;
use crate::services::ac_client::{
    AcClient, GuestTokenRequest, MeetingRole, MeetingTokenRequest, ParticipantType, TokenResponse,
};
use crate::services::mc_assignment::AssignmentWithMh;
use crate::services::meeting_lifecycle::{
    join_failure_label, JoinContext, MeetingLifecycleService,
};
use axum::{
    extract::{Path, State},
    http::StatusCode,
    Extension, Json,
};
use common::jwt::UserClaims;
// GC requests AC's cap on every meeting/guest token, by construction. MC's
// default join window is derived from the same constant (ADR-0010 §3).
use common::meeting_token::MEETING_TOKEN_MAX_TTL_SECONDS;
use ring::rand::{SecureRandom, SystemRandom};
use sqlx::PgPool;
use std::sync::Arc;
use std::time::Instant;
use tracing::{info, instrument, warn};
use uuid::Uuid;

/// Default capabilities for meeting participants.
const DEFAULT_PARTICIPANT_CAPABILITIES: &[&str] = &["audio", "video", "screen_share", "chat"];

/// Roles allowed to create meetings (R-3).
const MEETING_CREATE_ROLES: &[&str] = &["user", "admin", "org_admin"];

/// Base62 alphabet for meeting code generation.
const BASE62_CHARS: &[u8] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";

/// Length of generated meeting codes.
const MEETING_CODE_LENGTH: usize = 12;

/// Number of random bytes for meeting code generation (72 bits entropy).
const MEETING_CODE_RANDOM_BYTES: usize = 9;

/// Maximum collision retries for meeting code generation.
const MAX_CODE_COLLISION_RETRIES: usize = 3;

/// Length of join token secret in bytes (256 bits).
const JOIN_TOKEN_SECRET_BYTES: usize = 32;

impl From<McAssignment> for McAssignmentInfo {
    fn from(mc: McAssignment) -> Self {
        Self {
            mc_id: mc.mc_id,
            webtransport_endpoint: mc.webtransport_endpoint,
            grpc_endpoint: mc.grpc_endpoint,
        }
    }
}

impl JoinMeetingResponse {
    /// Construct a join response from a token, meeting, and MC assignment.
    pub fn new(
        token_response: TokenResponse,
        meeting: MeetingRow,
        assignment_with_mh: AssignmentWithMh,
    ) -> Self {
        Self {
            token: token_response.token,
            expires_in: token_response.expires_in,
            meeting_id: meeting.meeting_id,
            meeting_name: meeting.display_name,
            mc_assignment: assignment_with_mh.mc_assignment.into(),
        }
    }
}

// ============================================================================
// Handler: POST /api/v1/meetings
// ============================================================================

/// Handler for POST /api/v1/meetings
///
/// Create a new meeting in the authenticated user's organization.
///
/// # Authorization
///
/// - Requires valid user JWT (via `require_user_auth` middleware)
/// - User must have at least one of: user, admin, org_admin roles
///
/// # Response
///
/// - 201 Created: Meeting created successfully
/// - 400 Bad Request: Invalid request body
/// - 401 Unauthorized: Invalid or missing user token
/// - 403 Forbidden: Insufficient role or org meeting limit exceeded
/// - 500 Internal Server Error: Meeting code collision or database error
#[instrument(
    skip_all,
    name = "gc.meeting.create",
    fields(
        method = "POST",
        endpoint = "/api/v1/meetings",
        status = tracing::field::Empty,
    )
)]
pub async fn create_meeting(
    State(state): State<Arc<AppState>>,
    Extension(user_claims): Extension<UserClaims>,
    body: axum::body::Bytes,
) -> Result<(StatusCode, Json<CreateMeetingResponse>), GcError> {
    let start = Instant::now();

    // Deserialize request body manually to return 400 (not Axum's default 422)
    let request: CreateMeetingRequest = serde_json::from_slice(&body).map_err(|e| {
        tracing::debug!(target: "gc.handlers.meetings", error = %e, "Invalid request body");
        let duration = start.elapsed();
        metrics::record_meeting_creation("error", Some("bad_request"), duration);
        GcError::BadRequest("Invalid request body".to_string())
    })?;

    // 1. Validate role (R-3)
    let has_required_role = user_claims
        .roles
        .iter()
        .any(|r| MEETING_CREATE_ROLES.contains(&r.as_str()));

    if !has_required_role {
        let duration = start.elapsed();
        metrics::record_meeting_creation("error", Some("forbidden"), duration);
        warn!(
            target: "gc.handlers.meetings",
            user_id = %user_claims.sub,
            roles = ?user_claims.roles,
            "User lacks required role for meeting creation"
        );
        return Err(GcError::Forbidden(
            "Insufficient permissions to create meetings".to_string(),
        ));
    }

    // 2. Validate request (R-7)
    request.validate().map_err(|e| {
        let duration = start.elapsed();
        metrics::record_meeting_creation("error", Some("bad_request"), duration);
        GcError::BadRequest(e.to_string())
    })?;

    // 3. Parse user ID and org ID from claims
    let user_id = parse_user_id(&user_claims.sub).inspect_err(|_| {
        let duration = start.elapsed();
        metrics::record_meeting_creation("error", Some("unauthorized"), duration);
    })?;

    let org_id = Uuid::parse_str(&user_claims.org_id).map_err(|e| {
        tracing::debug!(target: "gc.handlers.meetings", error = %e, "Failed to parse org_id claim");
        let duration = start.elapsed();
        metrics::record_meeting_creation("error", Some("unauthorized"), duration);
        GcError::InvalidToken("Invalid organization identifier in token".to_string())
    })?;

    // 4. Apply secure defaults (R-7)
    let display_name = request.display_name.trim().to_string();
    let max_participants = request.max_participants.unwrap_or(DEFAULT_MAX_PARTICIPANTS);
    let enable_e2e_encryption = request.enable_e2e_encryption.unwrap_or(true);
    let require_auth = request.require_auth.unwrap_or(true);
    let recording_enabled = request.recording_enabled.unwrap_or(false);
    let allow_guests = request.allow_guests.unwrap_or(false);
    let allow_external_participants = request.allow_external_participants.unwrap_or(false);
    let waiting_room_enabled = request.waiting_room_enabled.unwrap_or(true);

    // 4b. Bound scheduled_start_time to [now - expiry, now + horizon]
    //     (security S1): an unbounded value would let a member hold the org's
    //     cap until that time. Generic 400; the value is never echoed.
    if let Err(msg) = validate_scheduled_start_time(
        request.scheduled_start_time,
        chrono::Utc::now(),
        state.config.meeting_release.unstarted_expiry,
        state.config.meeting_release.max_schedule_ahead,
    ) {
        let duration = start.elapsed();
        metrics::record_meeting_creation("error", Some("bad_request"), duration);
        return Err(GcError::BadRequest(msg.to_string()));
    }

    // 5. Validate max_participants lower bound
    if max_participants < MIN_PARTICIPANTS {
        let duration = start.elapsed();
        metrics::record_meeting_creation("error", Some("bad_request"), duration);
        return Err(GcError::BadRequest(
            "Maximum participants must be at least 2".to_string(),
        ));
    }

    // 6. Generate join_token_secret (R-5: 256 bits CSPRNG, hex-encoded)
    let join_token_secret = generate_join_token_secret().inspect_err(|_| {
        let duration = start.elapsed();
        metrics::record_meeting_creation("error", Some("internal"), duration);
    })?;

    // 7. Generate meeting code and create meeting with collision retry (R-4, R-6)
    let mut meeting_row = None;
    for attempt in 0..MAX_CODE_COLLISION_RETRIES {
        let meeting_code = generate_meeting_code().inspect_err(|_| {
            let duration = start.elapsed();
            metrics::record_meeting_creation("error", Some("internal"), duration);
        })?;

        match MeetingsRepository::create_meeting_with_limit_check(
            &state.pool,
            org_id,
            user_id,
            &display_name,
            &meeting_code,
            &join_token_secret,
            max_participants,
            enable_e2e_encryption,
            require_auth,
            recording_enabled,
            allow_guests,
            allow_external_participants,
            waiting_room_enabled,
            request.scheduled_start_time,
            state.config.meeting_release.lock_timeout,
        )
        .await
        {
            Ok(CreateMeetingOutcome::Created(row)) => {
                meeting_row = Some(*row);
                break;
            }
            Ok(CreateMeetingOutcome::Refused(refusal)) => {
                // The organization refused the insert. The three causes are
                // unrelated and must stay distinguishable on the wire (R-6):
                // a full cap is routine, the other two mean the organization
                // row is in a state no application flow produces.
                //
                // SAFETY (multi-tenancy): `org_id` below is derived solely from
                // the caller's own validated token — `CreateMeetingRequest` has
                // no organization field and rejects unknown fields. Reporting
                // the distinct causes therefore discloses only the caller's own
                // organization state, to a principal already holding a
                // membership token for it. Adding any client-supplied org
                // selector would turn these three outcomes into a cross-tenant
                // enumeration oracle.
                match refusal {
                    MeetingRefusal::CapacityExhausted => warn!(
                        target: "gc.handlers.meetings",
                        org_id = %org_id,
                        user_id = %user_id,
                        "Meeting creation refused: organization concurrent-meeting limit reached"
                    ),
                    MeetingRefusal::OrganizationInactive => warn!(
                        target: "gc.handlers.meetings",
                        org_id = %org_id,
                        user_id = %user_id,
                        "Meeting creation refused: organization is not active"
                    ),
                    MeetingRefusal::OrganizationNotProvisioned => tracing::error!(
                        target: "gc.handlers.meetings",
                        org_id = %org_id,
                        user_id = %user_id,
                        "Meeting creation refused: organization referenced by a valid token does not exist"
                    ),
                }

                let duration = start.elapsed();
                metrics::record_meeting_creation("error", Some(refusal.metric_label()), duration);
                return Err(refusal.into());
            }
            Ok(CreateMeetingOutcome::MeetingCodeTaken) => {
                // Meeting code collision — retry with new code
                tracing::debug!(
                    target: "gc.handlers.meetings",
                    attempt = attempt + 1,
                    "Meeting code collision, retrying"
                );
                if attempt == MAX_CODE_COLLISION_RETRIES - 1 {
                    let duration = start.elapsed();
                    metrics::record_meeting_creation("error", Some("code_collision"), duration);
                    return Err(GcError::Internal(
                        "Failed to generate unique meeting code".to_string(),
                    ));
                }
            }
            Err(e) => {
                let duration = start.elapsed();
                let label = if matches!(e, GcError::LockContention) {
                    LOCK_CONTENTION_LABEL
                } else {
                    "db_error"
                };
                metrics::record_meeting_creation("error", Some(label), duration);
                return Err(e);
            }
        }
    }

    let row = meeting_row.ok_or_else(|| {
        let duration = start.elapsed();
        metrics::record_meeting_creation("error", Some("code_collision"), duration);
        GcError::Internal("Failed to generate unique meeting code".to_string())
    })?;

    // 8. Fire-and-forget audit log (R-9)
    if let Err(e) = MeetingsRepository::log_audit_event(
        &state.pool,
        org_id,
        Some(user_id),
        row.meeting_id,
        "meeting_created",
    )
    .await
    {
        warn!(
            target: "gc.handlers.meetings",
            meeting_id = %row.meeting_id,
            error = %e,
            "Failed to log audit event for meeting creation"
        );
    }

    // 9. Record success metrics (R-10)
    let duration = start.elapsed();
    metrics::record_meeting_creation("success", None, duration);

    info!(
        target: "gc.handlers.meetings",
        meeting_id = %row.meeting_id,
        meeting_code = %row.meeting_code,
        user_id = %user_id,
        org_id = %org_id,
        "Meeting created successfully"
    );

    // 10. Return 201 Created (R-1, R-8)
    Ok((StatusCode::CREATED, Json(CreateMeetingResponse::from(row))))
}

/// The admission + assignment inputs a join takes from the app state.
fn join_context(state: &AppState) -> JoinContext<'_> {
    JoinContext {
        pool: &state.pool,
        mc_client: state.mc_client.clone(),
        region: &state.config.region,
        gc_id: &state.config.gc_id,
        mh_registry: &state.config.mh_registry,
        mc_assignment: &state.config.mc_assignment,
        meeting_release: &state.config.meeting_release,
    }
}

// ============================================================================
// Handler: GET /v1/meetings/{code}
// ============================================================================

/// Handler for GET /v1/meetings/{code}
///
/// Join a meeting as an authenticated user. Validates the user's token,
/// checks meeting permissions, and returns a meeting token from AC.
///
/// # Authorization
///
/// - Same organization: Always allowed
/// - Different organization: Only if `allow_external_participants` is true
///
/// # Response
///
/// - 200 OK: Meeting token returned
/// - 401 Unauthorized: Invalid or missing token
/// - 403 Forbidden: User not allowed to join
/// - 404 Not Found: Meeting not found
/// - 503 Service Unavailable: AC unreachable
#[instrument(
    skip_all,
    name = "gc.meeting.join",
    fields(
        method = "GET",
        endpoint = "/api/v1/meetings/{code}",
        status = tracing::field::Empty,
    )
)]
pub async fn join_meeting(
    State(state): State<Arc<AppState>>,
    Extension(user_claims): Extension<UserClaims>,
    Path(code): Path<String>,
) -> Result<Json<JoinMeetingResponse>, GcError> {
    let start = Instant::now();

    // Look up meeting by code
    let meeting = find_meeting_by_code(&state.pool, &code)
        .await
        .inspect_err(|_| {
            let duration = start.elapsed();
            metrics::record_meeting_join("user", "error", Some("not_found"), duration);
        })?;

    // Meeting status is decided by the lifecycle service at admission
    // (`MeetingStatus::admission`, the one decision table): `cancelled`, and
    // `ended` for a non-member, get the generic 404 (`bad_status`).

    // Parse user ID and org ID from user claims
    let user_id = parse_user_id(&user_claims.sub).inspect_err(|_| {
        let duration = start.elapsed();
        metrics::record_meeting_join("user", "error", Some("unauthorized"), duration);
    })?;
    let user_org_id = Uuid::parse_str(&user_claims.org_id).map_err(|e| {
        tracing::debug!(target: "gc.handlers.meetings", error = %e, "Failed to parse user org_id claim");
        let duration = start.elapsed();
        metrics::record_meeting_join("user", "error", Some("unauthorized"), duration);
        GcError::InvalidToken("Invalid organization identifier in token".to_string())
    })?;

    // Check if user is allowed to join
    let is_same_org = user_org_id == meeting.org_id;
    let is_host = meeting.created_by_user_id == user_id;

    if !is_same_org && !meeting.allow_external_participants {
        let duration = start.elapsed();
        metrics::record_meeting_join("user", "error", Some("forbidden"), duration);
        warn!(
            target: "gc.handlers.meetings",
            user_id = %user_id,
            meeting_id = %meeting.meeting_id,
            "External user denied access to meeting"
        );
        return Err(GcError::Forbidden(
            "External participants are not allowed in this meeting".to_string(),
        ));
    }

    // Determine participant type (home_org_id is always sent — AC requires it)
    let participant_type = if is_same_org {
        ParticipantType::Member
    } else {
        ParticipantType::External
    };

    let role = if is_host {
        MeetingRole::Host
    } else {
        MeetingRole::Participant
    };

    // Admit (status lifecycle; a same-org member may re-admit an ended
    // meeting, cap-gated) and assign to MC with MH selection (ADR-0010 §4a).
    let assignment_with_mh =
        MeetingLifecycleService::admit_and_assign(&join_context(&state), &meeting, is_same_org)
            .await
            .inspect_err(|e| {
                let duration = start.elapsed();
                metrics::record_meeting_join(
                    "user",
                    "error",
                    Some(join_failure_label(e)),
                    duration,
                );
            })?;

    // Create AC client and request meeting token
    let ac_client = create_ac_client(&state).inspect_err(|_| {
        let duration = start.elapsed();
        metrics::record_meeting_join("user", "error", Some("internal"), duration);
    })?;
    let token_request = MeetingTokenRequest {
        subject_user_id: user_id,
        meeting_id: meeting.meeting_id,
        meeting_org_id: meeting.org_id,
        home_org_id: user_org_id,
        participant_type,
        role,
        capabilities: DEFAULT_PARTICIPANT_CAPABILITIES
            .iter()
            .map(|s| (*s).to_string())
            .collect(),
        ttl_seconds: MEETING_TOKEN_MAX_TTL_SECONDS,
    };

    let token_response = ac_client
        .request_meeting_token(&token_request)
        .await
        .inspect_err(|_| {
            let duration = start.elapsed();
            metrics::record_meeting_join("user", "error", Some("ac_request"), duration);
        })?;

    // Record success metrics
    let duration = start.elapsed();
    metrics::record_meeting_join("user", "success", None, duration);

    // Per-join record: fires on EVERY join (new assignment and reuse alike).
    // Handler ids are logged by the service on the new-assignment branch only
    // ("Meeting assigned to MC with MH"); on reuse the handler set is owned by MC.
    info!(
        target: "gc.handlers.meetings",
        meeting_id = %meeting.meeting_id,
        user_id = %user_id,
        mc_id = %assignment_with_mh.mc_assignment.mc_id,
        participant_type = ?participant_type,
        "User joined meeting"
    );

    Ok(Json(JoinMeetingResponse::new(
        token_response,
        meeting,
        assignment_with_mh,
    )))
}

// ============================================================================
// Handler: POST /v1/meetings/{code}/guest-token
// ============================================================================

/// Handler for POST /v1/meetings/{code}/guest-token
///
/// Get a guest token to join a meeting as an anonymous user.
/// This is a PUBLIC endpoint (no authentication required).
///
/// # Rate Limiting
///
/// NOT IMPLEMENTED: no rate limiter is applied to this route, and the captcha
/// token is only checked for non-emptiness. See docs/TODO.md §Rate Limiting.
///
/// # Request Body
///
/// ```json
/// {
///   "display_name": "Guest Name",
///   "captcha_token": "recaptcha-token"
/// }
/// ```
///
/// # Response
///
/// - 200 OK: Guest token returned
/// - 400 Bad Request: Invalid request body
/// - 403 Forbidden: Guests not allowed
/// - 404 Not Found: Meeting not found
/// - 429 Too Many Requests: NOT currently returned (rate limiting not implemented;
///   see docs/TODO.md §Rate Limiting)
/// - 503 Service Unavailable: AC unreachable
#[instrument(
    skip_all,
    name = "gc.meeting.guest_token",
    fields(
        method = "POST",
        endpoint = "/api/v1/meetings/{code}/guest-token",
        status = tracing::field::Empty,
    )
)]
// `get_guest_token` parity with `join_meeting` (per @observability + @code-reviewer
// Step 5 review). Both handlers emit `gc_meeting_join_*` discriminated by
// `participant=user|guest`. Branch parity:
//   - Shared error_types (same source operation, both paths): not_found,
//     bad_status, mc_assignment, internal, ac_request.
//   - `forbidden`: user-only at source. user emits on cross-org denial
//     (`!is_same_org && !allow_external_participants`). The guest-path
//     analogous gate (`!meeting.allow_guests`) routes to `guests_disabled`,
//     a distinct label value — not to `forbidden`. A `forbidden` spike on
//     the dashboard is therefore user-only by construction.
//   - Guest-only error_types: bad_request (body validation; user has no body),
//     guests_disabled (`!meeting.allow_guests`).
//   - User-only error_type: unauthorized (sub/org_id parse from JWT; guest
//     path is public).
// `internal` on guest path covers TWO sources: `generate_guest_id` RNG failure
// and `create_ac_client` construction failure. Both are genuinely operational
// `internal` per @observability, so the label name does not subdivide.
pub async fn get_guest_token(
    State(state): State<Arc<AppState>>,
    Path(code): Path<String>,
    Json(request): Json<GuestJoinRequest>,
) -> Result<Json<JoinMeetingResponse>, GcError> {
    let start = Instant::now();

    // Validate request
    request.validate().map_err(|e| {
        let duration = start.elapsed();
        metrics::record_meeting_join("guest", "error", Some("bad_request"), duration);
        GcError::BadRequest(e.to_string())
    })?;

    // NOT IMPLEMENTED: captcha token validation (tracked in docs/TODO.md §Rate Limiting;
    // ADR-0020 states it is required).
    // For now, we just check that it's not empty (validation handles this)

    // Look up meeting by code
    let meeting = find_meeting_by_code(&state.pool, &code)
        .await
        .inspect_err(|_| {
            let duration = start.elapsed();
            metrics::record_meeting_join("guest", "error", Some("not_found"), duration);
        })?;

    // Meeting status is decided by the lifecycle service at admission: a
    // guest is never a same-org member, so `ended` and `cancelled` get the
    // generic 404 (`bad_status`) and a guest can never re-admit an ended
    // meeting against the org's cap (security CHANGE 1).

    // Check if guests are allowed
    if !meeting.allow_guests {
        let duration = start.elapsed();
        metrics::record_meeting_join("guest", "error", Some("guests_disabled"), duration);
        warn!(
            target: "gc.handlers.meetings",
            meeting_id = %meeting.meeting_id,
            "Guest denied access - guests not allowed"
        );
        return Err(GcError::Forbidden(
            "Guest access is not allowed in this meeting".to_string(),
        ));
    }

    // Generate guest ID using CSPRNG.
    //
    // COVERAGE GAP: generate_guest_id() is wired through inspect_err to emit
    // `internal`, but `getrandom` returns EAGAIN only at pre-init boot
    // conditions (entropy pool not yet seeded), which is outside application
    // control and not reachable in test. The wrapper test in
    // `tests/meeting_join_metrics_integration.rs` proves label wiring only;
    // the production emission path is not exercised. See docs/TODO.md
    // §Observability Debt for fault-injection harness disposition.
    let guest_id = generate_guest_id().inspect_err(|_| {
        let duration = start.elapsed();
        metrics::record_meeting_join("guest", "error", Some("internal"), duration);
    })?;

    // Admit (a guest is never a same-org member) and assign to MC with MH
    // selection (ADR-0010 Section 4a).
    let assignment_with_mh =
        MeetingLifecycleService::admit_and_assign(&join_context(&state), &meeting, false)
            .await
            .inspect_err(|e| {
                let duration = start.elapsed();
                metrics::record_meeting_join(
                    "guest",
                    "error",
                    Some(join_failure_label(e)),
                    duration,
                );
            })?;

    // Create AC client and request guest token.
    //
    // COVERAGE GAP: create_ac_client() is wired through inspect_err to emit
    // `internal`, but AcClient construction is a synchronous URL parse with
    // no failure modes reachable in test (the URL is validated at config
    // load). The wrapper test in `tests/meeting_join_metrics_integration.rs`
    // proves label wiring only; the production emission path is not
    // exercised. See docs/TODO.md §Observability Debt for fault-injection
    // harness disposition.
    let ac_client = create_ac_client(&state).inspect_err(|_| {
        let duration = start.elapsed();
        metrics::record_meeting_join("guest", "error", Some("internal"), duration);
    })?;
    let token_request = GuestTokenRequest {
        guest_id,
        display_name: request.display_name.trim().to_string(),
        meeting_id: meeting.meeting_id,
        meeting_org_id: meeting.org_id,
        waiting_room: meeting.waiting_room_enabled,
        ttl_seconds: MEETING_TOKEN_MAX_TTL_SECONDS,
    };

    let token_response = ac_client
        .request_guest_token(&token_request)
        .await
        .inspect_err(|_| {
            let duration = start.elapsed();
            metrics::record_meeting_join("guest", "error", Some("ac_request"), duration);
        })?;

    // Record success metrics
    let duration = start.elapsed();
    metrics::record_meeting_join("guest", "success", None, duration);

    // Per-join record: fires on EVERY join (new assignment and reuse alike).
    // Handler ids are logged by the service on the new-assignment branch only
    // ("Meeting assigned to MC with MH"); on reuse the handler set is owned by MC.
    info!(
        target: "gc.handlers.meetings",
        meeting_id = %meeting.meeting_id,
        guest_id = %guest_id,
        mc_id = %assignment_with_mh.mc_assignment.mc_id,
        waiting_room = meeting.waiting_room_enabled,
        "Guest joined meeting"
    );

    Ok(Json(JoinMeetingResponse::new(
        token_response,
        meeting,
        assignment_with_mh,
    )))
}

// ============================================================================
// Handler: PATCH /v1/meetings/{id}/settings
// ============================================================================

/// Handler for PATCH /v1/meetings/{id}/settings
///
/// Update meeting settings. Only the meeting host can update settings.
///
/// # Request Body
///
/// ```json
/// {
///   "allow_guests": true,
///   "allow_external_participants": false,
///   "waiting_room_enabled": true
/// }
/// ```
///
/// All fields are optional - only provided fields will be updated.
///
/// # Response
///
/// - 200 OK: Updated meeting returned
/// - 400 Bad Request: Invalid request body
/// - 401 Unauthorized: Invalid or missing token
/// - 403 Forbidden: User is not the host
/// - 404 Not Found: Meeting not found
#[instrument(
    skip_all,
    name = "gc.meeting.update_settings",
    fields(
        method = "PATCH",
        endpoint = "/api/v1/meetings/{id}/settings",
        status = tracing::field::Empty,
    )
)]
pub async fn update_meeting_settings(
    State(state): State<Arc<AppState>>,
    Extension(user_claims): Extension<UserClaims>,
    Path(meeting_id): Path<Uuid>,
    Json(request): Json<UpdateMeetingSettingsRequest>,
) -> Result<Json<MeetingResponse>, GcError> {
    // Check if request has any changes
    if !request.has_changes() {
        return Err(GcError::BadRequest("No changes provided".to_string()));
    }

    // Look up meeting by ID
    let meeting = find_meeting_by_id(&state.pool, meeting_id).await?;

    // Parse user ID and verify host status
    let user_id = parse_user_id(&user_claims.sub)?;

    if meeting.created_by_user_id != user_id {
        warn!(
            target: "gc.handlers.meetings",
            meeting_id = %meeting_id,
            user_id = %user_id,
            host_id = %meeting.created_by_user_id,
            "Non-host user attempted to update meeting settings"
        );
        return Err(GcError::Forbidden(
            "Only the meeting host can update settings".to_string(),
        ));
    }

    // Update meeting settings
    let updated_meeting = update_meeting_settings_in_db(&state.pool, meeting_id, &request).await?;

    info!(
        target: "gc.handlers.meetings",
        meeting_id = %meeting_id,
        user_id = %user_id,
        "Meeting settings updated"
    );

    Ok(Json(MeetingResponse::from(updated_meeting)))
}

// ============================================================================
// Database Helpers
// ============================================================================

/// SQL query for selecting all meeting fields.
//
// A macro, not a const: `concat!` only accepts literal tokens, and sqlx 0.9's
// `query()` takes `SqlSafeStr` (a `&'static str`), so a const joined with
// `format!` no longer compiles. `concat!` keeps every query fully static.
macro_rules! meeting_select_query {
    () => {
        r#"
    SELECT
        meeting_id,
        org_id,
        created_by_user_id,
        display_name,
        meeting_code,
        join_token_secret,
        max_participants,
        enable_e2e_encryption,
        require_auth,
        recording_enabled,
        meeting_controller_id,
        meeting_controller_region,
        status,
        scheduled_start_time,
        actual_start_time,
        actual_end_time,
        created_at,
        updated_at,
        allow_guests,
        allow_external_participants,
        waiting_room_enabled
    FROM meetings
"#
    };
}

/// Find a meeting by its code.
async fn find_meeting_by_code(pool: &PgPool, code: &str) -> Result<MeetingRow, GcError> {
    let row = sqlx::query(concat!(meeting_select_query!(), " WHERE meeting_code = $1"))
        .bind(code)
        .fetch_optional(pool)
        .await?
        .ok_or_else(|| GcError::NotFound("Meeting not found".to_string()))?;

    map_row_to_meeting(row)
}

/// Find a meeting by its ID.
async fn find_meeting_by_id(pool: &PgPool, meeting_id: Uuid) -> Result<MeetingRow, GcError> {
    let row = sqlx::query(concat!(meeting_select_query!(), " WHERE meeting_id = $1"))
        .bind(meeting_id)
        .fetch_optional(pool)
        .await?
        .ok_or_else(|| GcError::NotFound("Meeting not found".to_string()))?;

    map_row_to_meeting(row)
}

/// Update meeting settings in the database.
async fn update_meeting_settings_in_db(
    pool: &PgPool,
    meeting_id: Uuid,
    request: &UpdateMeetingSettingsRequest,
) -> Result<MeetingRow, GcError> {
    let row = sqlx::query(
        r#"
        UPDATE meetings
        SET
            allow_guests = COALESCE($2, allow_guests),
            allow_external_participants = COALESCE($3, allow_external_participants),
            waiting_room_enabled = COALESCE($4, waiting_room_enabled),
            updated_at = NOW()
        WHERE meeting_id = $1
        RETURNING
            meeting_id,
            org_id,
            created_by_user_id,
            display_name,
            meeting_code,
            join_token_secret,
            max_participants,
            enable_e2e_encryption,
            require_auth,
            recording_enabled,
            meeting_controller_id,
            meeting_controller_region,
            status,
            scheduled_start_time,
            actual_start_time,
            actual_end_time,
            created_at,
            updated_at,
            allow_guests,
            allow_external_participants,
            waiting_room_enabled
        "#,
    )
    .bind(meeting_id)
    .bind(request.allow_guests)
    .bind(request.allow_external_participants)
    .bind(request.waiting_room_enabled)
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| GcError::NotFound("Meeting not found".to_string()))?;

    map_row_to_meeting(row)
}

// ============================================================================
// Utility Helpers
// ============================================================================

/// Parse user ID from JWT subject.
///
/// Supports both plain UUID and "user:{uuid}" formats.
fn parse_user_id(sub: &str) -> Result<Uuid, GcError> {
    let uuid_str = sub.strip_prefix("user:").unwrap_or(sub);
    Uuid::parse_str(uuid_str).map_err(|e| {
        tracing::debug!(target: "gc.handlers.meetings", error = %e, "Failed to parse user ID claim");
        GcError::InvalidToken("Invalid user identifier in token".to_string())
    })
}

/// Generate a cryptographically secure guest ID.
fn generate_guest_id() -> Result<Uuid, GcError> {
    let rng = SystemRandom::new();
    let mut bytes = [0u8; 16];

    rng.fill(&mut bytes).map_err(|e| {
        tracing::error!(target: "gc.handlers.meetings", error = %e, "Failed to generate random bytes");
        GcError::Internal(format!("RNG failure: {}", e))
    })?;

    // Set UUID version 4 and variant bits
    bytes[6] = (bytes[6] & 0x0f) | 0x40; // Version 4
    bytes[8] = (bytes[8] & 0x3f) | 0x80; // Variant 1

    Ok(Uuid::from_bytes(bytes))
}

/// Create AC client with configuration from state.
fn create_ac_client(state: &AppState) -> Result<AcClient, GcError> {
    AcClient::new(
        state.config.ac_internal_url.clone(),
        state.token_receiver.clone(),
        state.ac_http.clone(),
    )
}

/// Generate a cryptographically secure meeting code.
///
/// Produces 12 base62 characters (72 bits entropy) using CSPRNG.
/// Always returns exactly `MEETING_CODE_LENGTH` characters, left-padded
/// with '0' if the random value produces fewer digits.
fn generate_meeting_code() -> Result<String, GcError> {
    let rng = SystemRandom::new();
    let mut bytes = [0u8; MEETING_CODE_RANDOM_BYTES];

    rng.fill(&mut bytes).map_err(|e| {
        tracing::error!(target: "gc.handlers.meetings", error = %e, "Failed to generate random bytes for meeting code");
        GcError::Internal("RNG failure".to_string())
    })?;

    // Convert bytes to a big integer (u128 can hold 9 bytes = 72 bits)
    let mut value: u128 = 0;
    for &b in &bytes {
        value = (value << 8) | u128::from(b);
    }

    // Encode as base62, extracting digits from least-significant end
    let mut code = Vec::with_capacity(MEETING_CODE_LENGTH);
    for _ in 0..MEETING_CODE_LENGTH {
        let idx = (value % 62) as usize;
        let ch = BASE62_CHARS
            .get(idx)
            .ok_or_else(|| GcError::Internal("Base62 index out of range".to_string()))?;
        code.push(*ch);
        value /= 62;
    }

    // Reverse to get most-significant digit first (consistent ordering)
    code.reverse();

    String::from_utf8(code)
        .map_err(|_| GcError::Internal("Meeting code contained invalid UTF-8".to_string()))
}

/// Generate a cryptographically secure join token secret.
///
/// Produces 32 random bytes (256 bits) hex-encoded to 64 characters.
fn generate_join_token_secret() -> Result<String, GcError> {
    let rng = SystemRandom::new();
    let mut bytes = [0u8; JOIN_TOKEN_SECRET_BYTES];

    rng.fill(&mut bytes).map_err(|e| {
        tracing::error!(target: "gc.handlers.meetings", error = %e, "CSPRNG fill failed while generating the join credential");
        GcError::Internal("RNG failure".to_string())
    })?;

    Ok(hex::encode(bytes))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_user_id_plain_uuid() {
        let uuid = Uuid::new_v4();
        let result = parse_user_id(&uuid.to_string());
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), uuid);
    }

    #[test]
    fn test_parse_user_id_with_prefix() {
        let uuid = Uuid::new_v4();
        let sub = format!("user:{}", uuid);
        let result = parse_user_id(&sub);
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), uuid);
    }

    #[test]
    fn test_parse_user_id_invalid() {
        let result = parse_user_id("invalid-uuid");
        assert!(result.is_err());
    }

    #[test]
    fn test_generate_guest_id() {
        let result = generate_guest_id();
        assert!(result.is_ok());

        let guest_id = result.unwrap();
        // Check it's a valid v4 UUID
        assert_eq!(guest_id.get_version_num(), 4);
    }

    #[test]
    fn test_generate_guest_id_uniqueness() {
        let id1 = generate_guest_id().unwrap();
        let id2 = generate_guest_id().unwrap();
        assert_ne!(id1, id2);
    }

    #[test]
    fn test_default_capabilities() {
        assert!(DEFAULT_PARTICIPANT_CAPABILITIES.contains(&"audio"));
        assert!(DEFAULT_PARTICIPANT_CAPABILITIES.contains(&"video"));
        assert!(DEFAULT_PARTICIPANT_CAPABILITIES.contains(&"screen_share"));
        assert!(DEFAULT_PARTICIPANT_CAPABILITIES.contains(&"chat"));
    }

    // ========================================================================
    // Meeting Code Generation Tests
    // ========================================================================

    #[test]
    fn test_generate_meeting_code_format() {
        let code = generate_meeting_code().unwrap();
        assert_eq!(
            code.len(),
            MEETING_CODE_LENGTH,
            "Meeting code must be exactly {} chars",
            MEETING_CODE_LENGTH
        );

        // All characters must be base62 (0-9, A-Z, a-z)
        for ch in code.chars() {
            assert!(
                ch.is_ascii_alphanumeric(),
                "Meeting code char '{}' is not base62",
                ch
            );
        }
    }

    #[test]
    fn test_generate_meeting_code_uniqueness() {
        let code1 = generate_meeting_code().unwrap();
        let code2 = generate_meeting_code().unwrap();
        assert_ne!(code1, code2, "Two generated codes should differ");
    }

    #[test]
    fn test_generate_meeting_code_always_12_chars() {
        // Generate many codes to verify padding works even when
        // random bytes produce small values (leading zeros)
        for _ in 0..100 {
            let code = generate_meeting_code().unwrap();
            assert_eq!(code.len(), 12);
        }
    }

    // ========================================================================
    // Join Token Secret Generation Tests
    // ========================================================================

    #[test]
    fn test_generate_join_token_secret_format() {
        let secret = generate_join_token_secret().unwrap();

        // 32 bytes hex-encoded = 64 hex characters
        assert_eq!(secret.len(), 64, "Join token secret must be 64 hex chars");

        // All characters must be valid hex
        for ch in secret.chars() {
            assert!(
                ch.is_ascii_hexdigit(),
                "Join token secret char '{}' is not hex",
                ch
            );
        }
    }

    #[test]
    fn test_generate_join_token_secret_uniqueness() {
        let secret1 = generate_join_token_secret().unwrap();
        let secret2 = generate_join_token_secret().unwrap();
        assert_ne!(secret1, secret2, "Two generated secrets should differ");
    }

    // ========================================================================
    // Role Validation Tests
    // ========================================================================

    #[test]
    fn test_meeting_create_roles_user() {
        let roles = ["user".to_string()];
        assert!(roles
            .iter()
            .any(|r| MEETING_CREATE_ROLES.contains(&r.as_str())));
    }

    #[test]
    fn test_meeting_create_roles_admin() {
        let roles = ["admin".to_string()];
        assert!(roles
            .iter()
            .any(|r| MEETING_CREATE_ROLES.contains(&r.as_str())));
    }

    #[test]
    fn test_meeting_create_roles_org_admin() {
        let roles = ["org_admin".to_string()];
        assert!(roles
            .iter()
            .any(|r| MEETING_CREATE_ROLES.contains(&r.as_str())));
    }

    #[test]
    fn test_meeting_create_roles_viewer_rejected() {
        let roles = ["viewer".to_string()];
        assert!(!roles
            .iter()
            .any(|r| MEETING_CREATE_ROLES.contains(&r.as_str())));
    }

    #[test]
    fn test_meeting_create_roles_empty_rejected() {
        let roles: Vec<String> = vec![];
        assert!(!roles
            .iter()
            .any(|r| MEETING_CREATE_ROLES.contains(&r.as_str())));
    }
}
