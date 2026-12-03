//! Media Handler gRPC Client.
//!
//! Provides a client for MC->MH communication:
//! - `RegisterMeeting` - Program an MH with a meeting's forwarding policy
//!   (ADR-0036 §7, §8)
//! - `EndMeeting` - Release an ended meeting on an MH (story 2 R-20). Ordering
//!   (drain every push first) is the caller's obligation; see
//!   `media_routing::teardown`.
//!
//! # Security
//!
//! - OAuth 2.0 tokens authenticate MC to MH (via TokenReceiver)
//! - Tokens are automatically refreshed by TokenManager background task
//! - Each call creates a new Channel (MH endpoints vary per meeting). **This is
//!   pre-existing and its cost is recorded rather than defended**: a `Channel`
//!   per call means one fresh TCP connection and TLS handshake per RPC, against
//!   a set of distinct endpoints that is the handler FLEET (2), not the meeting
//!   count — so the stated reason is weaker than it reads. The peak is
//!   `MC_MAX_MEETINGS` x handlers-per-meeting (2), and up to twice that while a
//!   teardown's quiesce has timed out and a push worker overlaps its release:
//!   ~4,000 concurrent connects at the default cap. Measured headroom on the
//!   deployed pod is `nofile` = 1,048,576 (containerd default; no limit is set
//!   in `infra/services/mc-service/**`), so exhaustion is not reachable — which
//!   is why this is recorded, not fixed here. **Teardown concurrency is
//!   CORRELATED, unlike push concurrency**: pushes follow independent roster
//!   events, whereas one unreachable handler or one drain ends many meetings
//!   into the same window, so the same arithmetic peak is far likelier to be
//!   approached. **The remedy is channel REUSE, not a concurrency cap** — one
//!   `Channel` per endpoint, multiplexed over HTTP/2, lowers both peaks and
//!   lengthens nothing, where a semaphore lowers one and lengthens the teardown
//!   fence (and so the rejoin hold) for every queued meeting. Spun out with the
//!   numbers in `docs/TODO.md` ("MC opens a fresh gRPC channel per MH call").
//! - **No key material of any kind is read, logged, or placed on the request.**
//!   The request carries meeting/MC identity, edges, per-egress behaviours and a
//!   generation — never a KEK, an identity key or a nonce (ADR-0036 §4, §11).
//!
//! # Connection Pattern
//!
//! Unlike GcClient (singleton channel), MhClient creates a Channel per call
//! because different meetings may be assigned to different MH instances.

use crate::errors::McError;
use crate::media_routing::teardown::{EndMeetingCall, EndMeetingFailure, EndMeetingFailureKind};
use crate::media_routing::{
    self, EgressStreamPlan, HandlerAssignment, PolicyPushOutcome, PushDisposition, PushExpectation,
    SourceDispositionPlan,
};
use crate::observability::metrics::{
    record_media_policy_push, record_register_meeting, REGISTER_MEETING_ERROR,
    REGISTER_MEETING_HANDLER_REPLACED, REGISTER_MEETING_SUCCESS,
};
use common::observability::labels::KEY_CUSTODY_OPERATOR;
use common::secret::ExposeSecret;
use common::token_manager::TokenReceiver;
use proto_gen::dark_tower::internal::v1::media_handler_service_client::MediaHandlerServiceClient;
use proto_gen::dark_tower::internal::v1::{
    CandidateSource, EgressStream, EndMeetingRequest, RegisterMeetingRequest,
    RegisterMeetingResponse, SourceDisposition, SourceStream, SubscriberSlot,
};
use std::num::NonZeroU64;
use std::pin::Pin;
use std::time::{Duration, Instant};
use tonic::transport::Channel;
use tonic::transport::Endpoint;
use tonic::Request;
use tracing::{debug, error, info, instrument, warn};

/// Default timeout for MH RPC calls.
///
/// `pub(crate)` because the teardown's quiesce bound is DERIVED from it
/// (`media_routing::teardown::PUSH_QUIESCE_BOUND`): one in-flight attempt is
/// bounded by this plus [`MH_CONNECT_TIMEOUT`], so changing either moves the
/// bound with it instead of leaving a stale copy.
pub(crate) const MH_RPC_TIMEOUT: Duration = Duration::from_secs(10);

