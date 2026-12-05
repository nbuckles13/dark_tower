//! `MediaHandlerService` gRPC server implementation.
//!
//! Implements the MC→MH gRPC service from `internal.proto`.
//!
//! **Forwarding policy gains fields, not sibling RPCs** (ADR-0036 §8):
//! `RegisterMeeting` *is* the MC→MH control plane. Meeting lifecycle teardown is
//! a distinct concern with its own RPC, `EndMeeting` (story 2 R-20), implemented
//! here: release on the registering MC's `mc_id`, idempotent acknowledgement for
//! an unknown meeting, `FAILED_PRECONDITION` on a mismatch.
//! `GetMeetingRegistration` is a read ("is this meeting registered here?")
//! that changes nothing. The `Register`,
//! `RouteMedia` and `StreamTelemetry` stubs were retired with the 2026-09-01
//! `internal.proto` reshape; see the tombstone block in that file.
//!
//! # What this handler does
//!
//! 1. validates the registration RECORD (ids, endpoint, a non-zero heartbeat
//!    interval, a 32-byte `media_dial` public key), rejecting the whole
//!    request before any upsert on a fault;
//! 2. validates the forwarding POLICY (pure: nothing touched yet);
//! 3. upserts the record — even when the policy was refused, which then
//!    becomes the meeting's `apply_refusal` (ADR-0039 §1: heartbeats start at
//!    the upsert, so a first-apply refusal still reports 0 plus its refusal)
//!    — installing the meeting's `media_dial` key with it (ADR-0039 §5; the
//!    pending-before-registration path is deleted, §3);
//! 4. on a valid policy, hands it to the session actor over the
//!    **config-apply** mailbox, separate from the bounded lifecycle mailbox;
//! 5. answers with what MH's live forward path **actually reflects**.
//!
//! # The response is read from the live snapshot, never from the request
//!
//! `applied_generation` and `applied_source_streams` are read from
//! [`SessionManagerHandle::routing_snapshot`] *after* the apply resolves — on
//! every path, including mailbox-full, timeout and apply failure. `req` is not
//! in scope at the point the response is built.
//!
//! That is deliberate structure rather than discipline. ADR-0036 §8: MC sends
//! generation 7, MH enqueues and returns success, the mailbox is full or the
//! apply errors, and *MC believes MH runs 7 while MH runs 4* — a partial
//! blackhole with every liveness signal green. `internal.proto` puts it
//! bluntly: an implementer who writes `applied_generation: req.policy_generation`
//! "has deleted the feature while leaving the field". Here there is no wire
//! from the request to the response for that value to travel along.
//!
//! # Security
//!
//! All incoming requests are validated by `MhAuthLayer` before reaching these
//! handlers. Reject messages and log lines on this path carry **counts and
//! bounded static reasons only** — never a `sender_id`, `slot_id`,
//! `egress_stream_id` or meeting id. ADR-0036 §11 bars per-stream identity from
//! telemetry, and `internal.proto` flags this request as "the obvious new back
//! door for it now that `StreamTelemetry` is gone".
//!
//! No key material of any kind crosses this contract (ADR-0036 §4): MH is
//! keyless, and logs here carry `key_custody=operator`.

use std::time::{Duration, Instant};

use crate::auth::MediaDialKey;
use crate::config::PolicyLimits;
use crate::observability::metrics::{self, GrpcMethod, MeetingTeardownOutcome, PolicyApplyOutcome};
use crate::routing::MeetingPolicy;
use crate::session::release::ReleaseKind;
use crate::session::{
    ApplyFailure, ApplyOutcome, EndMeetingFailure, MeetingRegistration, RegisterRefusal,
    RegistrationQueryFailure, SessionManagerHandle,
};
use common::observability::labels::KEY_CUSTODY_OPERATOR;
use proto_gen::dark_tower::internal::v1::media_handler_service_server::MediaHandlerService;
use proto_gen::dark_tower::internal::v1::{
    EndMeetingRequest, EndMeetingResponse, GetMeetingRegistrationRequest,
    GetMeetingRegistrationResponse, RegisterMeetingRequest, RegisterMeetingResponse,
};
use tonic::{Request, Response, Status};
use tracing::instrument;

/// Maximum allowed length for `meeting_id` and `mc_id` fields.
/// Prevents `HashMap` key bloat from malicious or buggy callers.
const MAX_ID_LENGTH: usize = 256;

/// Maximum allowed length for `mc_grpc_endpoint`.
/// 2048 bytes is generous for any legitimate gRPC endpoint URL.
const MAX_ENDPOINT_LENGTH: usize = 2048;

/// The generic `INVALID_ARGUMENT` text for an `EndMeeting` with no valid
/// cause (no id echoed).
const INVALID_CAUSE_MESSAGE: &str = "cause is required and must be a known ReleaseCause";

/// Media Handler gRPC service.
pub struct MhMediaService {
    session_manager: SessionManagerHandle,
    /// This handler's identity, as it identifies itself to MC.
    ///
    /// The **same** value `GcClient` registers with GC, so MC can compare it
    /// against the `MhAssignment.mh_id` it dialed and fail loud on a mismatch.
    /// Never derived from a pod name or any other infrastructure topology.
    handler_id: String,
    /// Bounds applied to the request before any routing table is built.
    policy_limits: PolicyLimits,
    /// Whether an MC may name a loopback `mc_grpc_endpoint`. Refused unless
    /// [`Self::with_loopback_peer_endpoints`] says otherwise.
    loopback_peer_endpoints: common::tls::LoopbackPeers,
}

impl MhMediaService {
    /// Create a new media handler service.
    #[must_use]
    pub fn new(
        session_manager: SessionManagerHandle,
        handler_id: String,
        policy_limits: PolicyLimits,
    ) -> Self {
        Self {
            session_manager,
            handler_id,
            policy_limits,
            loopback_peer_endpoints: common::tls::LoopbackPeers::Refused,
        }
    }

    /// TEST SEAM: allow an MC to name a loopback `mc_grpc_endpoint`. Nothing
    /// deployed calls this — an MC is never on MH's loopback, in Kind or
    /// anywhere else — so there is no config key for it. In-process tests,
    /// whose mock MCs ARE on loopback, do.
    #[must_use]
    pub fn with_loopback_peer_endpoints(mut self, loopback: common::tls::LoopbackPeers) -> Self {
        self.loopback_peer_endpoints = loopback;
        self
    }

    // There is deliberately no `Default` impl. A handler with no identity
    // cannot answer `RegisterMeeting` truthfully, and a default would have to
    // invent the value MC uses to detect a misrouted handler.

    /// Build the response from MH's own live state.
    ///
    /// The only place `applied_generation` and `applied_source_streams` come
    /// from — both from ONE snapshot load, so they describe the same installed
    /// generation and cannot tear.
    fn respond(&self, meeting: &crate::routing::MeetingKey) -> RegisterMeetingResponse {
        let snapshot = self.session_manager.routing_snapshot();
        RegisterMeetingResponse {
            // "Received and parsed." That is all it means. MC must not treat
            // it as success; only `applied_generation` matching what it sent
            // is success.
            accepted: true,
            applied_generation: snapshot.generation_for(meeting),
            handler_id: self.handler_id.clone(),
            // The per-stream echo, from the APPLIED snapshot, never the
            // received request.
            applied_source_streams: snapshot.applied_source_streams_for(meeting),
        }
    }
}