/// Default connect timeout for MH. See [`MH_RPC_TIMEOUT`] for why it is
/// crate-visible.
pub(crate) const MH_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// Everything one `RegisterMeeting` push carries.
///
/// One borrowed struct rather than seven positional `&str`s: the call now
/// carries an assignment and a generation alongside the identity scalars, and a
/// seven-argument call where five are strings is a swap waiting to happen.
#[derive(Debug, Clone, Copy)]
pub struct MeetingProgramming<'a> {
    /// gRPC endpoint of the target MH.
    pub mh_grpc_endpoint: &'a str,
    /// The handler MC believes it is dialing (`MhAssignment.mh_id` from the
    /// Redis assignment snapshot). Compared against the `handler_id` the
    /// handler asserts in its reply.
    pub expected_handler_id: &'a str,
    /// Meeting being programmed.
    pub meeting_id: &'a str,
    /// This MC's identifier.
    pub mc_id: &'a str,
    /// This MC's gRPC endpoint, for MH->MC callbacks.
    pub mc_grpc_endpoint: &'a str,
    /// The forwarding policy this handler is to install.
    pub assignment: &'a HandlerAssignment,
    /// The generation that policy is pushed under.
    ///
    /// Computed **once per push by the caller**, never inside this module: a
    /// generation recomputed per retry attempt would break ADR-0036 §8's
    /// "an unchanged policy carries the same number".
    pub policy_generation: NonZeroU64,
    /// `RegisterMeetingRequest.heartbeat_interval_ms`: MC's derived interval
    /// (`HeartbeatTiming::interval_ms`, `max(1, floor(N/3))`), never 0.
    pub heartbeat_interval_ms: u32,
    /// `RegisterMeetingRequest.media_dial_public_key`: the 32-byte PUBLIC half
    /// of the meeting's `media_dial` signing key (ADR-0039 §5), sent on EVERY
    /// RegisterMeeting for the meeting. Only these bytes reach the push
    /// worker; the private half never leaves the meeting actor.
    pub media_dial_public_key: [u8; 32],
    /// Set by the pusher iff this `(meeting, handler)` has had NO confirmed
    /// push and NO adopted floor in this process lifetime — the "first confirm
    /// after an MC restart" discriminator.
    ///
    /// When set, a `generation_mismatch` reply whose applied generation is
    /// HIGHER than the one sent is the expected MC-restart case (the handler
    /// still holds the pre-restart MC's number), not a divergence: `confirm`
    /// does not record it on `mc_media_policy_pushes_total`, and the pusher
    /// records exactly one of `mc_media_policy_generation_adoptions_total`
    /// (floor adopted) or `generation_mismatch` (adoption failed, so it still
    /// pages). Never set on a later push, so a higher echo after a confirm —
    /// the `u64::MAX` ratchet wedge, or anything else — still pages.
    pub restart_floor_adoptable: bool,
}

/// THE construction of a `RegisterMeetingRequest` from one push's programming.
///
/// Carries identity, edges, behaviours, a generation, the heartbeat interval
/// and the PUBLIC dial key. Nothing else — no secret or media-key material.
fn register_meeting_request(programming: &MeetingProgramming<'_>) -> RegisterMeetingRequest {
    RegisterMeetingRequest {
        meeting_id: programming.meeting_id.to_string(),
        mc_id: programming.mc_id.to_string(),
        mc_grpc_endpoint: programming.mc_grpc_endpoint.to_string(),
        egress_streams: build_egress_streams(programming.assignment),
        // `SelectionRules` is a deliberately-empty named message, and its
        // PRESENCE distinguishes "MC declared no rules" from "MC did not
        // speak about rules". This story declares none — ranking, debounce,
        // churn limits and per-subscriber exclusions are §7's story-5 work
        // — so `None` is the accurate statement, not a stub left unfilled.
        selection_rules: None,
        policy_generation: programming.policy_generation.get(),
        // Story 3: every published (sender, stream) with its transport and
        // disposition -- the ONLY carrier of server mute (DROP_AT_INGRESS)
        // and client mute (PAUSED) since MC-B deleted the sender-level
        // muted set. Always present: with egress streams, an empty list is
        // an MH reject. A disposition change is an assignment change, so
        // the generation above advanced for it.
        source_streams: build_source_streams(programming.assignment),
        // ADR-0039 §1: derived once from MC's N (`HeartbeatTiming`), never
        // 0, so MH-2's zero rejection can land after this (ORDERING rule).
        heartbeat_interval_ms: programming.heartbeat_interval_ms,
        // ADR-0039 §5: the PUBLIC half of the meeting's dial keypair, on
        // every RegisterMeeting. Exactly 32 bytes by type; never string-encoded.
        media_dial_public_key: programming.media_dial_public_key.to_vec(),
    }
}

impl MeetingProgramming<'_> {
    /// Whether this reply is the MC-restart floor case (see
    /// [`Self::restart_floor_adoptable`]). One predicate, read by `confirm`
    /// (to not record it) and the pusher (to adopt), so the two cannot drift.
    #[must_use]
    pub fn is_restart_floor(&self, outcome: PolicyPushOutcome, applied_generation: u64) -> bool {
        self.restart_floor_adoptable
            && outcome == PolicyPushOutcome::GenerationMismatch
            && applied_generation > self.policy_generation.get()
    }
}

/// Trait for MC->MH meeting registration.
///
/// Abstraction over the gRPC call used to program MH instances with a meeting's
/// forwarding policy. Production code uses `MhClient`; tests can inject a mock
/// to verify call arguments and simulate failures.
pub trait MhRegistrationClient: Send + Sync {
    /// Program a meeting's forwarding policy onto an MH instance.
    fn register_meeting<'a>(
        &'a self,
        programming: &'a MeetingProgramming<'a>,
    ) -> Pin<Box<dyn std::future::Future<Output = Result<(), McError>> + Send + 'a>>;

    /// Release an ended meeting on one MH instance.
    ///
    /// REQUIRED, with no default body: a defaulted `Ok(())` would let a test
    /// double silently skip recording the call, and the "no `EndMeeting` before
    /// pushes stop" assertions would then hold over an empty set.
    ///
    /// `Ok(())` means ACKNOWLEDGED — released, or unknown there (one outcome by
    /// design). Every failure is classified; see [`EndMeetingFailureKind`].
    fn end_meeting<'a>(
        &'a self,
        call: &'a EndMeetingCall,
    ) -> Pin<Box<dyn std::future::Future<Output = Result<(), EndMeetingFailure>> + Send + 'a>>;
}

/// Map a gRPC status from `EndMeeting` to its contract class
/// (`EndMeetingRequest` in `internal.proto`).
#[must_use]
pub fn classify_end_meeting_status(status: &tonic::Status) -> EndMeetingFailureKind {
    match status.code() {
        tonic::Code::FailedPrecondition => EndMeetingFailureKind::RejectedOwnership,
        tonic::Code::Unimplemented => EndMeetingFailureKind::Unimplemented,
        tonic::Code::InvalidArgument => EndMeetingFailureKind::InvalidArgument,
        // "Nothing released on this attempt" — and a release is idempotent.
        tonic::Code::Unavailable | tonic::Code::DeadlineExceeded => {
            EndMeetingFailureKind::Retryable
        }
        _ => EndMeetingFailureKind::Other,
    }
}

/// Build the wire `EgressStream` messages for one handler's policy.
///
/// # Sibling fixture home, deliberately NOT shared (D-12)
///
/// `crates/mh-test-utils/src/media_policy.rs` builds the same `EgressStream` /
/// `RegisterMeetingRequest` literal (`egress`, `loopback_egress`,
/// `register_request`) for MH's own suite. The two are **deliberately not
/// collapsed into one home**: `mh-test-utils` has a path dependency on
/// `mh-service`, so importing it from MC's dev-dependencies would pull
/// `mh-service` into MC's dev graph — the same ADR-0028 layering inversion the
/// DRY index already records for `env-tests/src/fixtures/media.rs` versus
/// `mc-test-utils/src/media.rs`.
///
/// **Their agreement is not load-bearing, which is why this is a boundary note
/// and not an `ANCHOR (DRY):`.** MH must accept a *range* of well-formed
/// registrations — `MeetingPolicy::from_request` enforces identifier widths,
/// uniqueness of `egress_stream_id` and `(sender_id, slot_id)`, a specified and
/// homogeneous transport mode, and the configured count bounds — not the one
/// shape MC happens to emit today. Two sites making their own decision under one
/// rule is not a single source of truth, and an anchor here would assert an
/// equality neither side owes and go stale the first time either legitimately
/// diverges.
fn build_egress_streams(assignment: &HandlerAssignment) -> Vec<EgressStream> {
    assignment
        .egress_streams
        .iter()
        .map(|plan| {
            let EgressStreamPlan {
                egress_stream_id,
                subscriber,
                slot_id,
                candidate_sources,
                stream_number,
                priority_group,
                supersede_on_independent_frame,
            } = plan;
            EgressStream {
                egress_stream_id: *egress_stream_id,
                subscriber: Some(SubscriberSlot {
                    sender_id: u32::from(subscriber.get().get()),
                    slot_id: u32::from(*slot_id),
                }),
                candidate_sources: candidate_sources
                    .iter()
                    .map(|sender| CandidateSource {
                        sender_id: u32::from(sender.get().get()),
                        stream_number: u32::from(*stream_number),
                    })
                    .collect(),
                priority_group: *priority_group,
                supersede_on_independent_frame: *supersede_on_independent_frame,
            }
        })
        .collect()
}

/// The wire form of one handler's `source_streams` (story 3 R-16, R-17,
/// R-20). Already a canonically ordered, duplicate-free set upstream
/// (`SlotTable::render`); this is a pure projection of its four fields — no
/// roster or identity material reaches it.
fn build_source_streams(assignment: &HandlerAssignment) -> Vec<SourceStream> {
    assignment
        .source_streams
        .iter()
        .map(|s| SourceStream {
            sender_id: u32::from(s.sender.get().get()),
            stream_number: u32::from(s.stream_number),
            transport_mode: s.transport_mode.mode() as i32,
            disposition: match s.disposition {
                SourceDispositionPlan::Forward => SourceDisposition::Forward,
                SourceDispositionPlan::Paused => SourceDisposition::Paused,
                SourceDispositionPlan::DropAtIngress => SourceDisposition::DropAtIngress,
            } as i32,
        })
        .collect()
}