#[tonic::async_trait]
impl MediaHandlerService for MhMediaService {
    /// Register a meeting and apply its forwarding policy (ADR-0036 §8).
    #[instrument(skip_all)]
    async fn register_meeting(
        &self,
        request: Request<RegisterMeetingRequest>,
    ) -> Result<Response<RegisterMeetingResponse>, Status> {
        let req = request.into_inner();

        // -------------------------------------------------------------------
        // Pre-boundary checks: caller identity and reachability scalars only.
        //
        // These read `meeting_id` / `mc_id` / `mc_grpc_endpoint` and never
        // touch `egress_streams`, `selection_rules` or `policy_generation`, so
        // they are NOT policy outcomes and record no
        // `mh_media_policy_applies_total` sample. "This caller's endpoint is
        // malformed" and "MC's assignment computation produced a policy MH will
        // not apply" have different owners and different 3am remedies; sharing
        // a series would also make that counter's sum unusable as a
        // denominator.
        // -------------------------------------------------------------------
        if let Err(reason) = validate_caller_ids(&req.meeting_id, &req.mc_id) {
            metrics::record_grpc_request(GrpcMethod::RegisterMeeting, "error");
            return Err(Status::invalid_argument(reason));
        }
        if req.mc_grpc_endpoint.is_empty() {
            metrics::record_grpc_request(GrpcMethod::RegisterMeeting, "error");
            return Err(Status::invalid_argument("mc_grpc_endpoint is required"));
        }
        if req.mc_grpc_endpoint.len() > MAX_ENDPOINT_LENGTH {
            metrics::record_grpc_request(GrpcMethod::RegisterMeeting, "error");
            return Err(Status::invalid_argument(
                "mc_grpc_endpoint exceeds maximum length",
            ));
        }
        // TLS only (ADR-0041 §4). MH dials this endpoint with its bearer, and
        // sends nothing unless it presents the MC service's certificate. The
        // endpoint must also be an address a peer can be at: an IP literal,
        // never loopback, link-local, unspecified, multicast or broadcast.
        if let Err(reason) = common::tls::require_peer_endpoint(
            "mc_grpc_endpoint",
            &req.mc_grpc_endpoint,
            self.loopback_peer_endpoints,
        ) {
            metrics::record_grpc_request(GrpcMethod::RegisterMeeting, "error");
            return Err(Status::invalid_argument(reason));
        }
        // A RECORD reject (`RegisterMeetingRequest.heartbeat_interval_ms`): MH
        // has no cadence of its own, so a 0 interval cannot be heartbeated.
        // Logged on EVERY refusal with a stable `reason`: this is the
        // deploy-skew signal for an MC below story 4 MC-B1, which sends 0
        // (docs/runbooks/mh-deployment.md §Rollback). Counted on
        // `mh_grpc_requests_total{method="register_meeting",status="error"}`.
        if req.heartbeat_interval_ms == 0 {
            metrics::record_grpc_request(GrpcMethod::RegisterMeeting, "error");
            tracing::warn!(
                target: "mh.grpc.service",
                key_custody = KEY_CUSTODY_OPERATOR,
                reason = "zero_heartbeat_interval",
                meeting_id = %req.meeting_id,
                mc_id = %req.mc_id,
                "Rejecting registration: heartbeat_interval_ms is 0 (an MC below story 4 \
                 MC-B1?); nothing recorded"
            );
            return Err(Status::invalid_argument(
                "heartbeat_interval_ms must be non-zero",
            ));
        }
        // A RECORD reject (`RegisterMeetingRequest.media_dial_public_key`,
        // ADR-0039 §5): the meeting's PUBLIC dial-verification key is exactly
        // 32 bytes or the whole request is refused before the upsert, so the
        // prior key (if any) stays in force. No bytes and no length reach the
        // log or the status.
        let Some(media_dial_key) = MediaDialKey::from_wire(&req.media_dial_public_key) else {
            metrics::record_grpc_request(GrpcMethod::RegisterMeeting, "error");
            tracing::warn!(
                target: "mh.grpc.service",
                key_custody = KEY_CUSTODY_OPERATOR,
                reason = "media_dial_key_length",
                meeting_id = %req.meeting_id,
                mc_id = %req.mc_id,
                "Rejecting registration: media_dial_public_key is not exactly 32 bytes (an MC \
                 below story 4 MC-D sends none); nothing recorded"
            );
            return Err(Status::invalid_argument(
                "media_dial_public_key must be exactly 32 bytes",
            ));
        };

        // -------------------------------------------------------------------
        // Policy boundary. Everything below reads policy-bearing fields, so
        // every terminal path from here records exactly one outcome.
        //
        // Validation is PURE and runs before any state is touched, but its
        // verdict no longer gates the record upsert (ADR-0039 §1; the
        // `RegisterMeetingRequest` header in `internal.proto`): the RECORD is
        // upserted even when the policy is refused, so the meeting's
        // heartbeats start and report `applied_generation` (the prior
        // installed one, or 0) plus the refusal. The installed snapshot is
        // untouched by a refusal — a refused registration never regresses
        // live forwarding.
        // -------------------------------------------------------------------
        let validated = MeetingPolicy::from_request(&req, &self.policy_limits);
        let policy_rejection = validated.as_ref().err().copied();

        // ORDER IS LOAD-BEARING for `EndMeeting`: this upsert runs BEFORE the
        // apply, so every record-valid registration rebinds the meeting's
        // `mc_id` whatever its policy or generation outcome. A failover MC
        // re-registering below the applied generation (refused as stale) must
        // still take over ownership, or it could never release the meeting
        // (`internal.proto`, `EndMeetingRequest`). Do not move this behind
        // `apply_policy`.
        match self
            .session_manager
            .register_meeting(
                req.meeting_id.clone(),
                MeetingRegistration {
                    mc_id: req.mc_id.clone(),
                    mc_grpc_endpoint: req.mc_grpc_endpoint.clone(),
                    heartbeat_interval: Duration::from_millis(u64::from(req.heartbeat_interval_ms)),
                    registered_at: Instant::now(),
                    media_dial_key,
                },
                policy_rejection,
                self.policy_limits.max_registered_meetings,
            )
            .await
        {
            Ok(()) => {}
            // Refused whole: nothing upserted or applied, so this is
            // the ONLY policy outcome this registration records — never also
            // `no_generation` or an apply outcome — and the request is an error,
            // not a success. The actor logged the WARN with the counts.
            Err(RegisterRefusal::MeetingCapReached { held, cap }) => {
                metrics::record_media_policy_apply(PolicyApplyOutcome::RejectedMeetingCap);
                metrics::record_grpc_request(GrpcMethod::RegisterMeeting, "error");
                return Err(Status::resource_exhausted(format!(
                    "media handler holds its maximum of {cap} registered meetings \
                     ({held} held); new meeting refused"
                )));
            }
            // The session actor is gone: nothing recorded (no dial key). An
            // error MC's push retries, never a silent "registered". Not a
            // policy outcome: the policy was never considered.
            Err(RegisterRefusal::ActorUnavailable) => {
                metrics::record_grpc_request(GrpcMethod::RegisterMeeting, "error");
                tracing::warn!(
                    target: "mh.grpc.service",
                    key_custody = KEY_CUSTODY_OPERATOR,
                    reason = "session_actor_unavailable",
                    meeting_id = %req.meeting_id,
                    "Rejecting registration: the session actor is unavailable; nothing recorded"
                );
                return Err(Status::unavailable(
                    "media handler session state unavailable",
                ));
            }
        }

        let policy = match validated {
            Ok(policy) => policy,
            Err(rejection) => {
                // Still INVALID_ARGUMENT on the wire, but the record WAS
                // upserted: an error status here does not mean "nothing
                // recorded" (`internal.proto`, `RegisterMeetingRequest`).
                metrics::record_media_policy_apply(rejection.outcome());
                metrics::record_grpc_request(GrpcMethod::RegisterMeeting, "error");
                tracing::warn!(
                    target: "mh.grpc.service",
                    key_custody = KEY_CUSTODY_OPERATOR,
                    reason = rejection.reason(),
                    policy_apply_outcome = rejection.outcome().as_label(),
                    egress_stream_count = req.egress_streams.len(),
                    source_stream_count = req.source_streams.len(),
                    "Rejecting registration policy; record upserted, live policy unchanged, \
                     heartbeats report the refusal"
                );
                return Err(Status::invalid_argument(rejection.reason()));
            }
        };

        // What MC declared, captured before `policy` moves into the apply, for
        // the two-ends check below. Identity-bearing values; only COUNTS ever
        // leave this function.
        let declared_streams = echo_set(&policy.declarations.echo());
        let received_generation = policy.generation;
        let meeting = policy.meeting.clone();

        let outcome = if received_generation == 0 {
            // ORDERING CONSTRAINT — DO NOT TURN THIS INTO A REJECTION HERE.
            //
            // `internal.proto` makes 0 invalid and requires MH to reject it,
            // but its precondition is MC emitting >= 1, which lands at **story
            // task 13**. Enforcing the rejection before that rejects EVERY
            // registration MC sends for the whole window: no meeting is ever
            // registered and no client can ever be admitted (no meeting holds a
            // dial key) — ADR-0036 §8's opening paragraph almost
            // verbatim, "a permanent media blackhole for that meeting until it
            // emptied, reached through an ordinary rolling deploy". Enforcing
            // this MUST out of order reintroduces the exact failure §8 exists
            // to eliminate, through the field added to prevent it.
            //
            // The obvious workaround — have MC send 1 now — is WRONG and is
            // recorded so it is not rediscovered as a fix: MH would apply
            // "1 = no edges", and task 13's first real assignment is also
            // naturally 1, so MH would no-op the real policy. That trades a
            // loud outage for a silent one.
            //
            // So: install nothing, advance nothing, reject nothing. The
            // registration still upserts the record (key included).
            // `applied_generation` stays at whatever is genuinely installed — which for an already-programmed meeting is its prior
            // generation, NOT 0.
            if !policy.edges.is_empty() {
                tracing::warn!(
                    target: "mh.grpc.service",
                    key_custody = KEY_CUSTODY_OPERATOR,
                    egress_stream_count = policy.edges.len(),
                    "Registration carries policy but names no policy_generation; \
                     nothing installed (see internal.proto ordering constraint)"
                );
            }
            PolicyApplyOutcome::NoGeneration
        } else {
            self.session_manager
                .apply_policy(
                    policy,
                    self.policy_limits.max_total_egress_edges,
                    Duration::from_millis(self.policy_limits.policy_apply_timeout_ms),
                )
                .await
                .into()
        };

        let response = self.respond(&meeting);

        // ADR-0036 §8's two-ends-must-agree check, MH's half. The cautionary
        // precedent §8 cites is a capacity value advertised to GC and enforced
        // nowhere — declared in one place, assumed in another, verified
        // nowhere. Compared against what MH actually installed, never against
        // what the request asked for.
        //
        // Gated on `Applied`, and that gate is load-bearing rather than
        // tidiness. On every other outcome MH deliberately installed nothing,
        // so the echo is the PRIOR generation's (or empty when nothing was ever
        // installed) and a "disagrees" line would be comparing two different
        // generations and reporting the difference as a contract fault. That
        // fires on exactly the paths an operator is already reading logs on —
        // mailbox-full, apply-timeout, stale re-assert, the gen-0 window —
        // naming a declaration disagreement as the cause of an incident whose
        // real cause is one WARN above it, with a completely different remedy.
        // Each of those outcomes reports itself; this line exists for the one
        // case nothing else can see.
        //
        // What survives the gate is the case worth the noise: an idempotent
        // re-assert at an ALREADY-INSTALLED generation whose declared streams
        // changed. MH honours the generation and does not swap (ADR-0036 §8),
        // so it reports `applied` while running streams other than the ones MC
        // just declared — a genuine two-ends divergence that no outcome label
        // distinguishes. A fresh install cannot reach here: it installs exactly
        // what it just parsed.
        //
        // PER STREAM (story 3): the declared source streams against the
        // applied echo, as SETS of (sender, stream, transport) — never
        // per-mode counts, which read green on a swap.
        // COUNTS ONLY in the log: which sender or stream differs is the
        // per-stream identity ADR-0036 §11 bars.
        if outcome == PolicyApplyOutcome::Applied {
            let applied_streams = echo_set(&response.applied_source_streams);
            if applied_streams != declared_streams {
                tracing::warn!(
                    target: "mh.grpc.service",
                    key_custody = KEY_CUSTODY_OPERATOR,
                    declared_source_stream_count = declared_streams.len(),
                    applied_source_stream_count = applied_streams.len(),
                    differing_source_stream_count =
                        applied_streams.symmetric_difference(&declared_streams).count(),
                    received_generation,
                    applied_generation = response.applied_generation,
                    "MC declared source streams that disagree with the ones MH has installed \
                     at this generation"
                );
            }
        }

        metrics::record_media_policy_apply(outcome);
        metrics::record_grpc_request(GrpcMethod::RegisterMeeting, "success");

        tracing::info!(
            target: "mh.grpc.service",
            key_custody = KEY_CUSTODY_OPERATOR,
            meeting_id = %req.meeting_id,
            mc_id = %req.mc_id,
            policy_apply_outcome = outcome.as_label(),
            received_generation,
            applied_generation = response.applied_generation,
            "Meeting registered"
        );

        Ok(Response::new(response))
    }

    /// Release a meeting's handler resources (story 2 R-20).
    ///
    /// The normative semantics are on `EndMeetingRequest` in
    /// `proto/dark_tower/internal/v1/internal.proto`; this implements them:
    ///
    /// - unknown or already-released meeting -> `acknowledged: true` (MC calls
    ///   every handler in the assigned set, including ones never registered);
    /// - `mc_id` equal to the registering MC's -> release, `acknowledged: true`;
    /// - `mc_id` MISMATCH -> `FAILED_PRECONDITION`. Never an idempotent accept
    ///   and never `acknowledged: false` (the decoded default, ambiguous with
    ///   the no-op). NOT `PERMISSION_DENIED`: `mc_id` is self-asserted and is
    ///   not an authorization control, and `PERMISSION_DENIED` is what
    ///   `MhAuthLayer` returns for a real authorization rejection.
    ///
    /// Channel authorization is `MhAuthLayer`'s existing two-layer gate (scope
    /// `service.write.mh`, caller `service_type` = meeting-controller for this
    /// service's path prefix) — this method adds no auth of its own.
    ///
    /// Every exit records exactly one `mh_grpc_requests_total{method=
    /// "end_meeting"}` sample, and every exit the actor decided records exactly
    /// one teardown outcome (counted by the actor).
    #[instrument(skip_all)]
    async fn end_meeting(
        &self,
        request: Request<EndMeetingRequest>,
    ) -> Result<Response<EndMeetingResponse>, Status> {
        let req = request.into_inner();

        // Pre-decision checks, before the ids reach the actor or any log line —
        // the SAME validator `register_meeting` uses.
        if let Err(reason) = validate_caller_ids(&req.meeting_id, &req.mc_id) {
            metrics::record_grpc_request(GrpcMethod::EndMeeting, "error");
            return Err(Status::invalid_argument(reason));
        }

        // The cause (story 4 MH-2; `EndMeetingRequest.cause`): UNSPECIFIED and
        // any number outside `ReleaseCause` are refused BEFORE any state
        // change and before the ownership check, so a malformed request is
        // INVALID_ARGUMENT, never FAILED_PRECONDITION. Generic status: no id
        // is echoed. The cause decides only the fate of connections awaiting
        // their bind and where the release is counted, never WHETHER MH releases.
        let kind = ReleaseKind::of(req.cause);
        if kind == ReleaseKind::NoCause {
            metrics::record_meeting_teardown(MeetingTeardownOutcome::RejectedInvalidCause);
            metrics::record_grpc_request(GrpcMethod::EndMeeting, "error");
            tracing::warn!(
                target: "mh.grpc.service",
                key_custody = KEY_CUSTODY_OPERATOR,
                meeting_id = %req.meeting_id,
                mc_id = %req.mc_id,
                cause = req.cause,
                "Refusing EndMeeting with no valid cause (an MC below story 4 MC-B1?); \
                 nothing released"
            );
            return Err(Status::invalid_argument(INVALID_CAUSE_MESSAGE));
        }

        let decided = self
            .session_manager
            .end_meeting(
                req.meeting_id,
                req.mc_id,
                kind,
                Duration::from_millis(self.policy_limits.policy_apply_timeout_ms),
            )
            .await;

        match decided {
            Ok(MeetingTeardownOutcome::Released | MeetingTeardownOutcome::UnknownMeeting) => {
                metrics::record_grpc_request(GrpcMethod::EndMeeting, "success");
                Ok(Response::new(EndMeetingResponse { acknowledged: true }))
            }
            // The actor never decides this (the cause is checked above);
            // answered as the invalid argument it is.
            Ok(MeetingTeardownOutcome::RejectedInvalidCause) => {
                metrics::record_grpc_request(GrpcMethod::EndMeeting, "error");
                Err(Status::invalid_argument(INVALID_CAUSE_MESSAGE))
            }
            Ok(MeetingTeardownOutcome::RejectedOwnership) => {
                metrics::record_grpc_request(GrpcMethod::EndMeeting, "error");
                // Generic on the wire: the registered `mc_id` is in the
                // server-side WARN only. Echoing it would hand a scoped-but-wrong
                // caller the exact string a matching forged release needs.
                Err(Status::failed_precondition(
                    "meeting is registered to a different mc_id; re-register before ending it",
                ))
            }
            Err(failure) => {
                metrics::record_grpc_request(GrpcMethod::EndMeeting, "error");
                tracing::warn!(
                    target: "mh.grpc.service",
                    key_custody = KEY_CUSTODY_OPERATOR,
                    reason = failure.reason(),
                    "EndMeeting not decided; nothing released on this attempt"
                );
                Err(match failure {
                    EndMeetingFailure::ActorUnavailable => {
                        Status::unavailable("media handler session actor unavailable")
                    }
                    EndMeetingFailure::Timeout => {
                        Status::unavailable("media handler did not decide EndMeeting in time")
                    }
                })
            }
        }
    }