/// MH client for RegisterMeeting RPCs.
///
/// Holds a `TokenReceiver` for Bearer auth. Creates a new gRPC channel
/// per call since MH endpoints vary per meeting assignment.
pub struct MhClient {
    /// Token receiver for dynamically refreshed OAuth tokens.
    token_rx: TokenReceiver,
    /// Dials an MH over TLS and verifies it is an MH (ADR-0041 §2).
    connector: common::tls::GrpcTlsConnector,
}

impl MhClient {
    /// Create a new MH client.
    ///
    /// # Arguments
    ///
    /// * `token_rx` - Token receiver for dynamically refreshed OAuth tokens
    /// * `connector` - the TLS connector that verifies the MH service
    ///   (ADR-0041 §2): MH endpoints are pod IPs handed out by GC, so the
    ///   certificate is checked for the MH service name, not for the address.
    #[must_use]
    pub fn new(token_rx: TokenReceiver, connector: common::tls::GrpcTlsConnector) -> Self {
        Self {
            token_rx,
            connector,
        }
    }

    /// Program a meeting's forwarding policy onto an MH instance, and confirm it.
    ///
    /// Creates a new gRPC channel to the specified MH endpoint, sends a
    /// `RegisterMeeting` RPC carrying the edge set, the per-egress behaviours
    /// and the derived `policy_generation`, then classifies the reply
    /// ([`media_routing::evaluate`]) and **fails loud** on anything that does
    /// not prove the policy is live.
    ///
    /// `accepted == true` is deliberately not treated as success: MH's handler
    /// returns before the apply completes, so only
    /// `applied_generation == policy_generation` proves programming.
    ///
    /// # Errors
    ///
    /// Returns `McError::Config` if the endpoint is invalid.
    /// Returns `McError::Grpc` if the connection or RPC fails.
    /// Returns `McError::MediaPolicyDivergence` if the reply did not confirm —
    /// see [`crate::media_routing::PushDisposition`] for which of those the
    /// caller should retry.
    #[instrument(
        skip_all,
        fields(meeting_id = %programming.meeting_id),
        target = "mc.grpc.mh_client"
    )]
    pub async fn register_meeting(
        &self,
        programming: &MeetingProgramming<'_>,
    ) -> Result<(), McError> {
        let meeting_id = programming.meeting_id;
        let channel =
            connect_handler(&self.connector, programming.mh_grpc_endpoint, meeting_id).await?;

        // R-56: inject the active W3C trace context into outbound MH metadata.
        let mut client = MediaHandlerServiceClient::with_interceptor(
            channel,
            common::observability::otel_grpc::client_interceptor(),
        );

        let request = register_meeting_request(programming);

        let grpc_request = self.add_auth(request)?;

        let start = Instant::now();
        match client.register_meeting(grpc_request).await {
            Ok(response) => {
                let duration = start.elapsed();
                let inner = response.into_inner();
                self.confirm(programming, &inner, duration)
            }
            Err(e) => {
                let duration = start.elapsed();
                record_register_meeting(REGISTER_MEETING_ERROR, duration);

                warn!(
                    target: "mc.grpc.mh_client",
                    error = %e,
                    meeting_id = %meeting_id,
                    "RegisterMeeting RPC failed"
                );
                Err(McError::Grpc(format!("RegisterMeeting RPC failed: {e}")))
            }
        }
    }

    /// Classify the reply, emit both media-path metrics, log, and decide.
    ///
    /// Metrics are emitted on **every** outcome including `match`, with ONE
    /// exception: the MC-restart floor on a first confirm
    /// ([`MeetingProgramming::restart_floor_adoptable`]) is recorded by the
    /// pusher instead, as exactly one of `mc_media_policy_generation_adoptions_total`
    /// or (adoption failed) `generation_mismatch`. So the usable denominator of
    /// evaluated replies is `sum(mc_media_policy_pushes_total) +
    /// sum(mc_media_policy_generation_adoptions_total)`.
    fn confirm(
        &self,
        programming: &MeetingProgramming<'_>,
        response: &RegisterMeetingResponse,
        duration: Duration,
    ) -> Result<(), McError> {
        let expectation = PushExpectation {
            handler_id: programming.expected_handler_id,
            policy_generation: programming.policy_generation,
            source_streams: &programming.assignment.source_streams,
        };
        // Identity FIRST (ADR-0039 §7): a reply from another incarnation gives
        // NO credit — its generation and echo are never read, the dialed
        // handler is not advanced, and the answering id is never adopted. An
        // ordinary in-place MH restart produces exactly this, so it is its own
        // status (not `error`, which feeds the coordination-failure alert) and
        // a WARN, and the worker stops (terminal: no retry reaches a gone
        // incarnation). The dialed handler's liveness is the heartbeat's call.
        if media_routing::handler_replaced(&expectation, response) {
            record_register_meeting(REGISTER_MEETING_HANDLER_REPLACED, duration);
            warn!(
                target: "mc.grpc.mh_client",
                meeting_id = %programming.meeting_id,
                expected_handler_id = %programming.expected_handler_id,
                answering_handler_id = %response.handler_id,
                "RegisterMeeting answered by a different handler incarnation; registration \
                 failed for the dialed handler (nothing credited, id not adopted)"
            );
            return Err(McError::HandlerReplaced);
        }
        let (outcome, echo) = media_routing::evaluate_with_echo(&expectation, response);
        let restart_floor = programming.is_restart_floor(outcome, response.applied_generation);

        // The MC-restart floor is NOT recorded here: the pusher records exactly
        // one of the adoption counter or (if adoption fails) this outcome, in
        // one place, so no scrape can see a mismatch that an adoption then
        // explains. See `MeetingProgramming::restart_floor_adoptable`.
        if !restart_floor {
            record_media_policy_push(outcome);
        }
        // Keyed on the DISPOSITION: `status="success"` means "the meeting is
        // programmed", exactly what `PushDisposition::Programmed` asserts. One
        // expression, so the two cannot drift.
        record_register_meeting(
            if outcome.disposition() == PushDisposition::Programmed {
                REGISTER_MEETING_SUCCESS
            } else {
                REGISTER_MEETING_ERROR
            },
            duration,
        );

        if outcome == PolicyPushOutcome::Match {
            debug!(
                target: "mc.grpc.mh_client",
                meeting_id = %programming.meeting_id,
                key_custody = KEY_CUSTODY_OPERATOR,
                handler_id = %response.handler_id,
                applied_generation = response.applied_generation,
                "MH confirmed the forwarding policy is live"
            );
            return Ok(());
        }

        // EVERY comparison's operands, regardless of which label won. A single
        // bounded `outcome` reports one failure, but a response can be
        // `generation_mismatch` AND `transport_mode_mismatch` at once, and the
        // responder needs both. Generation numbers ride in the LOG LINE, never
        // in a metric label — as labels they would be unbounded, one new series
        // per policy change. No meeting identifier appears on either metric.
        if restart_floor {
            info!(
                target: "mc.grpc.mh_client",
                key_custody = KEY_CUSTODY_OPERATOR,
                meeting_id = %programming.meeting_id,
                sent_generation = programming.policy_generation.get(),
                applied_generation = response.applied_generation,
                "Handler holds a higher policy generation on this MC's first push (MC restart \
                 under a live meeting); handing to the pusher to adopt it as a floor"
            );
            return Err(McError::MediaPolicyDivergence {
                outcome,
                applied_generation: response.applied_generation,
            });
        }

        // The per-stream echo arm and its stream number are LOG FIELDS, never
        // labels; no sender id is logged.
        error!(
            target: "mc.grpc.mh_client",
            key_custody = KEY_CUSTODY_OPERATOR,
            outcome = outcome.label(),
            meeting_id = %programming.meeting_id,
            expected_handler_id = %programming.expected_handler_id,
            echoed_handler_id = %response.handler_id,
            sent_generation = programming.policy_generation.get(),
            applied_generation = response.applied_generation,
            generation_matched = response.applied_generation == programming.policy_generation.get(),
            echo_arm = echo.map_or("none", |(arm, _)| arm.label()),
            echo_stream_number = echo.map_or(-1, |(_, n)| i32::from(n)),
            declared_source_streams = programming.assignment.source_streams.len(),
            accepted = response.accepted,
            "MH did not confirm the forwarding policy"
        );

        match outcome.disposition() {
            media_routing::PushDisposition::Programmed => Ok(()),
            media_routing::PushDisposition::Retryable
            | media_routing::PushDisposition::Terminal => Err(McError::MediaPolicyDivergence {
                outcome,
                applied_generation: response.applied_generation,
            }),
        }
    }

    /// Add authorization header to a request.
    fn add_auth<T>(&self, request: T) -> Result<Request<T>, McError> {
        let mut grpc_request = Request::new(request);
        let current_token = self.token_rx.token();
        grpc_request.metadata_mut().insert(
            "authorization",
            format!("Bearer {}", current_token.expose_secret())
                .parse()
                .map_err(|e| {
                    error!(
                        target: "mc.grpc.mh_client",
                        error = %e,
                        "Authorization header parse failed"
                    );
                    McError::Config(format!("Authorization header parse failed: {e}"))
                })?,
        );
        Ok(grpc_request)
    }
}

impl MhClient {
    /// Release an ended meeting on one MH (story 2 R-20).
    ///
    /// Classifies every failure for the caller's retry decision; logs nothing
    /// itself (the teardown logs each terminal outcome once, with its cause).
    ///
    /// # Errors
    ///
    /// [`EndMeetingFailure`] — see [`EndMeetingFailureKind`] for the classes.
    #[instrument(skip_all, fields(meeting_id = %call.meeting_id), target = "mc.grpc.mh_client")]
    pub async fn end_meeting(&self, call: &EndMeetingCall) -> Result<(), EndMeetingFailure> {
        // A connect failure provably released nothing, so it is retryable.
        let channel = connect_handler(&self.connector, &call.mh_grpc_endpoint, &call.meeting_id)
            .await
            .map_err(|e| EndMeetingFailure {
                kind: EndMeetingFailureKind::Retryable,
                detail: e.to_string(),
            })?;
        let mut client = MediaHandlerServiceClient::with_interceptor(
            channel,
            common::observability::otel_grpc::client_interceptor(),
        );
        let request = self
            .add_auth(EndMeetingRequest {
                meeting_id: call.meeting_id.clone(),
                mc_id: call.mc_id.clone(),
                cause: call.cause.into(),
            })
            .map_err(|e| EndMeetingFailure {
                kind: EndMeetingFailureKind::Other,
                detail: e.to_string(),
            })?;
        match client.end_meeting(request).await {
            Ok(response) if response.get_ref().acknowledged => Ok(()),
            // `false` is the proto3 default of an empty reply, so it must never
            // read as success (`EndMeetingResponse`).
            Ok(_) => Err(EndMeetingFailure {
                kind: EndMeetingFailureKind::Other,
                detail: "EndMeeting returned acknowledged=false".to_string(),
            }),
            Err(status) => Err(EndMeetingFailure {
                kind: classify_end_meeting_status(&status),
                detail: format!("{:?}: {}", status.code(), status.message()),
            }),
        }
    }
}