    /// Whether this handler holds a registration for the meeting — a READ.
    ///
    /// The normative semantics are on `GetMeetingRegistrationRequest` in
    /// `proto/dark_tower/internal/v1/internal.proto`. It reads the same
    /// registration record `end_meeting`'s ownership decision reads and
    /// changes nothing: no teardown outcome is recorded, no owner-silence
    /// clock is reset, and neither answer is logged above DEBUG. "Not
    /// registered" is `registered: false`, never an error status.
    ///
    /// A handler that cannot answer (actor gone or slow) returns
    /// `UNAVAILABLE`, never `false`.
    ///
    /// Channel authorization is `MhAuthLayer`'s existing two-layer gate, which
    /// keys on this service's path prefix — this method adds no auth of its
    /// own and cannot be reached around it.
    ///
    /// Every exit records exactly one `mh_grpc_requests_total{method=
    /// "get_meeting_registration"}` sample and nothing else.
    #[instrument(skip_all)]
    async fn get_meeting_registration(
        &self,
        request: Request<GetMeetingRegistrationRequest>,
    ) -> Result<Response<GetMeetingRegistrationResponse>, Status> {
        let req = request.into_inner();

        // The SAME id rule the other two RPCs apply, before the id reaches
        // the actor.
        if let Err(reason) = validate_id("meeting_id", &req.meeting_id) {
            metrics::record_grpc_request(GrpcMethod::GetMeetingRegistration, "error");
            return Err(Status::invalid_argument(reason));
        }

        match self
            .session_manager
            .meeting_registration(
                req.meeting_id,
                Duration::from_millis(self.policy_limits.policy_apply_timeout_ms),
            )
            .await
        {
            Ok(registered) => {
                metrics::record_grpc_request(GrpcMethod::GetMeetingRegistration, "success");
                Ok(Response::new(GetMeetingRegistrationResponse { registered }))
            }
            Err(failure) => {
                metrics::record_grpc_request(GrpcMethod::GetMeetingRegistration, "error");
                tracing::warn!(
                    target: "mh.grpc.service",
                    key_custody = KEY_CUSTODY_OPERATOR,
                    reason = failure.reason(),
                    "GetMeetingRegistration not answered"
                );
                Err(match failure {
                    RegistrationQueryFailure::ActorUnavailable => {
                        Status::unavailable("media handler session actor unavailable")
                    }
                    RegistrationQueryFailure::Timeout => Status::unavailable(
                        "media handler did not answer GetMeetingRegistration in time",
                    ),
                })
            }
        }
    }
}

/// A per-stream echo as a comparable SET of `(sender, stream, transport)`.
fn echo_set(
    echo: &[proto_gen::dark_tower::internal::v1::SourceStreamEcho],
) -> std::collections::HashSet<(u32, u32, i32)> {
    echo.iter()
        .map(|e| (e.sender_id, e.stream_number, e.transport_mode))
        .collect()
}

/// The caller-identity id checks, shared by `RegisterMeeting` and `EndMeeting`
/// so the rule has one home rather than two copies held together by a comment
/// (the per-field rule itself is [`validate_id`], which
/// `GetMeetingRegistration` applies to its one id). Tightening it (byte vs
/// char length, a charset) then reaches the teardown RPC too, which is exactly
/// where a stale or misrouted caller's traffic arrives.
///
/// Reads no policy-bearing field, so a failure is PRE-boundary and records no
/// `mh_media_policy_applies_total` sample; the caller records its own
/// `mh_grpc_requests_total` error, because the `method` label differs.
///
/// Returns the `INVALID_ARGUMENT` message, not a `Status`: the caller builds the
/// status.
fn validate_caller_ids(meeting_id: &str, mc_id: &str) -> Result<(), String> {
    validate_id("meeting_id", meeting_id)?;
    validate_id("mc_id", mc_id)
}

/// THE id rule for every `MediaHandlerService` RPC: presence and
/// [`MAX_ID_LENGTH`]. Returns the `INVALID_ARGUMENT` message.
fn validate_id(field: &str, value: &str) -> Result<(), String> {
    if value.is_empty() {
        return Err(format!("{field} is required"));
    }
    if value.len() > MAX_ID_LENGTH {
        return Err(format!("{field} exceeds maximum length"));
    }
    Ok(())
}

/// Bridge the actor's outcome to the metric's bounded label set.
///
/// Two enums rather than one because they answer different questions: the actor
/// reports what it *did with the policy*, the metric reports *where the
/// registration ended up* — including the two outcomes the actor never sees,
/// `RejectedInvalid` (refused before the actor) and `NoGeneration` (never sent
/// to the actor).
impl From<ApplyOutcome> for PolicyApplyOutcome {
    fn from(outcome: ApplyOutcome) -> Self {
        match outcome {
            ApplyOutcome::Applied => Self::Applied,
            ApplyOutcome::RejectedStale => Self::RejectedStale,
            // A capacity refusal is not an MH fault: its own outcome, so the
            // deploy bake gate (which alerts on `apply_failed`) does not abort
            // on expected capacity pressure. Listed explicitly, before the
            // catch-all, so a new capacity-shaped failure is a decision.
            ApplyOutcome::Failed(ApplyFailure::StreamCeilingExceeded) => {
                Self::RejectedStreamCeiling
            }
            ApplyOutcome::Failed(
                ApplyFailure::MailboxFull
                | ApplyFailure::Timeout
                | ApplyFailure::ActorUnavailable
                | ApplyFailure::EdgeCapExceeded,
            ) => Self::ApplyFailed,
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::auth::MediaDialKey;
    use crate::routing::MeetingKey;
    use crate::session::{AdmitOutcome, ConnectionEntry, SessionManagerActor};
    // One fixture home for all three test sites that build these messages —
    // see `mh_test_utils::media_policy` for why.
    use mh_test_utils::media_policy::{egress, register_request};
    use proto_gen::dark_tower::internal::v1::{CandidateSource, EgressStream, ReleaseCause};
    use proto_gen::dark_tower::signaling::v1::TransportMode;

    use std::sync::Arc;

    const TEST_HANDLER_ID: &str = "mh-test-handler";

    fn make_service() -> (MhMediaService, SessionManagerHandle) {
        make_service_with_limits(PolicyLimits::for_tests())
    }

    fn make_service_with_limits(limits: PolicyLimits) -> (MhMediaService, SessionManagerHandle) {
        let sm = SessionManagerHandle::new_for_tests(crate::session::admission::test_admission());
        let svc = MhMediaService::new(sm.clone(), TEST_HANDLER_ID.to_string(), limits)
            .with_loopback_peer_endpoints(common::tls::LoopbackPeers::Allowed);
        (svc, sm)
    }

    /// A service whose actor is built but **never spawned**.
    ///
    /// The config-apply consumer is then *structurally absent* rather than
    /// merely slow, which is what makes the mailbox-full and apply-timeout
    /// gates deterministic instead of a race. The actor is returned so the
    /// caller can drop or run it explicitly.
    fn make_service_with_unspawned_actor(
        limits: PolicyLimits,
    ) -> (MhMediaService, SessionManagerHandle, SessionManagerActor) {
        let (sm, actor) = SessionManagerHandle::new_with_parts_for_tests(
            crate::session::admission::test_admission(),
        );
        let svc = MhMediaService::new(sm.clone(), TEST_HANDLER_ID.to_string(), limits)
            .with_loopback_peer_endpoints(common::tls::LoopbackPeers::Allowed);
        (svc, sm, actor)
    }

    fn policy_for(meeting: &str, generation: u64, streams: Vec<EgressStream>) -> MeetingPolicy {
        MeetingPolicy::from_request(
            &register_request(meeting, generation, streams),
            &PolicyLimits::for_tests(),
        )
        .unwrap()
    }

    fn make_register_request(
        meeting_id: &str,
        mc_id: &str,
        mc_grpc_endpoint: &str,
    ) -> Request<RegisterMeetingRequest> {
        Request::new(RegisterMeetingRequest {
            meeting_id: meeting_id.to_string(),
            mc_id: mc_id.to_string(),
            mc_grpc_endpoint: mc_grpc_endpoint.to_string(),
            egress_streams: Vec::new(),
            selection_rules: None,
            policy_generation: 0,
            source_streams: Vec::new(),
            heartbeat_interval_ms: mh_test_utils::media_policy::TEST_HEARTBEAT_INTERVAL_MS,
            media_dial_public_key: mh_test_utils::media_dial::meeting_public_key(),
        })
    }

    fn make_policy_request(
        meeting_id: &str,
        generation: u64,
        streams: Vec<EgressStream>,
    ) -> Request<RegisterMeetingRequest> {
        Request::new(register_request(meeting_id, generation, streams))
    }

    // =======================================================================
    // Story 2 R-20: EndMeeting
    // =======================================================================

    fn end_request(meeting_id: &str, mc_id: &str) -> Request<EndMeetingRequest> {
        Request::new(EndMeetingRequest {
            meeting_id: meeting_id.to_string(),
            mc_id: mc_id.to_string(),
            cause: ReleaseCause::MeetingEnded as i32,
        })
    }

    /// Register `meeting_id` under `mc_id` at `generation` with `streams`.
    fn owned_policy_request(
        meeting_id: &str,
        mc_id: &str,
        generation: u64,
        streams: Vec<EgressStream>,
    ) -> Request<RegisterMeetingRequest> {
        let mut req = register_request(meeting_id, generation, streams);
        req.mc_id = mc_id.to_string();
        Request::new(req)
    }

    /// The matching `mc_id` releases EVERYTHING the meeting holds: routes gone,
    /// edges back, generation forgotten, registration gone, its server-muted
    /// set gone with its routes, and its active connections CLOSED and removed
    /// — acknowledged, with the teardown counter and the method label selecting
    /// `released` / `end_meeting`.
    ///
    /// Each released thing is first shown to EXIST (the connection registered
    /// and open, the mute installed), so no "gone" assertion can pass because
    /// the setup never put it there.
    #[tokio::test]
    async fn end_meeting_from_the_registering_mc_releases_everything() {
        use common::observability::testing::MetricAssertion;
        // Snapshot BEFORE building the service: the teardown counters are
        // handles the actor resolves at construction, bound to whichever
        // recorder is current then. A snapshot taken afterwards would read 0
        // whatever the actor did.
        let snap = MetricAssertion::snapshot();
        let (svc, sm) = make_service();
        let key = MeetingKey::new("m-1");
        let muted = crate::routing::SenderId::from_wire(6).unwrap();
        // Sender 6 server-muted: its declared stream at DROP_AT_INGRESS.
        let mut muted_req = mh_test_utils::media_policy::register_request_muted(
            "m-1",
            5,
            vec![egress(1, 5, 0, 6), egress(2, 6, 0, 5)],
            &[6],
        );
        muted_req.mc_id = "mc-a".to_string();
        svc.register_meeting(Request::new(muted_req)).await.unwrap();

        // An ACTIVE connection on the meeting, whose close token we keep.
        let close = tokio_util::sync::CancellationToken::new();
        sm.admit_connection(
            "m-1",
            crate::session::ConnectionEntry {
                connection_id: "conn-1".to_string(),
                participant_id: "user-1".to_string(),
                connected_at: Instant::now(),
                close: close.clone(),
                is_bound: false,
            },
            MediaDialKey::from_wire(&mh_test_utils::media_dial::meeting_public_key()).unwrap(),
            2,
        )
        .await;
        // Bound, so the release closes it whatever the cause (ADR-0039 §6).
        assert_eq!(
            sm.bind_connection(
                "m-1",
                "conn-1",
                crate::routing::SenderId::from_wire(9).unwrap()
            )
            .await,
            crate::session::BindOutcome::Bound
        );

        // PRECONDITIONS: everything the release must remove is present.
        let before = sm.routing_snapshot();
        assert_eq!(before.total_edges(), 2);
        assert!(
            before.is_server_muted(&key, muted),
            "control: mute installed"
        );
        assert_eq!(sm.active_connection_count().await, 1, "control: connected");
        assert!(!close.is_cancelled(), "control: connection open");

        let resp = svc
            .end_meeting(end_request("m-1", "mc-a"))
            .await
            .unwrap()
            .into_inner();

        assert!(resp.acknowledged);
        let after = sm.routing_snapshot();
        assert_eq!(after.total_edges(), 0, "edges return to the budget");
        assert!(after.routes_for(&key).is_none());
        assert_eq!(after.generation_for(&key), 0);
        assert!(!sm.is_meeting_registered("m-1").await);
        // The meeting-keyed state beyond routes (task 12 item 3).
        assert!(
            !after.is_server_muted(&key, muted),
            "the muted set goes with the meeting's routes"
        );
        assert!(close.is_cancelled(), "the active connection is closed");
        assert_eq!(
            sm.active_connection_count().await,
            0,
            "the active-connection entry is removed"
        );
        snap.counter("mh_media_meeting_teardowns_total")
            .with_labels(&[("outcome", "released"), ("key_custody", "operator")])
            .assert_delta(1);
        snap.counter("mh_grpc_requests_total")
            .with_labels(&[("method", "end_meeting"), ("status", "success")])
            .assert_delta(1);
        // Exactly the ONE setup registration: the teardown was not also
        // counted as a `RegisterMeeting` receipt.
        snap.counter("mh_grpc_requests_total")
            .with_labels(&[("method", "register_meeting"), ("status", "success")])
            .assert_delta(1);
    }

    /// A different `mc_id` is refused with `FAILED_PRECONDITION` — never
    /// `PERMISSION_DENIED`, never an ack — the status does not echo the owner's
    /// id, and NOTHING is released.
    #[tokio::test]
    async fn end_meeting_from_a_different_mc_is_refused_and_releases_nothing() {
        use common::observability::testing::MetricAssertion;
        // Snapshot BEFORE building the service: the teardown counters are
        // handles the actor resolves at construction, bound to whichever
        // recorder is current then. A snapshot taken afterwards would read 0
        // whatever the actor did.
        let snap = MetricAssertion::snapshot();
        let (svc, sm) = make_service();
        svc.register_meeting(owned_policy_request(
            "m-1",
            "mc-a",
            5,
            vec![egress(1, 5, 0, 6)],
        ))
        .await
        .unwrap();
        let before = sm.routing_snapshot();

        let status = svc
            .end_meeting(end_request("m-1", "mc-b"))
            .await
            .expect_err("a mismatch must never be acknowledged");

        assert_eq!(status.code(), tonic::Code::FailedPrecondition);
        assert_ne!(status.code(), tonic::Code::PermissionDenied);
        assert!(
            !status.message().contains("mc-a"),
            "the status must not disclose the registering mc_id: {}",
            status.message()
        );
        assert!(Arc::ptr_eq(&before, &sm.routing_snapshot()), "no swap");
        assert!(sm.is_meeting_registered("m-1").await);
        snap.counter("mh_media_meeting_teardowns_total")
            .with_labels(&[
                ("outcome", "rejected_ownership"),
                ("key_custody", "operator"),
            ])
            .assert_delta(1);
        snap.counter("mh_media_meeting_teardowns_total")
            .with_labels(&[("outcome", "released"), ("key_custody", "operator")])
            .assert_delta(0);
        snap.counter("mh_grpc_requests_total")
            .with_labels(&[("method", "end_meeting"), ("status", "error")])
            .assert_delta(1);
    }

    /// Unknown and already-released meetings are an acknowledged no-op,
    /// distinguishable from both the release and the reject.
    #[tokio::test]
    async fn end_meeting_for_an_unknown_or_released_meeting_is_an_acknowledged_no_op() {
        use common::observability::testing::MetricAssertion;
        // Snapshot BEFORE building the service: the teardown counters are
        // handles the actor resolves at construction, bound to whichever
        // recorder is current then. A snapshot taken afterwards would read 0
        // whatever the actor did.
        let snap = MetricAssertion::snapshot();
        let (svc, _sm) = make_service();
        svc.register_meeting(owned_policy_request("m-1", "mc-a", 1, vec![]))
            .await
            .unwrap();
        svc.end_meeting(end_request("m-1", "mc-a")).await.unwrap();

        for meeting in ["never-registered", "m-1"] {
            let resp = svc
                .end_meeting(end_request(meeting, "mc-a"))
                .await
                .unwrap()
                .into_inner();
            assert!(resp.acknowledged, "{meeting}: must acknowledge");
        }
        snap.counter("mh_media_meeting_teardowns_total")
            .with_labels(&[("outcome", "unknown_meeting"), ("key_custody", "operator")])
            .assert_delta(2);
        // The setup's one real release, and no more: the two no-ops did not
        // count as releases.
        snap.counter("mh_media_meeting_teardowns_total")
            .with_labels(&[("outcome", "released"), ("key_custody", "operator")])
            .assert_delta(1);
        snap.counter("mh_media_meeting_teardowns_total")
            .with_labels(&[
                ("outcome", "rejected_ownership"),
                ("key_custody", "operator"),
            ])
            .assert_delta(0);
    }

    /// The MC-restart / failover case: a new `mc_id` re-registers at a STALE
    /// generation (refused as stale — no apply), yet that registration still
    /// rebinds ownership, so the new MC can release. If the rebind were gated
    /// on the generation outcome the meeting would be stranded forever.
    #[tokio::test]
    async fn a_stale_generation_reregistration_still_rebinds_ownership_for_release() {
        let (svc, sm) = make_service();
        svc.register_meeting(owned_policy_request(
            "m-1",
            "mc-old",
            9,
            vec![egress(1, 5, 0, 6)],
        ))
        .await
        .unwrap();

        let stale = svc
            .register_meeting(owned_policy_request(
                "m-1",
                "mc-new",
                1,
                vec![egress(1, 5, 0, 6)],
            ))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(
            stale.applied_generation, 9,
            "the stale policy did not apply"
        );

        assert_eq!(
            svc.end_meeting(end_request("m-1", "mc-old"))
                .await
                .unwrap_err()
                .code(),
            tonic::Code::FailedPrecondition,
            "the previous owner no longer owns it"
        );
        assert!(
            svc.end_meeting(end_request("m-1", "mc-new"))
                .await
                .unwrap()
                .into_inner()
                .acknowledged
        );
        assert!(!sm.is_meeting_registered("m-1").await);
    }

    /// Release forgets the applied generation, so a same-id meeting re-created
    /// at generation 1 is a FRESH INSTALL — exactly as on a fresh pod — not a
    /// `rejected_stale` blackhole.
    #[tokio::test]
    async fn release_then_reregister_at_generation_one_installs_fresh() {
        let (svc, _sm) = make_service();
        svc.register_meeting(owned_policy_request(
            "m-1",
            "mc-a",
            7,
            vec![egress(1, 5, 0, 6)],
        ))
        .await
        .unwrap();
        svc.end_meeting(end_request("m-1", "mc-a")).await.unwrap();

        let resp = svc
            .register_meeting(owned_policy_request(
                "m-1",
                "mc-a",
                1,
                vec![egress(1, 5, 0, 6)],
            ))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(resp.applied_generation, 1);
    }

    /// Malformed ids are refused before the actor decides anything: an
    /// `end_meeting` error, and NO teardown outcome.
    #[tokio::test]
    async fn end_meeting_rejects_malformed_ids_without_a_teardown_outcome() {
        use common::observability::testing::MetricAssertion;
        // Snapshot BEFORE building the service: the teardown counters are
        // handles the actor resolves at construction, bound to whichever
        // recorder is current then. A snapshot taken afterwards would read 0
        // whatever the actor did.
        let snap = MetricAssertion::snapshot();
        let (svc, _sm) = make_service();
        let long = "x".repeat(MAX_ID_LENGTH + 1);
        for (meeting, mc) in [
            ("", "mc"),
            ("m", ""),
            (long.as_str(), "mc"),
            ("m", long.as_str()),
        ] {
            assert_eq!(
                svc.end_meeting(end_request(meeting, mc))
                    .await
                    .unwrap_err()
                    .code(),
                tonic::Code::InvalidArgument
            );
        }
        snap.counter("mh_grpc_requests_total")
            .with_labels(&[("method", "end_meeting"), ("status", "error")])
            .assert_delta(4);
        // POSITIVE CONTROL for the zeros below: one well-formed call on the
        // same service DOES reach the actor and IS counted, so the zeros are
        // not an artefact of handles bound to no recorder.
        svc.end_meeting(end_request("unknown", "mc")).await.unwrap();
        for outcome in MeetingTeardownOutcome::ALL {
            let expected = u64::from(outcome == MeetingTeardownOutcome::UnknownMeeting);
            snap.counter("mh_media_meeting_teardowns_total")
                .with_labels(&[("outcome", outcome.as_label()), ("key_custody", "operator")])
                .assert_delta(expected);
        }
    }

    /// A wedged actor yields UNAVAILABLE within the bound, never a hung RPC,
    /// and records no teardown outcome (nothing was decided). Deterministic
    /// because the actor is built and never spawned.
    #[tokio::test]
    async fn end_meeting_against_an_unreachable_actor_is_bounded_unavailable() {
        let limits = PolicyLimits {
            policy_apply_timeout_ms: 5,
            ..PolicyLimits::for_tests()
        };
        let (svc, _sm, actor) = make_service_with_unspawned_actor(limits);
        let status = svc
            .end_meeting(end_request("m-1", "mc-a"))
            .await
            .unwrap_err();
        assert_eq!(status.code(), tonic::Code::Unavailable);
        drop(actor);
    }

    // =======================================================================
    // GetMeetingRegistration: the read
    // =======================================================================

    fn registration_query(meeting_id: &str) -> Request<GetMeetingRegistrationRequest> {
        Request::new(GetMeetingRegistrationRequest {
            meeting_id: meeting_id.to_string(),
        })
    }

    /// Registered -> `true`; never registered -> `false`; after `EndMeeting`
    /// -> `false`. The read records its own request sample and NO teardown
    /// outcome, and leaves the registration with its owner.
    #[tokio::test]
    async fn get_meeting_registration_reads_the_registry_and_records_no_teardown() {
        use common::observability::testing::MetricAssertion;
        // Snapshot BEFORE building the service (see the EndMeeting tests).
        let snap = MetricAssertion::snapshot();
        let (svc, sm) = make_service();
        svc.register_meeting(owned_policy_request(
            "m-1",
            "mc-a",
            5,
            vec![egress(1, 5, 0, 6)],
        ))
        .await
        .unwrap();
        let before = sm.routing_snapshot();

        let ask = |meeting: &'static str| async {
            svc.get_meeting_registration(registration_query(meeting))
                .await
                .unwrap()
                .into_inner()
                .registered
        };
        assert!(ask("m-1").await);
        assert!(!ask("never-registered").await);
        assert!(ask("m-1").await, "asking twice changes nothing");

        for outcome in MeetingTeardownOutcome::ALL {
            snap.counter("mh_media_meeting_teardowns_total")
                .with_labels(&[("outcome", outcome.as_label()), ("key_custody", "operator")])
                .assert_delta(0);
        }
        assert!(Arc::ptr_eq(&before, &sm.routing_snapshot()), "no swap");
        assert!(!sm.is_meeting_registered("never-registered").await);

        // The owner still owns it (the read rebound nothing), and the
        // teardown counter DOES move for a real EndMeeting on this recorder.
        assert!(
            svc.end_meeting(end_request("m-1", "mc-a"))
                .await
                .unwrap()
                .into_inner()
                .acknowledged
        );
        snap.counter("mh_media_meeting_teardowns_total")
            .with_labels(&[("outcome", "released"), ("key_custody", "operator")])
            .assert_delta(1);
        assert!(!ask("m-1").await, "released");

        snap.counter("mh_grpc_requests_total")
            .with_labels(&[
                ("method", "get_meeting_registration"),
                ("status", "success"),
            ])
            .assert_delta(4);
        snap.counter("mh_grpc_requests_total")
            .with_labels(&[("method", "end_meeting"), ("status", "success")])
            .assert_delta(1);
    }

    /// A handler that cannot answer says so (`UNAVAILABLE`, bounded) — never
    /// `registered: false`, which a caller proving a meeting ended would
    /// believe. Deterministic: the actor is built and never spawned.
    #[tokio::test]
    async fn get_meeting_registration_against_an_unreachable_actor_is_bounded_unavailable() {
        use common::observability::testing::MetricAssertion;
        let snap = MetricAssertion::snapshot();
        let limits = PolicyLimits {
            policy_apply_timeout_ms: 5,
            ..PolicyLimits::for_tests()
        };
        let (svc, _sm, actor) = make_service_with_unspawned_actor(limits);
        let status = svc
            .get_meeting_registration(registration_query("m-1"))
            .await
            .unwrap_err();
        assert_eq!(status.code(), tonic::Code::Unavailable);
        snap.counter("mh_grpc_requests_total")
            .with_labels(&[("method", "get_meeting_registration"), ("status", "error")])
            .assert_delta(1);
        drop(actor);
    }

    /// The id rule the other two RPCs apply: presence and length.
    #[tokio::test]
    async fn get_meeting_registration_rejects_a_malformed_meeting_id() {
        let (svc, _sm) = make_service();
        let long = "x".repeat(MAX_ID_LENGTH + 1);
        for meeting in ["", long.as_str()] {
            assert_eq!(
                svc.get_meeting_registration(registration_query(meeting))
                    .await
                    .unwrap_err()
                    .code(),
                tonic::Code::InvalidArgument
            );
        }
    }

    // =======================================================================
    // Story 2 R-21: the registered-meeting cap
    // =======================================================================

    /// A NEW meeting past the cap is refused loudly (`RESOURCE_EXHAUSTED`),
    /// counted under exactly ONE policy outcome (`rejected_meeting_cap`) and a
    /// `register_meeting` ERROR — not the bottom `success`, and not a second
    /// outcome — and nothing is upserted.
    #[tokio::test]
    async fn a_new_meeting_past_the_cap_is_refused_and_counted_once() {
        use common::observability::testing::MetricAssertion;
        let (svc, sm) = make_service_with_limits(PolicyLimits {
            max_registered_meetings: 2,
            ..PolicyLimits::for_tests()
        });
        for meeting in ["m-1", "m-2"] {
            svc.register_meeting(owned_policy_request(meeting, "mc-a", 1, vec![]))
                .await
                .unwrap();
        }

        let snap = MetricAssertion::snapshot();
        let status = svc
            .register_meeting(owned_policy_request("m-3", "mc-a", 1, vec![]))
            .await
            .unwrap_err();

        assert_eq!(status.code(), tonic::Code::ResourceExhausted);
        assert!(!sm.is_meeting_registered("m-3").await);
        snap.counter("mh_media_policy_applies_total")
            .with_labels(&[
                ("outcome", "rejected_meeting_cap"),
                ("key_custody", "operator"),
            ])
            .assert_delta(1);
        for other in PolicyApplyOutcome::ALL {
            if other != PolicyApplyOutcome::RejectedMeetingCap {
                snap.counter("mh_media_policy_applies_total")
                    .with_labels(&[("outcome", other.as_label()), ("key_custody", "operator")])
                    .assert_delta(0);
            }
        }
        snap.counter("mh_grpc_requests_total")
            .with_labels(&[("method", "register_meeting"), ("status", "error")])
            .assert_delta(1);
        snap.counter("mh_grpc_requests_total")
            .with_labels(&[("method", "register_meeting"), ("status", "success")])
            .assert_delta(0);
    }

    /// At the cap, a re-registration of an ALREADY-HELD meeting is admitted:
    /// refusing it would stop a full handler taking policy for meetings it is
    /// already serving. And a release frees a slot.
    #[tokio::test]
    async fn at_the_cap_held_meetings_still_reassert_and_release_frees_a_slot() {
        let (svc, _sm) = make_service_with_limits(PolicyLimits {
            max_registered_meetings: 1,
            ..PolicyLimits::for_tests()
        });
        svc.register_meeting(owned_policy_request(
            "m-1",
            "mc-a",
            1,
            vec![egress(1, 5, 0, 6)],
        ))
        .await
        .unwrap();

        let reassert = svc
            .register_meeting(owned_policy_request(
                "m-1",
                "mc-a",
                2,
                vec![egress(1, 5, 0, 6)],
            ))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(reassert.applied_generation, 2);

        assert_eq!(
            svc.register_meeting(owned_policy_request("m-2", "mc-a", 1, vec![]))
                .await
                .unwrap_err()
                .code(),
            tonic::Code::ResourceExhausted
        );
        svc.end_meeting(end_request("m-1", "mc-a")).await.unwrap();
        assert!(svc
            .register_meeting(owned_policy_request("m-2", "mc-a", 1, vec![]))
            .await
            .is_ok());
    }

    // =======================================================================
    // ADR-0036 §10 Tier-1b control-plane gates
    // =======================================================================

    /// **The negative half of the cadence-convergence gate** — §10's "one gate
    /// in the set that catches a false green": inject an apply failure and
    /// assert the acknowledgement does not advance.
    ///
    /// Driven by the aggregate egress-edge bound: a static integer threshold
    /// with a live actor over the full handler path, so there is no clock, no
    /// timer and no race.
    ///
    /// **Also a deliberately-labelled BACKSTOP test for that bound.** Since
    /// story 2 task 8 the stream-ceiling admission check runs first and config
    /// load refuses a ceiling above the edge bound, so in production this branch
    /// is unreachable. This service is built with a never-binding admission
    /// (ceiling far ABOVE the edge bound of 2) — a state `from_vars` refuses —
    /// precisely so the defense-in-depth branch stays exercised. Do not
    /// "retarget" it onto the ceiling; the ceiling has its own tests. Asserted on the acknowledged generation **in the
    /// response** rather than on MH internals, so it survives refactoring.
    #[tokio::test]
    async fn apply_failure_does_not_advance_the_acknowledged_generation() {
        let limits = PolicyLimits {
            max_total_egress_edges: 2,
            ..PolicyLimits::for_tests()
        };
        let (svc, sm) = make_service_with_limits(limits);

        // Generation 5 installs and is acknowledged.
        let ok = svc
            .register_meeting(make_policy_request(
                "m-1",
                5,
                vec![egress(1, 5, 0, 5), egress(2, 6, 0, 6)],
            ))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(ok.applied_generation, 5);
        let snapshot_before = sm.routing_snapshot();

        // Generation 6 exceeds the aggregate bound, so nothing installs.
        let failed = svc
            .register_meeting(make_policy_request(
                "m-1",
                6,
                vec![egress(1, 5, 0, 5), egress(2, 6, 0, 6), egress(3, 7, 0, 7)],
            ))
            .await
            .unwrap()
            .into_inner();

        // The whole point: the echo must NOT advance to 6.
        assert_eq!(
            failed.applied_generation, 5,
            "a failed apply must report the generation the live forward path still reflects; \
             advancing here is the partial-blackhole-reporting-healthy bug the field exists to \
             catch"
        );
        assert!(failed.accepted, "the registration was received and parsed");
        assert!(
            Arc::ptr_eq(&snapshot_before, &sm.routing_snapshot()),
            "a failed apply must leave the live snapshot untouched — no partial install"
        );
    }

    /// Mailbox-full and apply-timeout are deterministic because **nothing
    /// exists that could drain the mailbox or answer the reply** — not because
    /// the test out-raced a live consumer.
    ///
    /// The actor is built and deliberately never spawned. With a live actor
    /// these two paths are unreachable in either direction: under paused time
    /// the runtime never goes idle while the actor has queued work, so the
    /// clock never auto-advances and the reply always wins; and advancing the
    /// clock manually just races the actor. A gate that depends on winning a
    /// race is a flake, so the consumer is removed instead.
    #[tokio::test]
    async fn apply_failure_is_reachable_when_the_config_mailbox_cannot_drain() {
        use crate::session::CONFIG_APPLY_CHANNEL_BUFFER;

        let (_svc, sm, actor) = make_service_with_unspawned_actor(PolicyLimits::for_tests());
        let limits = PolicyLimits::for_tests();
        let timeout = Duration::from_millis(5);

        // The first send occupies a slot permanently — no consumer exists to
        // free one — so it necessarily times out rather than replying.
        let first = sm
            .apply_policy(
                policy_for("m-fill", 1, vec![egress(1, 5, 0, 5)]),
                limits.max_total_egress_edges,
                timeout,
            )
            .await;
        assert_eq!(
            first,
            ApplyOutcome::Failed(ApplyFailure::Timeout),
            "with no actor to answer, the bounded await must elapse rather than hang"
        );

        // Fill the remaining capacity, then one more: that one cannot be
        // enqueued at all.
        for generation in 2..=u64::try_from(CONFIG_APPLY_CHANNEL_BUFFER).unwrap() {
            let _ = sm
                .apply_policy(
                    policy_for("m-fill", generation, vec![egress(1, 5, 0, 5)]),
                    limits.max_total_egress_edges,
                    timeout,
                )
                .await;
        }
        let overflow = sm
            .apply_policy(
                policy_for("m-fill", 999, vec![egress(1, 5, 0, 5)]),
                limits.max_total_egress_edges,
                timeout,
            )
            .await;
        assert_eq!(
            overflow,
            ApplyOutcome::Failed(ApplyFailure::MailboxFull),
            "a saturated config-apply mailbox must fail fast, never block the handler"
        );

        // Nothing was installed on any of those paths. Read off the snapshot,
        // which is lock-free and needs no actor — the same property that lets
        // the RPC answer truthfully while the actor is wedged.
        assert_eq!(
            sm.routing_snapshot()
                .generation_for(&MeetingKey::new("m-fill")),
            0,
            "nothing was ever installed, so 'nothing applied' is the truth"
        );

        // ADR-0036 §8's separation requirement, asserted rather than assumed:
        // the config-apply mailbox is saturated and the connection-lifecycle
        // mailbox is at FULL headroom. A single shared mailbox would show both
        // at zero, and connection handling would be starved by a policy tick.
        assert_eq!(
            sm.config_apply_capacity(),
            0,
            "config-apply mailbox is full"
        );
        assert_eq!(
            sm.lifecycle_capacity(),
            crate::session::SESSION_CHANNEL_BUFFER,
            "a saturated config-apply mailbox must not consume lifecycle capacity"
        );
        drop(actor);
    }

    /// Generation monotonicity — a stale lower generation is ignored.
    #[tokio::test]
    async fn stale_lower_generation_is_ignored_and_does_not_roll_policy_back() {
        let (svc, sm) = make_service();

        svc.register_meeting(make_policy_request("m-1", 9, vec![egress(1, 5, 0, 5)]))
            .await
            .unwrap();
        let snapshot_before = sm.routing_snapshot();

        let resp = svc
            .register_meeting(make_policy_request(
                "m-1",
                4,
                vec![egress(1, 6, 1, 6), egress(2, 7, 2, 7)],
            ))
            .await
            .unwrap()
            .into_inner();

        assert_eq!(
            resp.applied_generation, 9,
            "reordered or retried delivery must not roll policy back"
        );
        assert!(
            Arc::ptr_eq(&snapshot_before, &sm.routing_snapshot()),
            "a stale generation must not swap the snapshot"
        );
    }

    /// Re-assert idempotency — an identical re-assert is a **true data-plane
    /// no-op**: no snapshot swap and no connection churn.
    ///
    /// Without this, §8's <=10 s cadence produces churn at exactly the cadence
    /// interval — periodic media glitches wearing a configuration disguise.
    #[tokio::test]
    async fn identical_reassert_is_a_true_data_plane_no_op() {
        let (svc, sm) = make_service();

        let streams = vec![egress(1, 5, 0, 5)];
        svc.register_meeting(make_policy_request("m-1", 3, streams.clone()))
            .await
            .unwrap();
        assert_eq!(
            sm.admit_connection(
                "m-1",
                ConnectionEntry {
                    connection_id: "conn-1".to_string(),
                    participant_id: "user-1".to_string(),
                    connected_at: Instant::now(),
                    close: tokio_util::sync::CancellationToken::new(),
                    is_bound: false,
                },
                MediaDialKey::from_wire(&mh_test_utils::media_dial::meeting_public_key()).unwrap(),
                2,
            )
            .await,
            AdmitOutcome::Admitted
        );

        let snapshot_before = sm.routing_snapshot();
        let connections_before = sm.active_connection_count().await;

        let resp = svc
            .register_meeting(make_policy_request("m-1", 3, streams))
            .await
            .unwrap()
            .into_inner();

        assert_eq!(resp.applied_generation, 3);
        assert!(
            Arc::ptr_eq(&snapshot_before, &sm.routing_snapshot()),
            "an identical re-assert must not swap the snapshot"
        );
        assert_eq!(
            sm.active_connection_count().await,
            connections_before,
            "an identical re-assert must not churn connections"
        );
    }

    /// **The contract-violation detector's positive case.** ADR-0036 §8
    /// guarantees an unchanged `policy_generation` means unchanged policy, and
    /// nothing on MH's side can enforce that on MC — so MH honours the
    /// generation (no swap) and logs loudly. Both halves matter and only the
    /// no-swap half is machine-checkable here.
    ///
    /// Without this, the differing-content sub-path of the `==` arm has zero
    /// coverage: `identical_reassert_is_a_true_data_plane_no_op` only ever
    /// takes the identical branch, so a broken `edges()` comparison or a
    /// broken `routes_for` lookup would make the detector silently never fire,
    /// and an implementation that *swapped* on difference — which is the
    /// intuitive thing to write, and which would churn the data plane at the
    /// cadence interval — would also pass every other test in this file.
    #[tokio::test]
    async fn reassert_at_an_equal_generation_with_different_content_does_not_swap() {
        let (svc, sm) = make_service();

        svc.register_meeting(make_policy_request("m-1", 3, vec![egress(1, 5, 0, 5)]))
            .await
            .unwrap();

        let snapshot_before = sm.routing_snapshot();
        let meeting = MeetingKey::new("m-1");
        assert_eq!(
            snapshot_before.routes_for(&meeting).map(|r| r.edge_count()),
            Some(1)
        );

        // Same generation, genuinely different policy.
        let resp = svc
            .register_meeting(make_policy_request(
                "m-1",
                3,
                vec![egress(1, 5, 0, 5), egress(2, 6, 0, 6)],
            ))
            .await
            .unwrap()
            .into_inner();

        let snapshot_after = sm.routing_snapshot();
        assert!(
            Arc::ptr_eq(&snapshot_before, &snapshot_after),
            "an equal-generation re-assert must not swap even when content differs"
        );
        assert_eq!(
            resp.applied_generation, 3,
            "the echo reports the live generation, which is unchanged"
        );
        assert_eq!(
            snapshot_after.routes_for(&meeting).map(|r| r.edge_count()),
            Some(1),
            "the INSTALLED policy is still the first one; the second was not applied"
        );
    }

    /// The same case one field over: an equal-generation re-assert that
    /// changes a declared source stream (story 3).
    ///
    /// This is the one path on which the §8 two-ends-must-agree WARN can fire,
    /// and it is the reason that WARN is gated on `Applied`. The
    /// machine-checkable half is the echo: `applied_source_streams` must
    /// report what MH has INSTALLED, never what the request declared. Echoing
    /// the request would make MC's comparison agree with itself and the
    /// divergence undetectable at both ends simultaneously.
    #[tokio::test]
    async fn reassert_at_an_equal_generation_echoes_the_installed_source_streams() {
        let (svc, sm) = make_service();
        svc.register_meeting(Request::new(mixed_request("m-1", 3)))
            .await
            .unwrap();
        let snapshot_before = sm.routing_snapshot();

        let mut changed = mixed_request("m-1", 3);
        changed.source_streams[1].transport_mode = TransportMode::Datagram as i32;
        changed.egress_streams.truncate(1);
        let resp = svc
            .register_meeting(Request::new(changed))
            .await
            .unwrap()
            .into_inner();

        assert_eq!(
            echo_set(&resp.applied_source_streams),
            echo_set(&mixed_request_echo()),
            "the echo must report the INSTALLED streams, never the requested ones"
        );
        assert_eq!(resp.applied_generation, 3);
        assert!(
            Arc::ptr_eq(&snapshot_before, &sm.routing_snapshot()),
            "a declaration change at an unchanged generation must not swap"
        );
    }

    /// The re-assert double-count guard: an identical re-assert at the
    /// aggregate bound must not trip it.
    ///
    /// A check written as `total + new > bound` instead of
    /// `total - own_current + new > bound` passes every single-meeting test
    /// that registers once, then turns §8's own cadence into a rotating apply
    /// failure once the handler is half full.
    ///
    /// Backstop test for the edge bound (see
    /// `apply_failure_does_not_advance_the_acknowledged_generation`); the
    /// stream-ceiling twin of this property is
    /// `reassert_at_the_stream_ceiling_is_admitted_not_double_counted`.
    #[tokio::test]
    async fn reassert_at_the_aggregate_bound_does_not_double_count_itself() {
        let limits = PolicyLimits {
            max_total_egress_edges: 2,
            ..PolicyLimits::for_tests()
        };
        let (svc, _sm) = make_service_with_limits(limits);
        let streams = vec![egress(1, 5, 0, 5), egress(2, 6, 0, 6)];

        svc.register_meeting(make_policy_request("m-1", 1, streams.clone()))
            .await
            .unwrap();

        // Same edges, higher generation: projects to 2, not 4.
        let resp = svc
            .register_meeting(make_policy_request("m-1", 2, streams))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(
            resp.applied_generation, 2,
            "a re-assert at the bound must not count its own edges twice"
        );
    }

    fn make_service_with_ceiling(stream_ceiling: usize) -> (MhMediaService, SessionManagerHandle) {
        let sm = SessionManagerHandle::new_for_tests(crate::session::StreamAdmission {
            stream_ceiling,
            rejection_ratio_threshold: 0.05,
        });
        let svc = MhMediaService::new(
            sm.clone(),
            TEST_HANDLER_ID.to_string(),
            PolicyLimits::for_tests(),
        )
        .with_loopback_peer_endpoints(common::tls::LoopbackPeers::Allowed);
        (svc, sm)
    }

    /// Stream admission (story 2 R-19): a registration that would take the
    /// handler's installed egress streams above its ceiling is refused whole,
    /// the echo does not advance, and the outcome is the capacity refusal —
    /// NOT `apply_failed`, which the deploy bake gate treats as a fault.
    #[tokio::test]
    async fn over_ceiling_is_refused_whole_and_the_echo_does_not_advance() {
        use common::observability::testing::MetricAssertion;
        let (svc, sm) = make_service_with_ceiling(2);
        let ok = svc
            .register_meeting(make_policy_request(
                "m-1",
                5,
                vec![egress(1, 5, 0, 6), egress(2, 6, 0, 5)],
            ))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(ok.applied_generation, 5);
        let before = sm.routing_snapshot();

        let snap = MetricAssertion::snapshot();
        let refused = svc
            .register_meeting(make_policy_request("m-2", 1, vec![egress(1, 7, 0, 8)]))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(refused.applied_generation, 0, "nothing installed for m-2");
        assert!(refused.accepted, "the registration itself is accepted");
        assert!(
            Arc::ptr_eq(&before, &sm.routing_snapshot()),
            "no snapshot swap: all-or-none"
        );
        snap.counter("mh_media_policy_applies_total")
            .with_labels(&[
                ("outcome", "rejected_stream_ceiling"),
                ("key_custody", "operator"),
            ])
            .assert_delta(1);
        snap.counter("mh_media_policy_applies_total")
            .with_labels(&[("outcome", "apply_failed"), ("key_custody", "operator")])
            .assert_delta(0);
    }

    /// A re-assert at the ceiling projects its own streams once, not twice,
    /// so a full handler keeps accepting its own meetings' re-asserts.
    #[tokio::test]
    async fn reassert_at_the_stream_ceiling_is_admitted_not_double_counted() {
        let (svc, _sm) = make_service_with_ceiling(2);
        let streams = vec![egress(1, 5, 0, 6), egress(2, 6, 0, 5)];
        svc.register_meeting(make_policy_request("m-1", 1, streams.clone()))
            .await
            .unwrap();
        let resp = svc
            .register_meeting(make_policy_request("m-1", 2, streams))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(resp.applied_generation, 2);
    }

    /// A source that resolves to no connection still advances the echo.
    ///
    /// `internal.proto`: "A PENDING SOURCE DOES NOT HOLD BACK
    /// `applied_generation`, AND MUST NOT." The two are different instruments —
    /// `applied_generation` is per-snapshot ("is this policy installed?"), slot
    /// state is per-edge ("is this edge carrying media?"). Named explicitly so
    /// a later refactor that adds sender→connection binding cannot silently
    /// start gating the echo on connectivity.
    #[tokio::test]
    async fn a_source_with_no_connection_still_advances_applied_generation() {
        let (svc, _sm) = make_service();
        let resp = svc
            .register_meeting(make_policy_request("m-1", 4, vec![egress(1, 5, 0, 5)]))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(resp.applied_generation, 4);
    }

    // =======================================================================
    // Generation 0 — the ordering constraint
    // =======================================================================

    /// Generation 0 must NOT be rejected in this story: MC does not emit >= 1
    /// until story task 13, so rejecting now blackholes every meeting for the
    /// whole window.
    #[tokio::test]
    async fn generation_zero_is_accepted_and_installs_nothing() {
        let (svc, sm) = make_service();
        let snapshot_before = sm.routing_snapshot();

        let resp = svc
            .register_meeting(make_register_request(
                "m-1",
                "mc-1",
                "https://10.0.0.1:50052",
            ))
            .await
            .unwrap()
            .into_inner();

        assert!(
            resp.accepted,
            "generation 0 must not be rejected before task 13"
        );
        assert_eq!(resp.applied_generation, 0, "nothing applied is the truth");
        assert_eq!(resp.applied_source_streams.len(), 0);
        assert!(
            Arc::ptr_eq(&snapshot_before, &sm.routing_snapshot()),
            "generation 0 must install nothing"
        );
        assert!(
            sm.is_meeting_registered("m-1").await,
            "the registration itself is still accepted (record and key upserted)"
        );
    }

    /// **The rollback case.** A meeting already at generation N that receives a
    /// `policy_generation: 0` re-assert — what a rolled-back MC sends — must
    /// report N, not 0.
    ///
    /// The status ("what did I do with this request") and the echo ("what is
    /// live") come from different sources, and this is the only input that
    /// distinguishes a correct implementation from one that couples them: for
    /// the whole pre-task-13 window nothing has ever been applied, so the echo
    /// is legitimately 0 and a coupled implementation passes every test anyone
    /// would naturally write.
    #[tokio::test]
    async fn generation_zero_reassert_still_reports_the_installed_generation() {
        let (svc, _sm) = make_service();

        svc.register_meeting(make_policy_request("m-1", 6, vec![egress(1, 5, 0, 5)]))
            .await
            .unwrap();

        let resp = svc
            .register_meeting(make_policy_request("m-1", 0, vec![]))
            .await
            .unwrap()
            .into_inner();

        assert_eq!(
            resp.applied_generation, 6,
            "a rolled-back MC sending generation 0 must not make MH claim nothing is live; \
             reporting 0 here manufactures a false divergence alarm"
        );
        assert_eq!(
            resp.applied_source_streams.len(),
            1,
            "the echo reports the streams MH applied, which are still generation 6's"
        );
    }

    // =======================================================================
    // Structural rejects — whole registration, no state mutation
    // =======================================================================

    /// A POLICY reject (story 4 MH-2 reorder, `internal.proto`
    /// `RegisterMeetingRequest` header): `INVALID_ARGUMENT`, the live snapshot
    /// untouched — but the RECORD is upserted (`mc_id` and endpoint rebound),
    /// so its heartbeats report the refusal. Distinguishing arm: a RECORD
    /// reject (heartbeat interval 0) from the same new MC upserts nothing.
    #[tokio::test]
    async fn a_policy_reject_upserts_the_record_and_a_record_reject_does_not() {
        let (svc, sm) = make_service();

        svc.register_meeting(make_policy_request("m-1", 2, vec![egress(1, 5, 0, 5)]))
            .await
            .unwrap();
        let snapshot_before = sm.routing_snapshot();

        // RECORD reject from a new MC: nothing recorded.
        let mut record_bad = make_register_request("m-1", "mc-new", "https://10.0.0.13:50052");
        record_bad.get_mut().heartbeat_interval_ms = 0;
        let err = svc.register_meeting(record_bad).await.unwrap_err();
        assert_eq!(err.code(), tonic::Code::InvalidArgument);
        assert_eq!(
            sm.get_mc_endpoint("m-1").await.unwrap(),
            mh_test_utils::media_policy::TEST_MC_ENDPOINT,
            "a record reject must not upsert"
        );

        // POLICY reject (duplicate egress_stream_id) from the new MC.
        let mut policy_bad =
            register_request("m-1", 3, vec![egress(1, 5, 0, 5), egress(1, 6, 1, 6)]);
        policy_bad.mc_id = "mc-new".to_string();
        policy_bad.mc_grpc_endpoint = "https://10.0.0.13:50052".to_string();
        let err = svc
            .register_meeting(Request::new(policy_bad))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::InvalidArgument);

        assert!(
            Arc::ptr_eq(&snapshot_before, &sm.routing_snapshot()),
            "a policy reject must not touch the live snapshot"
        );
        assert_eq!(
            sm.get_mc_endpoint("m-1").await.unwrap(),
            "https://10.0.0.13:50052",
            "a policy reject still upserts the record"
        );
        // `mc_id` was rebound: the OLD owner can no longer release; the new can.
        assert_eq!(
            svc.end_meeting(end_request("m-1", mh_test_utils::media_policy::TEST_MC_ID))
                .await
                .unwrap_err()
                .code(),
            tonic::Code::FailedPrecondition
        );
        assert!(
            svc.end_meeting(end_request("m-1", "mc-new"))
                .await
                .unwrap()
                .into_inner()
                .acknowledged
        );
    }