/// Open a channel to one MH — the ONE dial path both RPCs share, so the
/// timeouts that the teardown's quiesce bound is derived from cannot diverge
/// between them.
async fn connect_handler(
    connector: &common::tls::GrpcTlsConnector,
    mh_grpc_endpoint: &str,
    meeting_id: &str,
) -> Result<Channel, McError> {
    Endpoint::from_shared(mh_grpc_endpoint.to_string())
        .map_err(|e| {
            error!(
                target: "mc.grpc.mh_client",
                error = %e,
                "Invalid MH endpoint"
            );
            McError::Config(format!("Invalid MH endpoint: {e}"))
        })?
        .connect_timeout(MH_CONNECT_TIMEOUT)
        .timeout(MH_RPC_TIMEOUT)
        .connect_with_connector(connector.clone())
        .await
        .map_err(|e| {
            warn!(
                target: "mc.grpc.mh_client",
                error = %e,
                meeting_id = %meeting_id,
                "Failed to connect to MH"
            );
            McError::Grpc(format!("Failed to connect to MH: {e}"))
        })
}

impl MhRegistrationClient for MhClient {
    fn register_meeting<'a>(
        &'a self,
        programming: &'a MeetingProgramming<'a>,
    ) -> Pin<Box<dyn std::future::Future<Output = Result<(), McError>> + Send + 'a>> {
        Box::pin(self.register_meeting(programming))
    }

    fn end_meeting<'a>(
        &'a self,
        call: &'a EndMeetingCall,
    ) -> Pin<Box<dyn std::future::Future<Output = Result<(), EndMeetingFailure>> + Send + 'a>> {
        Box::pin(MhClient::end_meeting(self, call))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::media_admission::SenderId;
    use crate::media_routing::{HandlerId, SlotTable};
    use proto_gen::dark_tower::signaling::v1::TransportMode;
    use std::num::NonZeroU16;

    #[test]
    fn test_mh_rpc_timeout_constants() {
        assert_eq!(MH_RPC_TIMEOUT, Duration::from_secs(10));
        assert_eq!(MH_CONNECT_TIMEOUT, Duration::from_secs(5));
    }

    /// Local, and it CANNOT delegate to `mc_test_utils::media::two_party_assignment`
    /// even though `test_token_receiver` above does exactly that — the two sit
    /// adjacent and the difference is invisible without this note.
    ///
    /// `mc-test-utils` links the plain rlib build of `mc-service`, while this
    /// `#[cfg(test)]` module is the `--test` build: two distinct crate
    /// instances, so `mc-service`'s **own** types do not unify across the
    /// boundary. Delegating yields
    /// `expected assignment::HandlerAssignment, found HandlerAssignment`.
    ///
    /// Drift risk is low rather than absent: both this and the shared fixture
    /// render through the real [`SlotTable`], so neither hand-encodes the
    /// policy shape. A note, deliberately not an `ANCHOR (DRY):` and not a guard.
    fn two_party_assignment() -> HandlerAssignment {
        let handler = HandlerId::new("mh-0");
        let set = crate::media_routing::MeetingHandlers::active_test_ids(&["mh-0"]);
        let mut table = SlotTable::new();
        for n in [7, 8] {
            let sender = SenderId::from_nonzero(NonZeroU16::new(n).unwrap());
            table.admit_on(sender, &set, &["mh-0"]);
            table.set_audio_demand(sender, vec![0]);
        }
        let mute = table.quiet_mute();
        table
            .render([&handler], &mute)
            .unwrap()
            .for_handler(&handler)
            .cloned()
            .unwrap()
    }

    fn programming<'a>(assignment: &'a HandlerAssignment) -> MeetingProgramming<'a> {
        MeetingProgramming {
            mh_grpc_endpoint: "https://mh:50051",
            expected_handler_id: "mh-0",
            meeting_id: "meeting-1",
            mc_id: "mc-1",
            mc_grpc_endpoint: "https://mc:50052",
            assignment,
            policy_generation: NonZeroU64::MIN,
            heartbeat_interval_ms: 2_000,
            media_dial_public_key: [0x5a; 32],
            restart_floor_adoptable: false,
        }
    }

    /// The safety net for @dry-8: MC is the producer and satisfies MH's
    /// `MeetingPolicy::from_request` rejections **by construction**, so this
    /// asserts the built request rather than mirroring MH's validator at
    /// runtime. A mirrored validator would be a second copy of MH's rules that
    /// drifts silently; an assertion on the built message fails the build.
    #[test]
    fn built_request_satisfies_every_mh_rejection_by_construction() {
        let assignment = two_party_assignment();
        let streams = build_egress_streams(&assignment);

        assert_eq!(streams.len(), 2, "one pinned stream per subscriber");
        let s = &streams[0];
        assert_eq!(s.candidate_sources.len(), 1, "exactly one pinned candidate");
        assert_ne!(
            s.candidate_sources[0].sender_id,
            s.subscriber.as_ref().unwrap().sender_id,
            "no self-edge (story 2 R-3)"
        );

        // Subscriber present, and both identifier widths in range.
        let subscriber = s.subscriber.as_ref().expect("subscriber must be present");
        assert_ne!(subscriber.sender_id, 0, "sender_id 0 is reserved-invalid");
        assert!(u16::try_from(subscriber.sender_id).is_ok());
        assert!(u16::try_from(subscriber.slot_id).is_ok());
        for candidate in &s.candidate_sources {
            assert_ne!(candidate.sender_id, 0);
            assert!(u16::try_from(candidate.sender_id).is_ok());
            assert!(
                u8::try_from(candidate.stream_number).is_ok(),
                "stream_number carries 8-bit key-id semantics"
            );
        }

        // Every candidate is declared in `source_streams`, with a specified
        // transport and disposition, one entry per (sender, stream).
        let sources = build_source_streams(&assignment);
        let keys: std::collections::HashSet<(u32, u32)> = sources
            .iter()
            .map(|s| (s.sender_id, s.stream_number))
            .collect();
        assert_eq!(keys.len(), sources.len(), "one entry per (sender, stream)");
        for s in &streams {
            for c in &s.candidate_sources {
                assert!(
                    keys.contains(&(c.sender_id, c.stream_number)),
                    "candidate listed"
                );
            }
        }
        for s in &sources {
            assert_ne!(s.transport_mode, TransportMode::Unspecified as i32);
            assert_ne!(s.disposition, SourceDisposition::Unspecified as i32);
        }

        // The two uniqueness obligations.
        let ids: std::collections::HashSet<u32> =
            streams.iter().map(|s| s.egress_stream_id).collect();
        assert_eq!(ids.len(), streams.len());
        let slots: std::collections::HashSet<(u32, u32)> = streams
            .iter()
            .filter_map(|s| s.subscriber.as_ref())
            .map(|sub| (sub.sender_id, sub.slot_id))
            .collect();
        assert_eq!(slots.len(), streams.len());
    }

    /// The WIRE pins (story 3): audio is stream 0 on DATAGRAM, video stream 1
    /// on STREAM_PER_GROUP, and every disposition maps to its proto value —
    /// read off the encoded `SourceStream`s, not the plan.
    #[test]
    fn source_streams_pin_stream_numbers_transports_and_dispositions_on_the_wire() {
        use crate::media_kind::{MediaKindLabel, PublishSet};
        use crate::media_routing::{SourceMute, SourceMuteView};
        let sources = build_source_streams(&two_party_assignment());
        assert_eq!(sources.len(), 2, "two audio publishers");
        assert!(sources
            .iter()
            .all(|s| s.stream_number == 0 && s.transport_mode == TransportMode::Datagram as i32));

        let handler = HandlerId::new("mh-0");
        let set = crate::media_routing::MeetingHandlers::active_test_ids(&["mh-0"]);
        let mut table = SlotTable::new();
        let av = PublishSet::of(&MediaKindLabel::ALL);
        let (a, b) = (
            SenderId::from_nonzero(NonZeroU16::new(1).unwrap()),
            SenderId::from_nonzero(NonZeroU16::new(2).unwrap()),
        );
        table.admit_on_publishing(a, av, &set, &["mh-0"]);
        table.admit_on_publishing(b, av, &set, &["mh-0"]);
        // A: audio client-muted (PAUSED), video server-muted (DROP_AT_INGRESS).
        let mute = SourceMuteView::from_map(std::collections::HashMap::from([
            (a, SourceMute::from_flags([false, true], [true, false])),
            (b, SourceMute::default()),
        ]));
        let policy = table
            .render([&handler], &mute)
            .unwrap()
            .for_handler(&handler)
            .cloned()
            .unwrap();
        let got: Vec<(u32, u32, i32, i32)> = build_source_streams(&policy)
            .iter()
            .map(|s| {
                (
                    s.sender_id,
                    s.stream_number,
                    s.transport_mode,
                    s.disposition,
                )
            })
            .collect();
        assert_eq!(
            got,
            vec![
                (
                    1,
                    0,
                    TransportMode::Datagram as i32,
                    SourceDisposition::Paused as i32
                ),
                (
                    1,
                    1,
                    TransportMode::StreamPerGroup as i32,
                    SourceDisposition::DropAtIngress as i32
                ),
                (
                    2,
                    0,
                    TransportMode::Datagram as i32,
                    SourceDisposition::Forward as i32
                ),
                (
                    2,
                    1,
                    TransportMode::StreamPerGroup as i32,
                    SourceDisposition::Forward as i32
                ),
            ]
        );
    }

    /// SEC: the request carries identity, edges, behaviours and a generation.
    /// Nothing else — and specifically no key material.
    #[test]
    fn built_request_carries_no_key_material() {
        use crate::media_dial::key::DialSigningKey;
        let assignment = two_party_assignment();
        let seed = [0x11_u8; 32];
        let dial_key = DialSigningKey::from_seed_for_test(&seed);
        // A KEK-shaped value the field must never carry (distinguishing input).
        let kek = [0x22_u8; 32];
        let mut p = programming(&assignment);
        p.media_dial_public_key = dial_key.public_key();
        let request = register_meeting_request(&p);

        // `RegisterMeetingRequest`'s ONE bytes-typed field carries exactly the
        // dial key's PUBLIC half: not the seed, not a KEK.
        assert_eq!(
            request.media_dial_public_key,
            dial_key.public_key().to_vec()
        );
        assert_eq!(request.media_dial_public_key.len(), 32);
        assert_ne!(request.media_dial_public_key, seed.to_vec());
        assert_ne!(request.media_dial_public_key, kek.to_vec());
        // Every other field is identity, edges, behaviours or a generation, so
        // there is nowhere else for a key to go.
        assert_eq!(request.meeting_id, "meeting-1");
        assert_eq!(request.policy_generation, 1);
        assert_eq!(request.heartbeat_interval_ms, 2_000);
        assert!(request.selection_rules.is_none());
        assert_eq!(request.egress_streams.len(), 2);
    }

    #[tokio::test]
    async fn test_mh_client_creation() {
        let token_rx = mc_test_utils::test_token_receiver();
        let _client = MhClient::new(token_rx, mc_test_utils::mock_mh::mh_tls().grpc_connector());
    }

    #[tokio::test]
    async fn test_register_meeting_invalid_endpoint() {
        let client = MhClient::new(
            mc_test_utils::test_token_receiver(),
            mc_test_utils::mock_mh::mh_tls().grpc_connector(),
        );
        let assignment = two_party_assignment();
        let mut p = programming(&assignment);
        p.mh_grpc_endpoint = "";

        let result = client.register_meeting(&p).await;

        assert!(
            matches!(&result, Err(McError::Config(_)) | Err(McError::Grpc(_))),
            "Expected Config or Grpc error, got: {result:?}"
        );
    }

    #[tokio::test]
    async fn test_register_meeting_unreachable_endpoint() {
        let client = MhClient::new(
            mc_test_utils::test_token_receiver(),
            mc_test_utils::mock_mh::mh_tls().grpc_connector(),
        );
        let assignment = two_party_assignment();
        let mut p = programming(&assignment);
        p.mh_grpc_endpoint = "http://127.0.0.1:59998";

        let result = client.register_meeting(&p).await;

        assert!(
            matches!(&result, Err(McError::Grpc(msg)) if msg.contains("Failed to connect")),
            "Expected Grpc connection error, got: {result:?}"
        );
    }
}