    #[tokio::test]
    async fn structural_rejects_cover_every_tier_a_check() {
        let (svc, _sm) = make_service();

        // duplicate (sender, slot)
        assert_eq!(
            svc.register_meeting(make_policy_request(
                "m",
                1,
                vec![egress(1, 5, 3, 5), egress(2, 5, 3, 6)]
            ))
            .await
            .unwrap_err()
            .code(),
            tonic::Code::InvalidArgument
        );

        // sender_id 0
        assert_eq!(
            svc.register_meeting(make_policy_request("m", 1, vec![egress(1, 0, 0, 5)]))
                .await
                .unwrap_err()
                .code(),
            tonic::Code::InvalidArgument
        );

        // slot_id out of 16-bit range
        assert_eq!(
            svc.register_meeting(make_policy_request("m", 1, vec![egress(1, 5, 65_536, 5)]))
                .await
                .unwrap_err()
                .code(),
            tonic::Code::InvalidArgument
        );

        // stream_number out of 8-bit range
        let mut wide_stream = egress(1, 5, 0, 5);
        wide_stream.candidate_sources[0].stream_number = 256;
        assert_eq!(
            svc.register_meeting(make_policy_request("m", 1, vec![wide_stream]))
                .await
                .unwrap_err()
                .code(),
            tonic::Code::InvalidArgument
        );

        // missing subscriber
        let mut no_sub = egress(1, 5, 0, 5);
        no_sub.subscriber = None;
        assert_eq!(
            svc.register_meeting(make_policy_request("m", 1, vec![no_sub]))
                .await
                .unwrap_err()
                .code(),
            tonic::Code::InvalidArgument
        );
    }

    #[tokio::test]
    async fn per_meeting_and_per_egress_count_bounds_reject() {
        let (svc, _sm) = make_service_with_limits(PolicyLimits {
            max_egress_streams_per_meeting: 1,
            ..PolicyLimits::for_tests()
        });
        assert_eq!(
            svc.register_meeting(make_policy_request(
                "m",
                1,
                vec![egress(1, 5, 0, 5), egress(2, 6, 1, 6)]
            ))
            .await
            .unwrap_err()
            .code(),
            tonic::Code::InvalidArgument
        );

        let (svc, _sm) = make_service_with_limits(PolicyLimits {
            max_candidate_sources_per_egress: 1,
            ..PolicyLimits::for_tests()
        });
        let mut stream = egress(1, 5, 0, 5);
        stream.candidate_sources.push(CandidateSource {
            sender_id: 6,
            stream_number: 1,
        });
        assert_eq!(
            svc.register_meeting(make_policy_request("m", 1, vec![stream]))
                .await
                .unwrap_err()
                .code(),
            tonic::Code::InvalidArgument
        );
    }

    // =======================================================================
    // Transport mode and the per-stream echo (story 3 R-20)
    // =======================================================================

    /// Publisher 5 declares audio (0, DATAGRAM) and video (1,
    /// `STREAM_PER_GROUP`); subscriber 6 watches both.
    fn mixed_request(meeting: &str, generation: u64) -> RegisterMeetingRequest {
        use mh_test_utils::media_policy::{egress_from, register_request_declared, source_stream};
        use proto_gen::dark_tower::internal::v1::SourceDisposition;
        register_request_declared(
            meeting,
            generation,
            vec![egress_from(1, 6, 0, 5, 0), egress_from(2, 6, 4, 5, 1)],
            vec![
                source_stream(5, 0, TransportMode::Datagram, SourceDisposition::Forward),
                source_stream(
                    5,
                    1,
                    TransportMode::StreamPerGroup,
                    SourceDisposition::Paused,
                ),
            ],
        )
    }

    fn mixed_request_echo() -> Vec<proto_gen::dark_tower::internal::v1::SourceStreamEcho> {
        use proto_gen::dark_tower::internal::v1::SourceStreamEcho;
        vec![
            SourceStreamEcho {
                sender_id: 5,
                stream_number: 0,
                transport_mode: TransportMode::Datagram as i32,
            },
            SourceStreamEcho {
                sender_id: 5,
                stream_number: 1,
                transport_mode: TransportMode::StreamPerGroup as i32,
            },
        ]
    }

    /// A mixed-mode registration applies and echoes every applied source
    /// stream.
    #[tokio::test]
    async fn a_mixed_mode_registration_applies_and_echoes_every_source_stream() {
        let (svc, _sm) = make_service();
        let resp = svc
            .register_meeting(Request::new(mixed_request("m", 1)))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(resp.applied_generation, 1);
        assert_eq!(resp.applied_source_streams, mixed_request_echo());
    }

    /// The echo is the APPLIED snapshot's: a rejected or generation-0 re-push
    /// after a good apply leaves the echo at the PRIOR set (the
    /// applied-not-received pin for the new field).
    #[tokio::test]
    async fn the_echo_stays_the_prior_applied_set_across_a_rejected_or_gen0_push() {
        let (svc, _sm) = make_service();
        svc.register_meeting(Request::new(mixed_request("m", 1)))
            .await
            .unwrap();

        let mut bad = mixed_request("m", 2);
        bad.source_streams.remove(1); // video candidate now undeclared
        let err = svc.register_meeting(Request::new(bad)).await.unwrap_err();
        assert_eq!(err.code(), tonic::Code::InvalidArgument);

        let mut gen0 = mixed_request("m", 0);
        gen0.source_streams.truncate(1);
        gen0.egress_streams.truncate(1);
        let resp = svc
            .register_meeting(Request::new(gen0))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(resp.applied_generation, 1);
        assert_eq!(resp.applied_source_streams, mixed_request_echo());
    }

    /// Each apply-time reject counts its own outcome token once, every other
    /// outcome zero, and leaves the prior policy live.
    #[tokio::test]
    #[expect(
        clippy::too_many_lines,
        reason = "one table of every reject, deliberately in one place"
    )]
    async fn each_reject_counts_its_token_and_leaves_the_prior_policy_live() {
        use common::observability::testing::MetricAssertion;
        use mh_test_utils::media_policy::source_stream;
        use proto_gen::dark_tower::internal::v1::SourceDisposition;

        let (svc, sm) = make_service_with_limits(PolicyLimits {
            max_source_streams_per_meeting: 3,
            ..PolicyLimits::for_tests()
        });
        svc.register_meeting(Request::new(mixed_request("m", 1)))
            .await
            .unwrap();

        let cases: Vec<(&str, RegisterMeetingRequest, PolicyApplyOutcome)> = vec![
            (
                "duplicate (sender, stream)",
                {
                    let mut r = mixed_request("m", 2);
                    r.source_streams.push(source_stream(
                        5,
                        0,
                        TransportMode::Datagram,
                        SourceDisposition::Paused,
                    ));
                    r
                },
                PolicyApplyOutcome::RejectedInvalid,
            ),
            (
                "UNSPECIFIED disposition",
                {
                    let mut r = mixed_request("m", 2);
                    r.source_streams[0].disposition = SourceDisposition::Unspecified as i32;
                    r
                },
                PolicyApplyOutcome::RejectedInvalid,
            ),
            (
                "UNSPECIFIED transport",
                {
                    let mut r = mixed_request("m", 2);
                    r.source_streams[0].transport_mode = TransportMode::Unspecified as i32;
                    r
                },
                PolicyApplyOutcome::RejectedInvalid,
            ),
            (
                "over MH_MAX_SOURCE_STREAMS_PER_MEETING",
                {
                    let mut r = mixed_request("m", 2);
                    for stream in 2..=3 {
                        r.source_streams.push(source_stream(
                            7,
                            stream,
                            TransportMode::Datagram,
                            SourceDisposition::Forward,
                        ));
                    }
                    r
                },
                PolicyApplyOutcome::RejectedInvalid,
            ),
            (
                "undeclared candidate",
                {
                    let mut r = mixed_request("m", 2);
                    r.source_streams.remove(1);
                    r
                },
                PolicyApplyOutcome::RejectedTransportInconsistent,
            ),
            (
                "mixed-transport candidates on one egress",
                {
                    let mut r = mixed_request("m", 2);
                    r.egress_streams[0].candidate_sources.push(CandidateSource {
                        sender_id: 5,
                        stream_number: 1,
                    });
                    r
                },
                PolicyApplyOutcome::RejectedTransportInconsistent,
            ),
            // THE MC-B PIN: egresses present, `source_streams` absent (proto3:
            // absent and empty are one encoding). No fallback reading exists,
            // so every candidate is undeclared -> the generic rule, no new
            // token. The loop below asserts the gRPC error, exactly +1 on
            // `rejected_transport_inconsistent` (0 on every other outcome),
            // and the prior generation + echo still live.
            (
                "egress present, source_streams absent",
                {
                    let mut r = mixed_request("m", 2);
                    r.source_streams.clear();
                    r
                },
                PolicyApplyOutcome::RejectedTransportInconsistent,
            ),
        ];

        for (name, request, token) in cases {
            let snap = MetricAssertion::snapshot();
            let err = svc
                .register_meeting(Request::new(request))
                .await
                .unwrap_err();
            assert_eq!(err.code(), tonic::Code::InvalidArgument, "{name}");
            for outcome in PolicyApplyOutcome::ALL {
                snap.counter("mh_media_policy_applies_total")
                    .with_labels(&[("outcome", outcome.as_label()), ("key_custody", "operator")])
                    .assert_delta(u64::from(outcome == token));
            }
            // The prior policy is still live: generation 1 and its echo.
            let live = sm.routing_snapshot();
            let meeting = MeetingKey::new("m");
            assert_eq!(live.generation_for(&meeting), 1, "{name}");
            assert_eq!(
                live.applied_source_streams_for(&meeting),
                mixed_request_echo(),
                "{name}"
            );
        }
    }

    /// Boundary positive controls for the MC-B pin above: what rejects is an
    /// UNDECLARED CANDIDATE, not an empty `source_streams`. With none declared,
    /// an empty registration (the env-test probe shape) and an egress with zero
    /// candidates (a legal edge that forwards nothing) both apply.
    #[tokio::test]
    async fn empty_source_streams_without_candidates_still_applies() {
        let (svc, sm) = make_service();
        let resp = svc
            .register_meeting(make_policy_request("probe", 1, vec![]))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(resp.applied_generation, 1, "the empty registration applies");
        assert_eq!(resp.applied_source_streams.len(), 0);

        let mut stream = egress(1, 6, 0, 5);
        stream.candidate_sources.clear();
        let request = register_request("edge-only", 1, vec![stream]);
        assert_eq!(request.source_streams.len(), 0, "control: nothing declared");
        let resp = svc
            .register_meeting(Request::new(request))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(resp.applied_generation, 1, "a no-candidate egress applies");
        assert_eq!(sm.routing_snapshot().total_edges(), 1);
    }

    // =======================================================================
    // Response identity fields
    // =======================================================================

    #[tokio::test]
    async fn handler_id_is_reported_and_is_not_invented() {
        let (svc, _sm) = make_service();
        let resp = svc
            .register_meeting(make_register_request(
                "m-1",
                "mc-1",
                "https://10.0.0.1:50052",
            ))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(resp.handler_id, TEST_HANDLER_ID);
    }

    // =======================================================================
    // Pre-boundary scalar validation (unchanged behaviour)
    // =======================================================================

    #[tokio::test]
    async fn test_register_meeting_valid_request_stores_registration() {
        let (svc, sm) = make_service();

        let resp = svc
            .register_meeting(make_register_request(
                "meeting-1",
                "mc-1",
                "https://10.0.0.1:50052",
            ))
            .await
            .unwrap();

        assert!(resp.into_inner().accepted);
        assert!(sm.is_meeting_registered("meeting-1").await);
        assert_eq!(
            sm.get_mc_endpoint("meeting-1").await.unwrap(),
            "https://10.0.0.1:50052"
        );
    }

    #[tokio::test]
    async fn test_register_meeting_empty_meeting_id_rejected() {
        let (svc, _sm) = make_service();
        let err = svc
            .register_meeting(make_register_request("", "mc-1", "https://10.0.0.1:50052"))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::InvalidArgument);
        assert!(err.message().contains("meeting_id"));
    }

    #[tokio::test]
    async fn test_register_meeting_empty_mc_id_rejected() {
        let (svc, _sm) = make_service();
        let err = svc
            .register_meeting(make_register_request(
                "meeting-1",
                "",
                "https://10.0.0.1:50052",
            ))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::InvalidArgument);
        assert!(err.message().contains("mc_id"));
    }

    #[tokio::test]
    async fn test_register_meeting_empty_endpoint_rejected() {
        let (svc, _sm) = make_service();
        let err = svc
            .register_meeting(make_register_request("meeting-1", "mc-1", ""))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::InvalidArgument);
        assert!(err.message().contains("mc_grpc_endpoint"));
    }

    /// ADR-0041 §4: the MC endpoint is TLS-only. Every plaintext scheme —
    /// including the two this field used to accept — is refused, naming the field.
    #[tokio::test]
    async fn test_register_meeting_plaintext_endpoint_schemes_rejected() {
        let (svc, _sm) = make_service();
        for endpoint in [
            "http://mc:50052",
            "grpc://mc:50052",
            "ftp://mc:50052",
            "mc:50052",
        ] {
            let err = svc
                .register_meeting(make_register_request("meeting-1", "mc-1", endpoint))
                .await
                .unwrap_err();
            assert_eq!(err.code(), tonic::Code::InvalidArgument, "{endpoint}");
            assert!(
                err.message()
                    .starts_with("mc_grpc_endpoint must be an https:// URL"),
                "{endpoint}: {}",
                err.message()
            );
        }
    }

    #[tokio::test]
    async fn test_register_meeting_accepts_an_https_endpoint() {
        let (svc, _sm) = make_service();
        assert!(svc
            .register_meeting(make_register_request(
                "m-1",
                "mc-1",
                "https://10.0.0.7:50052"
            ))
            .await
            .is_ok());
    }

    #[tokio::test]
    async fn test_register_meeting_id_too_long_rejected() {
        let (svc, _sm) = make_service();
        let long_id = "x".repeat(MAX_ID_LENGTH + 1);
        let err = svc
            .register_meeting(make_register_request(
                &long_id,
                "mc-1",
                "https://10.0.0.1:50052",
            ))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::InvalidArgument);
        assert!(err.message().contains("meeting_id"));
    }

    #[tokio::test]
    async fn test_register_meeting_mc_id_too_long_rejected() {
        let (svc, _sm) = make_service();
        let long_id = "x".repeat(MAX_ID_LENGTH + 1);
        let err = svc
            .register_meeting(make_register_request(
                "meeting-1",
                &long_id,
                "https://10.0.0.1:50052",
            ))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::InvalidArgument);
        assert!(err.message().contains("mc_id"));
    }

    #[tokio::test]
    async fn test_register_meeting_endpoint_too_long_rejected() {
        let (svc, _sm) = make_service();
        let long_endpoint = format!("https://{}", "x".repeat(MAX_ENDPOINT_LENGTH));
        let err = svc
            .register_meeting(make_register_request("meeting-1", "mc-1", &long_endpoint))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::InvalidArgument);
        assert!(err.message().contains("mc_grpc_endpoint"));
    }

    /// `media_dial_public_key` is a RECORD field: exactly 32 bytes or the whole
    /// request is refused `INVALID_ARGUMENT` before the upsert (nothing
    /// recorded, the prior key stays); 32 is accepted and installed.
    #[tokio::test]
    async fn the_media_dial_key_is_exactly_32_bytes_or_nothing_is_recorded() {
        let (svc, sm) = make_service();
        for len in [0_usize, 31, 33] {
            let mut req =
                make_register_request("meeting-1", "mc-1", "https://10.0.0.1:50052").into_inner();
            req.media_dial_public_key = vec![7; len];
            let err = svc.register_meeting(Request::new(req)).await.unwrap_err();
            assert_eq!(err.code(), tonic::Code::InvalidArgument, "{len} bytes");
            assert!(
                err.message().contains("media_dial_public_key"),
                "{len} bytes"
            );
            assert!(
                !sm.is_meeting_registered("meeting-1").await,
                "{len} bytes: nothing recorded"
            );
        }
        let mut req =
            make_register_request("meeting-1", "mc-1", "https://10.0.0.1:50052").into_inner();
        req.media_dial_public_key = vec![7; 32];
        svc.register_meeting(Request::new(req)).await.unwrap();
        assert_eq!(
            sm.media_dial_key("meeting-1").await,
            MediaDialKey::from_wire(&[7; 32])
        );

        // A later record reject leaves the installed key in force.
        let mut bad =
            make_register_request("meeting-1", "mc-1", "https://10.0.0.1:50052").into_inner();
        bad.media_dial_public_key = vec![8; 31];
        svc.register_meeting(Request::new(bad)).await.unwrap_err();
        assert_eq!(
            sm.media_dial_key("meeting-1").await,
            MediaDialKey::from_wire(&[7; 32])
        );
    }

    /// The key is installed by the registration UPSERT, not the policy apply: a
    /// registration whose POLICY is refused still installs its key, and the
    /// refusal never rolls it back.
    #[tokio::test]
    async fn a_refused_policy_apply_still_installs_the_key() {
        let (svc, sm) = make_service();
        let mut req = mixed_request("m-1", 2);
        req.source_streams[0].disposition =
            proto_gen::dark_tower::internal::v1::SourceDisposition::Unspecified as i32;
        req.media_dial_public_key = vec![5; 32];
        let err = svc.register_meeting(Request::new(req)).await.unwrap_err();
        assert_eq!(err.code(), tonic::Code::InvalidArgument);
        assert_eq!(
            sm.media_dial_key("m-1").await,
            MediaDialKey::from_wire(&[5; 32])
        );
    }

    #[tokio::test]
    async fn test_register_meeting_duplicate_updates_registration() {
        let (svc, sm) = make_service();

        svc.register_meeting(make_register_request(
            "meeting-1",
            "mc-1",
            "https://10.0.0.11:50052",
        ))
        .await
        .unwrap();
        assert_eq!(
            sm.get_mc_endpoint("meeting-1").await.unwrap(),
            "https://10.0.0.11:50052"
        );

        svc.register_meeting(make_register_request(
            "meeting-1",
            "mc-2",
            "https://10.0.0.12:50052",
        ))
        .await
        .unwrap();
        assert_eq!(
            sm.get_mc_endpoint("meeting-1").await.unwrap(),
            "https://10.0.0.12:50052"
        );
    }
}
