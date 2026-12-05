//! Meeting and participant session tracking for Media Handler.
//!
//! `SessionManagerHandle` is the public API for session state. It communicates
//! with a `SessionManagerActor` running in a dedicated `tokio::spawn` task
//! via typed message passing (ADR-0001 actor pattern).
//!
//! # Actor Pattern (ADR-0001)
//!
//! - `SessionManagerActor` (task): Owns `SessionState` exclusively. Processes
//!   messages sequentially via `mpsc::Receiver<SessionMessage>`. No locks.
//! - `SessionManagerHandle` (handle): Cloneable. Sends messages via
//!   `mpsc::Sender<SessionMessage>`. Uses `oneshot` for request-reply.
//! - `SessionMessage` (enum): One variant per operation.
//!
//! # Two mailboxes, one actor (ADR-0036 §8)
//!
//! The actor serves **two** independent `mpsc` channels and selects over both:
//!
//! - the **connection-lifecycle** mailbox (`SessionMessage`), sized for
//!   one-shot-per-meeting registration and per-connection add/remove;
//! - the **config-apply** mailbox (`ConfigApplyMessage`), carrying full
//!   forwarding-policy snapshots.
//!
//! §8 requires this: *"Config-apply does not route through the
//! connection-lifecycle mailbox. That mailbox is bounded and was sized when
//! registration was one-shot per meeting; a ten-second tick carrying full
//! policy is a different workload and must not starve connection handling."*
//!
//! Two channels rather than two actors, so the actor remains the **sole owner**
//! of all session state — there is no lock, and no ordering hazard between the
//! two workloads beyond the sequencing the single `select!` loop already
//! provides.
//!
//! # Client admission (story 4 MH-1, ADR-0039 §3/§5)
//!
//! There is no pending-before-registration state. A meeting's `media_dial`
//! verification key arrives with its registration ([`MeetingRegistration`]);
//! a dial for a meeting MH holds no key for is declined at accept, so nothing
//! is ever parked waiting for a `RegisterMeeting`. An admitted connection is
//! an entry in `active_connections` from [`SessionManagerHandle::admit_connection`]
//! (which enforces the per-`(meeting, sub)` cap on connections still awaiting
//! their bind) until it is removed; [`SessionManagerHandle::bind_connection`]
//! binds it in ONE actor turn that also re-checks the meeting is still held.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;

pub mod admission;
pub mod heartbeat;
pub mod owner_silence;
pub mod release;

use crate::auth::MediaDialKey;
use crate::drain::DrainWatch;
use crate::media::downlink::DownlinkSender;
use crate::media::edge_runtime::EdgeContext;
use crate::media::forward::EgressQueue;
use crate::observability::metrics::{
    self as mh_metrics, resolve_session_handles, McHeartbeatOutcome, McHeartbeatVerdict,
    MeetingTeardownOutcome, ReleaseClients, ReleaseTrigger, SessionMetricHandles,
    StreamAdmissionOutcome,
};
use crate::routing::{
    apply_refusal_of, ApplyAttempt, MeetingKey, MeetingPolicy, PolicyRejection, RoutingSnapshot,
    RoutingTable, SenderId,
};
pub use admission::StreamAdmission;
use admission::{AdmissionWindow, ThresholdCrossing, ThresholdLatch, ADMISSION_WINDOW_BUCKET};
use arc_swap::ArcSwap;
use heartbeat::{
    HeartbeatSchedule, HeartbeatSetup, OutboundBeat, SenderCommand, MAX_BEATS_PER_WAKE,
};
use owner_silence::{OwnerSilence, MAX_RELEASES_PER_WAKE};
use proto_gen::dark_tower::internal::v1::{MeetingHeartbeatRequest, ServingState};
use release::ReleaseKind;

/// Channel buffer size for the session manager actor mailbox.
///
/// Operations are fast `HashMap` lookups/inserts, so backpressure is unlikely.
/// Lower than MC's `MEETING_CHANNEL_BUFFER` (500) due to lower throughput.
pub(crate) const SESSION_CHANNEL_BUFFER: usize = 256;

/// Channel buffer size for the config-apply mailbox (ADR-0036 §8).
///
/// Deliberately NOT shared with [`SESSION_CHANNEL_BUFFER`], which was
/// calibrated for one-shot-per-meeting registration. This mailbox carries a
/// different workload: one full-policy snapshot per meeting per assignment
/// change (ADR-0039 §1 dropped the periodic re-assert cadence), against a
/// drain that is a `HashMap` rebuild, so this is sized to absorb a
/// synchronised burst — a migration registering many meetings at once —
/// rather than to buffer sustained overload.
///
/// Bounded on purpose. Unbounded would trade a visible `apply_failed` for
/// invisible memory growth, and the whole point of the §8 acknowledgement is
/// that a policy which did not take effect is *observable*.
pub(crate) const CONFIG_APPLY_CHANNEL_BUFFER: usize = 64;

// ---------------------------------------------------------------------------
// Public data types (unchanged)
// ---------------------------------------------------------------------------

/// Registration data for a meeting on this MH instance.
#[derive(Debug, Clone)]
pub struct MeetingRegistration {
    /// MC instance ID that registered this meeting.
    pub mc_id: String,
    /// MC gRPC endpoint for callbacks (`NotifyParticipant*`) and this
    /// meeting's heartbeats.
    pub mc_grpc_endpoint: String,
    /// This meeting's heartbeat interval, from
    /// `RegisterMeetingRequest.heartbeat_interval_ms` (never zero: a record
    /// reject). MH has no cadence config of its own.
    pub heartbeat_interval: Duration,
    /// When the meeting was registered.
    pub registered_at: Instant,
    /// The meeting's PUBLIC `media_dial` verification key
    /// (`RegisterMeetingRequest.media_dial_public_key`, ADR-0039 §5). Installed
    /// by the registration UPSERT, never by the policy apply, so a refused
    /// apply neither blocks nor rolls it back; the last record-valid
    /// registration's key wins (the "MH does not verify meeting ownership"
    /// residual). Its `Debug` renders no bytes.
    pub media_dial_key: MediaDialKey,
}

/// An admitted participant connection: from admission (credential verified)
/// until removal. Awaiting its bind while `is_bound` is false.
#[derive(Debug, Clone)]
pub struct ConnectionEntry {
    /// Unique connection identifier.
    pub connection_id: String,
    /// Participant ID (the verified `media_dial` token's `sub`).
    pub participant_id: String,
    /// When the connection was established.
    pub connected_at: Instant,
    /// Cancelling this closes the connection with `HANDLER_RELEASED`. A
    /// release fires it for every BOUND connection of the released meeting
    /// (story 2 R-20), and for connections still awaiting their bind only when
    /// the handler is leaving ([`ReleaseKind::closes_awaiting_bind`]). The
    /// connection task owns the other end and tears itself down. A child of
    /// the server shutdown token, so shutdown still reaches it.
    pub close: CancellationToken,
    /// Whether MC's bind answer has been applied. `false` from admission until
    /// [`SessionManagerHandle::bind_connection`] binds it: the entries with
    /// `false` ARE the connections counted against the per-`(meeting, sub)`
    /// pending cap, so the count cannot leak — every exit removes the entry.
    pub is_bound: bool,
}

/// The answer to [`SessionManagerHandle::admit_connection`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdmitOutcome {
    /// Inserted, awaiting its bind.
    Admitted,
    /// The meeting was released, or re-keyed, between the credential check and
    /// admission (the key that verified the token is no longer the meeting's):
    /// nothing inserted. The caller closes `DECLINED`.
    MeetingNotHeld,
    /// This `(meeting, sub)` already has the configured number of connections
    /// awaiting their bind: nothing inserted. The caller closes `DECLINED`
    /// and counts `declined_pending_cap`.
    PendingCapReached,
}

/// The answer to [`SessionManagerHandle::bind_connection`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BindOutcome {
    /// Bound and marked; the caller starts the media session.
    Bound,
    /// The meeting is no longer held, or this connection's entry is gone (the
    /// release removed it): nothing bound. The caller closes `DECLINED`.
    NotHeld,
    /// The ordinal is held by another participant ([`BindConflict`]).
    Conflict(BindConflict),
}

/// Whether the MC asking about a meeting is the one that registered it.
///
/// The ONE comparison behind both the register-path takeover WARN (detection)
/// and the `EndMeeting` reject (enforcement), so the two cannot drift on
/// trimming, case or empty-string handling.
///
/// BYTE-EXACT `==`, deliberately: no trimming, no case folding, no Unicode
/// normalisation — any of those widens the accepted set. And NOT a
/// constant-time compare: `mc_id` is self-asserted and not a secret
/// (`internal.proto`: "`mc_id` IS SELF-ASSERTED AND IS NOT AN AUTHORIZATION
/// CONTROL"), so a constant-time compare would misrepresent its trust level.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ownership {
    /// The caller's `mc_id` is the one that registered the meeting.
    SameMc,
    /// A different `mc_id` than the registering one.
    DifferentMc,
}

impl Ownership {
    /// Compare the registered `mc_id` with the caller's.
    #[must_use]
    pub fn of(registered_mc_id: &str, caller_mc_id: &str) -> Self {
        if registered_mc_id == caller_mc_id {
            Self::SameMc
        } else {
            Self::DifferentMc
        }
    }
}

/// Why a registration was refused before any state changed.
///
/// A typed refusal the gRPC boundary maps to a status, never a string threaded
/// out of the actor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegisterRefusal {
    /// A NEW meeting id while this handler already holds
    /// `MH_MAX_REGISTERED_MEETINGS` registrations (story 2 R-21).
    MeetingCapReached {
        /// Registrations held when the refusal was decided.
        held: usize,
        /// The configured cap.
        cap: usize,
    },
    /// The session actor is gone (shutdown, or a panicked task): NOTHING was
    /// recorded — in particular no `media_dial` key, so every dial for the
    /// meeting would be declined. Answered `UNAVAILABLE` so MC's RPC-failure
    /// path retries, never as a registration that silently did not happen.
    ActorUnavailable,
}

/// Why an `EndMeeting` could not be decided by the session actor. Neither
/// failure records a teardown outcome: the actor never decided anything.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndMeetingFailure {
    /// The actor is gone (channel closed) — shutdown, or a panicked task.
    ActorUnavailable,
    /// The actor did not reply within the bound.
    Timeout,
}

impl EndMeetingFailure {
    /// A bounded operator-facing reason for the log line.
    #[must_use]
    pub const fn reason(self) -> &'static str {
        match self {
            Self::ActorUnavailable => "session_actor_unavailable",
            Self::Timeout => "end_meeting_timeout",
        }
    }
}

/// Why a `GetMeetingRegistration` read could not be answered by the session
/// actor. Never collapsed into "not registered": a caller proving a meeting
/// ended must not read an unavailable handler as an empty one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegistrationQueryFailure {
    /// The actor is gone (channel closed) — shutdown, or a panicked task.
    ActorUnavailable,
    /// The actor did not reply within the bound.
    Timeout,
}

impl RegistrationQueryFailure {
    /// A bounded operator-facing reason for the log line.
    #[must_use]
    pub const fn reason(self) -> &'static str {
        match self {
            Self::ActorUnavailable => "session_actor_unavailable",
            Self::Timeout => "registration_query_timeout",
        }
    }
}

// ---------------------------------------------------------------------------
// Messages
// ---------------------------------------------------------------------------

/// Messages sent to `SessionManagerActor`.
///
/// Each variant corresponds to one public method on `SessionManagerHandle`.
/// Request-reply variants carry a `oneshot::Sender` for the response.
#[derive(Debug)]
enum SessionMessage {
    /// Register a meeting, or refuse it if a NEW meeting would exceed the
    /// registration cap.
    RegisterMeeting {
        meeting_id: String,
        registration: MeetingRegistration,
        /// The policy's validation reject, if any: the RECORD is upserted
        /// regardless, and this becomes the meeting's `apply_refusal`.
        policy_rejection: Option<PolicyRejection>,
        max_registered_meetings: usize,
        respond_to: oneshot::Sender<Result<(), RegisterRefusal>>,
    },
    /// Release a meeting (story 2 R-20). On the LIFECYCLE mailbox, not the
    /// config-apply one: teardown is lifecycle, and sharing a FIFO with
    /// `RegisterMeeting` orders the two.
    EndMeeting {
        meeting_id: String,
        mc_id: String,
        kind: ReleaseKind,
        respond_to: oneshot::Sender<MeetingTeardownOutcome>,
    },
    /// MC answered one of this meeting's heartbeats RELEASED (ADR-0039 §6),
    /// relayed by the sender task. The ids are the BEAT's, never the
    /// response's; `fence` is the registration the beat was built for.
    HeartbeatReleased {
        meeting_id: String,
        fence: u64,
        cause: i32,
    },
    /// MC answered one of this meeting's heartbeats OWNED: the owner
    /// communicated (owner-silence reset), but only if the beat was built for
    /// the registration that still holds the meeting (`fence`).
    HeartbeatOwned { meeting_id: String, fence: u64 },
    /// The drain deadline (story 4 MH-3): release every held meeting with
    /// [`ReleaseKind::DrainShed`] in ONE turn; replies with how many.
    ShedAll { respond_to: oneshot::Sender<usize> },
    /// Check if a meeting is registered.
    IsMeetingRegistered {
        meeting_id: String,
        respond_to: oneshot::Sender<bool>,
    },
    /// Get the MC gRPC endpoint for a registered meeting.
    GetMcEndpoint {
        meeting_id: String,
        respond_to: oneshot::Sender<Option<String>>,
    },
    /// The meeting's registered `media_dial` key, if it is held. Read-only:
    /// an unknown meeting creates nothing.
    MediaDialKey {
        meeting_id: String,
        respond_to: oneshot::Sender<Option<MediaDialKey>>,
    },
    /// Admit a verified connection under the per-`(meeting, sub)` cap.
    AdmitConnection {
        meeting_id: String,
        entry: ConnectionEntry,
        /// The registered key that verified the token.
        verified_key: MediaDialKey,
        max_awaiting_bind: usize,
        respond_to: oneshot::Sender<AdmitOutcome>,
    },
    /// Apply MC's bind answer: held-check, bind and mark in one turn.
    BindConnection {
        meeting_id: String,
        connection_id: String,
        sender: SenderId,
        respond_to: oneshot::Sender<BindOutcome>,
    },
    /// Remove an active connection by ID. Returns true if found.
    RemoveConnection {
        meeting_id: String,
        connection_id: String,
        respond_to: oneshot::Sender<bool>,
    },
    /// Get the total count of active connections across all meetings.
    ActiveConnectionCount { respond_to: oneshot::Sender<usize> },
}

/// Messages sent to the actor's **config-apply** mailbox (ADR-0036 §8).
///
/// Separate from [`SessionMessage`] by contract, not by convenience: policy
/// application must not contend with connection handling for mailbox capacity.
#[derive(Debug)]
enum ConfigApplyMessage {
    /// Install a validated forwarding policy, if its generation advances.
    ApplyPolicy {
        policy: Box<MeetingPolicy>,
        /// Aggregate egress-edge bound across all meetings on this handler.
        max_total_egress_edges: usize,
        respond_to: oneshot::Sender<ApplyOutcome>,
    },
}

/// Why a policy apply did not install.
///
/// Bounded `&'static str` reasons, never a metric label: `apply_failed` has
/// more than one cause with materially different remedies, and an operator
/// needs to tell "the actor is wedged or overloaded" from "policy volume hit
/// its bound" — but a generation value or a meeting id must never become a
/// series.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApplyFailure {
    /// The config-apply mailbox was full. The handler never blocks on it.
    MailboxFull,
    /// The actor did not reply within the configured bound.
    Timeout,
    /// The actor is gone (channel closed) — shutdown, or a panicked task.
    ActorUnavailable,
    /// Installing would exceed the handler's aggregate egress-edge bound.
    EdgeCapExceeded,
    /// Installing would take the handler's installed egress streams above its
    /// derived egress STREAM ceiling — a capacity refusal (story 2 R-19).
    StreamCeilingExceeded,
}

impl ApplyFailure {
    /// A bounded operator-facing reason for the log line.
    #[must_use]
    pub const fn reason(self) -> &'static str {
        match self {
            Self::MailboxFull => "config_apply_mailbox_full",
            Self::Timeout => "config_apply_timeout",
            Self::ActorUnavailable => "session_actor_unavailable",
            Self::EdgeCapExceeded => "total_egress_edge_cap_exceeded",
            Self::StreamCeilingExceeded => "egress_stream_ceiling_exceeded",
        }
    }
}

/// What the actor did with a policy.
///
/// Deliberately does **not** carry the applied generation. That value has a
/// single source — a read of the live routing snapshot — so that echoing the
/// *received* generation is not a line anyone can write. See
/// [`SessionManagerHandle::routing_snapshot`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApplyOutcome {
    /// The live forward path reflects this generation. Covers both a fresh
    /// install and an idempotent re-assert of an already-installed generation
    /// (which performs no swap).
    Applied,
    /// Nothing was installed because the policy is older than this handler's
    /// state for the meeting: either its generation is below the installed
    /// one (reordered or retried delivery must not roll policy back), or its
    /// meeting is no longer registered here because an `EndMeeting` released
    /// it after this apply was queued (see the released-meeting guard at the
    /// top of `handle_config_apply`). The two share a value because they share
    /// a remedy: none, the handler is already ahead of the policy.
    RejectedStale,
    /// Nothing was installed; the prior generation stays live.
    Failed(ApplyFailure),
}

// ---------------------------------------------------------------------------
// Actor (task)
// ---------------------------------------------------------------------------

/// Internal state owned exclusively by the actor. No `Arc`, no `RwLock`.
#[derive(Debug, Default)]
struct SessionState {
    /// Registered meetings: `meeting_id` -> registration data.
    registered_meetings: HashMap<String, MeetingRegistration>,
    /// Admitted connections: `meeting_id` -> (`participant_id` -> connections).
    active_connections: HashMap<String, HashMap<String, Vec<ConnectionEntry>>>,
}

/// Actor that owns session state and processes messages sequentially.
///
/// Spawned by [`SessionManagerHandle::new_for_tests`] and [`SessionManagerHandle::with_edge_context`]. Runs until all senders are dropped
/// (channel closed), which happens naturally during shutdown.
pub struct SessionManagerActor {
    receiver: mpsc::Receiver<SessionMessage>,
    config_receiver: mpsc::Receiver<ConfigApplyMessage>,
    state: SessionState,
    /// The same registry the handle exposes: the actor claims ordinals in
    /// [`Self::handle_bind_connection`], atomically with the held-check.
    sender_bindings: Arc<SenderBindings>,
    routing: Arc<RoutingTable>,
    /// The derived stream ceiling and the ratio threshold (story 2 R-19).
    admission: StreamAdmission,
    /// Sliding window the rejection ratio is computed over.
    admission_window: AdmissionWindow,
    /// Edge-triggered reader of the rejection-ratio threshold (log only).
    threshold_latch: ThresholdLatch,
    /// Admission, occupancy and teardown handles, resolved once at
    /// construction.
    metrics: SessionMetricHandles,
    /// The per-meeting MH -> MC heartbeat (story 4 MH-2). `None` only for
    /// test actors built without a sink: then no beat is ever built.
    heartbeat: Option<HeartbeatRuntime>,
    /// How many meetings are held, for the drain coordinator's "holds
    /// nothing" wait (`crate::drain`). Sent next to every registered-count
    /// publish ([`Self::publish_held`]).
    held: watch::Sender<usize>,
}

/// The actor's heartbeat half: the schedule and where beats go.
#[derive(Debug)]
struct HeartbeatRuntime {
    handler_id: String,
    commands: mpsc::Sender<SenderCommand>,
    schedule: HeartbeatSchedule,
    /// Consecutive `dropped_queue_full` beats, for transition-only logging.
    queue_full_streak: u64,
    /// The sender task's queue was found closed (logged once, loudly).
    sender_gone_logged: bool,
    /// The process drain state (story 4 MH-3): DRAINING beats while `Some`.
    drain: DrainWatch,
    /// Per-meeting owner-silence timers (story 4 MH-3, ADR-0039 §6). Part of
    /// the heartbeat half because OWNED verdicts are what reset it: an actor
    /// with no heartbeat sink could never be reset, so it has none.
    owner_silence: OwnerSilence,
}

impl SessionManagerActor {
    fn new(
        receiver: mpsc::Receiver<SessionMessage>,
        config_receiver: mpsc::Receiver<ConfigApplyMessage>,
        routing: Arc<RoutingTable>,
        sender_bindings: Arc<SenderBindings>,
        admission: StreamAdmission,
        heartbeat: Option<HeartbeatSetup>,
        held: watch::Sender<usize>,
    ) -> Self {
        let metrics = resolve_session_handles();
        // Both gauges exist from construction — never lazily on first
        // decision/install. A gauge-to-gauge alert whose left-hand series is
        // absent cannot fire, and `mh-media.json`'s "an empty panel means
        // healthy, because MH registers eagerly" rests on this.
        metrics.publish_rejection_ratio(0.0);
        metrics.publish_egress_edges(routing.load().total_edges());
        metrics.publish_stream_sources_declared(routing.stream_sources_declared());
        // The state is empty at construction; published anyway so the series
        // is present-at-0 from boot rather than appearing on first register.
        metrics.publish_registered_meetings(0);
        metrics.publish_meetings_without_clients(0);
        Self {
            receiver,
            config_receiver,
            state: SessionState::default(),
            sender_bindings,
            routing,
            admission,
            admission_window: AdmissionWindow::new(),
            threshold_latch: ThresholdLatch::default(),
            metrics,
            heartbeat: heartbeat.map(|setup| HeartbeatRuntime {
                handler_id: setup.handler_id,
                commands: setup.commands,
                schedule: HeartbeatSchedule::new(setup.rng),
                queue_full_streak: 0,
                sender_gone_logged: false,
                drain: setup.drain,
                owner_silence: OwnerSilence::new(setup.owner_silence_timeout),
            }),
            held,
        }
    }

    /// Main run loop. Selects over both mailboxes, plus the admission-window
    /// rotation tick, until both mailboxes close.
    ///
    /// The tick arm is always ready eventually, so the old `else => break`
    /// (which fires only when EVERY arm is disabled) would never run and the
    /// actor would outlive shutdown. Explicit open-flags instead: a mailbox arm
    /// is disabled once its channel returns `None`, and the loop condition —
    /// not the tick — decides termination, so the loop still ends exactly when
    /// both channels are closed.
    pub async fn run(mut self) {
        let mut lifecycle_open = true;
        let mut config_open = true;
        // First tick one bucket from now (an `interval` fires immediately).
        let mut rotation = tokio::time::interval_at(
            tokio::time::Instant::now() + ADMISSION_WINDOW_BUCKET,
            ADMISSION_WINDOW_BUCKET,
        );
        // DEFAULT `Burst` missed-tick behaviour, deliberately — do not set
        // `Skip`. Under `Skip`, ticks missed while the actor is busy are
        // discarded, so a 60 s stall rotates ONCE instead of six times and data
        // that should have aged out stays in the window: the effective window
        // stretches past its documented five minutes exactly when the actor is
        // under load, which is when the ratio matters. `Burst` catches up, and
        // catching up is cheap (`rotate` clears one small struct; the latch is
        // edge-triggered, so a burst logs at most one line).
        // The drain state (story 4 MH-3): its own receiver, so `changed()` can
        // be awaited while `build_beat` reads the runtime's copy. Disabled
        // once the sender is gone (or when there is no heartbeat sink).
        let mut drain_rx = self.heartbeat.as_ref().map(|hb| hb.drain.clone());
        while lifecycle_open || config_open {
            // The heartbeat arm's deadline: the earliest per-meeting due
            // instant. Disabled (never polled) when nothing is scheduled or
            // there is no sink, so an empty schedule is not a busy loop.
            let next_beat = self
                .heartbeat
                .as_ref()
                .and_then(|hb| hb.schedule.earliest());
            // The owner-silence arm: disabled when no meeting is tracked.
            let next_silence = self
                .heartbeat
                .as_ref()
                .and_then(|hb| hb.owner_silence.earliest());
            tokio::select! {
                msg = self.receiver.recv(), if lifecycle_open => match msg {
                    Some(msg) => self.handle_message(msg),
                    None => lifecycle_open = false,
                },
                msg = self.config_receiver.recv(), if config_open => match msg {
                    Some(msg) => self.handle_config_apply(msg),
                    None => config_open = false,
                },
                _ = rotation.tick() => {
                    self.admission_window.rotate();
                    self.publish_admission_ratio();
                    // The pending-edge gauges (story 3 R-4): tick-sampled
                    // here, the single writer, never per frame.
                    self.routing.publish_pending(tokio::time::Instant::now());
                    self.publish_meetings_without_clients();
                }
                () = sleep_until_or_never(next_beat), if next_beat.is_some() => {
                    self.emit_due_beats(tokio::time::Instant::now());
                }
                () = sleep_until_or_never(next_silence), if next_silence.is_some() => {
                    self.release_silent_owners(tokio::time::Instant::now());
                }
                changed = drain_changed(&mut drain_rx), if drain_rx.is_some() => {
                    if changed {
                        self.enter_drain(tokio::time::Instant::now());
                    } else {
                        drain_rx = None;
                    }
                }
            }
        }
        tracing::debug!(
            target: "mh.session",
            "SessionManagerActor stopped (both mailboxes closed)"
        );
    }

    /// Apply a validated forwarding policy (ADR-0036 §8).
    ///
    /// # Generation semantics
    ///
    /// ```text
    /// generation <  installed -> RejectedStale ; NO swap
    /// generation == installed -> Applied       ; NO swap (idempotent re-assert)
    /// generation >  installed -> Applied       ; exactly one swap
    ///                            (or Failed, prior generation stays live)
    /// ```
    ///
    /// Generation `0` never reaches here: it is short-circuited at the handler,
    /// which owns the ordering constraint that keeps its rejection out of this
    /// story.
    ///
    /// **The equal case performs no swap.** §8 derives the generation from the
    /// assignment computation's *output change*, so unchanged policy carries the
    /// same number and MH no-ops. Without that, every identical re-send (a
    /// retried push, MC re-publishing to a lagging handler) would churn the
    /// snapshot — media glitches wearing a configuration disguise.
    fn handle_config_apply(&mut self, msg: ConfigApplyMessage) {
        let ConfigApplyMessage::ApplyPolicy {
            policy,
            max_total_egress_edges,
            respond_to,
        } = msg;

        // RELEASED-MEETING GUARD (story 2 R-20). This must be the FIRST branch:
        // after a release the generation reads 0, so a late apply would
        // otherwise land in the generation-advancing arm and install. See
        // `refuse_apply_for_released_meeting`.
        let Some(respond_to) = self.refuse_apply_for_released_meeting(&policy, respond_to) else {
            return;
        };

        let snapshot = self.routing.load();
        let installed = snapshot.generation_for(&policy.meeting);
        let projected_total_edges = snapshot.projected_total_edges(&policy);

        let outcome = if policy.generation < installed {
            tracing::warn!(
                target: "mh.session.policy",
                key_custody = common::observability::labels::KEY_CUSTODY_OPERATOR,
                installed_generation = installed,
                received_generation = policy.generation,
                "Ignoring stale policy generation; live forward path is unchanged"
            );
            ApplyOutcome::RejectedStale
        } else if policy.generation == installed {
            // Contract-violation detector. §8 guarantees an unchanged
            // generation means unchanged policy, but nothing on this side can
            // enforce that on MC, so a divergence is worth a loud line. The
            // no-op stands either way: honouring the generation is what makes
            // the steady state silent, and applying here would churn the data
            // plane on every identical re-send.
            //
            // Counts only. Logging WHICH edges differ would put sender ids,
            // slot ids and egress stream ids in the log — the per-stream
            // identity ADR-0036 §11 bars, and the back door that opened when
            // StreamTelemetry was deleted.
            //
            // The declared source streams are part of that policy
            // (`internal.proto` field 8: any change to them — a disposition
            // included — IS an assignment-output change and MUST advance the
            // generation), so a mute, unmute or client-mute toggle re-sent at
            // an unchanged generation is exactly the contract violation this
            // detects — and exactly the one that silently never takes effect.
            // Counts only, never which sender or stream.
            if let Some(current) = snapshot.routes_for(&policy.meeting) {
                if current.edges() != policy.edges.as_slice()
                    || !current.declarations_match(&policy.declarations)
                {
                    tracing::warn!(
                        target: "mh.session.policy",
                        key_custody = common::observability::labels::KEY_CUSTODY_OPERATOR,
                        generation = policy.generation,
                        installed_edge_count = current.edge_count(),
                        received_edge_count = policy.edges.len(),
                        installed_source_stream_count = current.declared_count(),
                        received_source_stream_count = policy.declarations.declared_count(),
                        "Re-assert at an unchanged policy_generation carries DIFFERENT policy; \
                         honouring the generation and not swapping (ADR-0036 §8). MC's \
                         generation must derive from assignment-output change"
                    );
                }
            }
            ApplyOutcome::Applied
        } else if projected_total_edges > self.admission.stream_ceiling {
            // EGRESS STREAM ADMISSION (story 2 R-19; ADR-0036 §11) — the HARD
            // backstop behind GC's soft placement filter. A capacity check,
            // separate from the resource guard below and first in order.
            //
            // Unit: `projected_total_edges` counts EGRESS STREAMS — one
            // `EgressEdge` per `egress_stream_id`, its `candidates` being the
            // sources eligible to fill that one stream — summed over every
            // meeting on this handler, via the same `projected_total_edges`
            // the edge bound and `with_policy` use (no second accounting). The
            // same unit as `max_streams` advertised to GC and as
            // `mh_media_egress_edges`.
            //
            // All-or-none: no swap, prior generation stays live. Reached only
            // by a generation-ADVANCING apply: stale and equal-generation
            // re-asserts short-circuit above, so an idempotent re-assert on a
            // full handler can never trip a capacity refusal.
            //
            // The WARN names the CONDITION and points at the recovery; it does not
            // carry the restart command. Deployment names and the namespace are
            // infra topology (CLAUDE.md: keep it out of application code), and a
            // restated command goes stale silently — it would name two handlers
            // the day a third exists, so the recovery half-works and the ratchet
            // persists on the unnamed pod. `docs/TODO.md` records the same
            // "point, don't restate" ruling from a prior cert-rotation incident.
            //
            // RATCHET: MH releases an ended meeting's streams when its MC calls
            // `EndMeeting` (story 2 R-20). MC begins calling it in story 2 task
            // 12; before that, and ALWAYS for a meeting whose MC dies without
            // calling it, the streams stay held until the pod restarts.
            // Ordinary departures re-push shrinking policies and do release.
            // `installed_meeting_count` / `installed_total_streams` answer "one
            // fat policy, or accumulated dead meetings?" from this line alone;
            // both are identity-free aggregates.
            self.record_admission(StreamAdmissionOutcome::RejectedStreamCeiling);
            tracing::warn!(
                target: "mh.session.policy",
                key_custody = common::observability::labels::KEY_CUSTODY_OPERATOR,
                reason = ApplyFailure::StreamCeilingExceeded.reason(),
                installed_generation = installed,
                received_generation = policy.generation,
                projected_total_streams = projected_total_edges,
                installed_total_streams = snapshot.total_edges(),
                installed_meeting_count = snapshot.meeting_count(),
                stream_ceiling = self.admission.stream_ceiling,
                "Egress stream admission refused: projected streams exceed this handler's \
                 stream ceiling; prior generation stays live. If installed streams sit at the \
                 ceiling with no live meeting behind them, that is the ratchet (streams held by \
                 meetings that ended without an EndMeeting): see 'The ratchet' in \
                 docs/observability/metrics/mh-service.md"
            );
            ApplyOutcome::Failed(ApplyFailure::StreamCeilingExceeded)
        } else if projected_total_edges > max_total_egress_edges {
            // DEFENSE-IN-DEPTH BACKSTOP, unreachable while config load's
            // invariant holds: `from_vars` refuses a stream ceiling above
            // `MH_MAX_TOTAL_EGRESS_EDGES`
            // (`ConfigError::EgressStreamCeilingExceedsEdgeBound`), so any
            // projection over this bound is already over the ceiling and was
            // refused above. Kept honest by that boot test AND by the
            // deliberately-labelled backstop tests that build an actor whose
            // ceiling sits above the edge bound (`mh_service` tests,
            // `apply_failure_does_not_advance_the_acknowledged_generation` and
            // `reassert_at_the_aggregate_bound_does_not_double_count_itself`).
            // The admission decision was "admitted" — the resource guard, not
            // capacity, refuses. That counting choice is itself held up by the
            // boot invariant: were `EgressStreamCeilingExceedsEdgeBound` ever
            // relaxed, this arm would become reachable and every refusal here
            // would inflate the ratio's DENOMINATOR, suppressing the rejection
            // signal exactly while the handler refuses. Revisit this line if
            // that invariant is ever loosened.
            self.record_admission(StreamAdmissionOutcome::Admitted);
            // Aggregate resource-exhaustion guard, NOT a capacity figure and
            // never advertised to GC. All-or-none: no swap, prior generation
            // stays live, so the forward path reflects N-1 rather than neither.
            //
            // `installed_meeting_count` and `installed_total_edges` are here
            // because this bound can RATCHET: a meeting's edges are released by
            // it re-asserting a smaller policy or by its MC calling `EndMeeting`
            // (story 2 R-20), and a meeting whose MC never COMPLETES
            // `EndMeeting` (an MC that crashes or is killed mid-teardown, whose
            // `EndMeeting` exhausts its retries or reaches an MH predating the
            // RPC, or that is rolled back to a build predating teardown) keeps
            // them until the pod restarts (`docs/TODO.md`, "A meeting whose MC
            // never sends `EndMeeting` is never reclaimed"). The one question an
            // operator has on seeing this line is "is this one fat policy, or
            // accumulated dead meetings?", and only
            // these two counts answer it. Both are bounded aggregates carrying
            // no identity.
            tracing::warn!(
                target: "mh.session.policy",
                key_custody = common::observability::labels::KEY_CUSTODY_OPERATOR,
                reason = ApplyFailure::EdgeCapExceeded.reason(),
                installed_generation = installed,
                received_generation = policy.generation,
                projected_total_edges,
                installed_total_edges = snapshot.total_edges(),
                installed_meeting_count = snapshot.meeting_count(),
                max_total_egress_edges,
                "Policy apply refused; prior generation stays live"
            );
            ApplyOutcome::Failed(ApplyFailure::EdgeCapExceeded)
        } else {
            self.record_admission(StreamAdmissionOutcome::Admitted);
            self.routing.install(&policy);
            self.metrics
                .publish_egress_edges(self.routing.load().total_edges());
            self.metrics
                .publish_stream_sources_declared(self.routing.stream_sources_declared());
            tracing::info!(
                target: "mh.session.policy",
                key_custody = common::observability::labels::KEY_CUSTODY_OPERATOR,
                previous_generation = installed,
                applied_generation = policy.generation,
                edge_count = policy.edges.len(),
                "Forwarding policy applied"
            );
            ApplyOutcome::Applied
        };

        // The heartbeat's `apply_refusal` reflects this, the latest apply
        // attempt (ADR-0039 §1), through the one projection.
        if let Some(hb) = self.heartbeat.as_mut() {
            hb.schedule.apply_refusal_effect(
                policy.meeting.as_str(),
                apply_refusal_of(ApplyAttempt::Decided(outcome)),
            );
        }
        let _ = respond_to.send(outcome);
    }

    /// The released-meeting guard (story 2 R-20). Returns `respond_to` when the
    /// policy's meeting is registered, so the caller goes on to decide the
    /// apply. Otherwise it refuses: installs nothing, counts, replies
    /// `RejectedStale`, logs, and returns `None`.
    ///
    /// # Why it exists
    ///
    /// The registration upsert and the apply travel on DIFFERENT mailboxes
    /// (lifecycle vs config-apply), and `run` selects between the two with no
    /// ordering. So an apply that `RegisterMeeting` queued can still be waiting
    /// when that RPC's `MH_POLICY_APPLY_TIMEOUT_MS` expires. The RPC then
    /// returns (counted `apply_failed`, from `Failed(Timeout)`), MC counts the
    /// attempt as returned, quiesces, and sends `EndMeeting`, and the release
    /// can run BEFORE the queued apply. Release forgets the meeting's generation
    /// (0), so without this check the stale apply would land in the
    /// generation-advancing arm and install routes and edge budget for a
    /// meeting with NO registration. Nothing could ever release that: a later
    /// `EndMeeting` takes the unknown-meeting arm. This is the invariant
    /// `handle_end_meeting`'s `debug_assert` states ("routes cannot exist without
    /// a registration"), and this check is what makes it hold.
    ///
    /// In order it cannot fire: every apply follows its own registration's
    /// upsert, and a foreign `mc_id`'s `EndMeeting` is refused. It fires only
    /// when a release lands between an apply being queued and being run.
    ///
    /// # Coverage, stated narrowly
    ///
    /// This refuses an apply whose registration upsert landed BEFORE the
    /// release (Race A). It does NOT, and cannot, refuse a registration whose
    /// upsert lands AFTER the release (Race B): that upsert re-registers the
    /// meeting, so its apply is indistinguishable from a live meeting's and is
    /// correctly installed. Race B is ordered MC-side instead (MC's teardown
    /// waits one further attempt window on a quiesce timeout before sending
    /// `EndMeeting`). That ordering relies on tonic cancelling this handler's
    /// server task when the client drops the request, a foreign property with
    /// no in-tree control. So Race B is ORDERED, not closed; a late registration
    /// that does land is fenced by MC's RELEASED answer to its first heartbeat
    /// (ADR-0039 §6; there is no periodic re-assert any more).
    ///
    /// # Observability
    ///
    /// In the case this exists for, the refusal is NOT on
    /// `mh_media_policy_applies_total`. That metric is recorded only by the
    /// gRPC handler, which already returned (and counted `apply_failed`) before
    /// this ran, so the reply goes to a dropped receiver. It is counted HERE
    /// instead, on its own series, `mh_media_released_meeting_apply_refusals_total`, on
    /// every refusal: a control whose firing is invisible cannot be told apart
    /// from one never reached. It is a separate series, not a value of the
    /// policy-apply family, because it is a second terminal event for one
    /// registration, recorded by a different component at a different time
    /// (see `SessionMetricHandles::record_released_meeting_apply_refusal`). The WARN
    /// carries the correlation detail; `reply_delivered = false` identifies
    /// Race A. When the reply IS delivered (a release inside one live RPC), the
    /// handler ALSO counts `rejected_stale`; the two are not disjoint.
    ///
    /// Not an admission decision: nothing was projected, so nothing is
    /// recorded in the admission window, the same as the stale and equal arms
    /// of `handle_config_apply`.
    fn refuse_apply_for_released_meeting(
        &mut self,
        policy: &MeetingPolicy,
        respond_to: oneshot::Sender<ApplyOutcome>,
    ) -> Option<oneshot::Sender<ApplyOutcome>> {
        if self
            .state
            .registered_meetings
            .contains_key(policy.meeting.as_str())
        {
            return Some(respond_to);
        }
        self.metrics.record_released_meeting_apply_refusal();
        let reply_delivered = respond_to.send(ApplyOutcome::RejectedStale).is_ok();
        tracing::warn!(
            target: "mh.session.policy",
            key_custody = common::observability::labels::KEY_CUSTODY_OPERATOR,
            meeting_id = %policy.meeting.as_str(),
            received_generation = policy.generation,
            reply_delivered,
            "Policy not installed: its meeting is not registered on this handler \
             (released by EndMeeting after this apply was queued); nothing installed"
        );
        None
    }

    /// Count one admission decision, update the window, republish the ratio.
    fn record_admission(&mut self, outcome: StreamAdmissionOutcome) {
        self.metrics.record(outcome);
        self.admission_window.record(outcome);
        self.publish_admission_ratio();
    }

    /// Publish the windowed rejection ratio and feed the threshold latch.
    ///
    /// The log line is a debugging BREADCRUMB; the Prometheus alert on the
    /// ratio and threshold gauges is authoritative for paging, and the two may
    /// disagree at the edges (the alert has its own `for:` and denominator
    /// guard).
    fn publish_admission_ratio(&mut self) {
        let ratio = self.admission_window.ratio();
        let decisions = self.admission_window.decisions();
        self.metrics.publish_rejection_ratio(ratio);
        let threshold = self.admission.rejection_ratio_threshold;
        let installed_total_streams = self.routing.load().total_edges();
        match self.threshold_latch.observe(ratio, decisions, threshold) {
            Some(ThresholdCrossing::Exceeded) => tracing::warn!(
                target: "mh.session.policy",
                key_custody = common::observability::labels::KEY_CUSTODY_OPERATOR,
                rejection_ratio = ratio,
                rejection_ratio_threshold = threshold,
                window_decisions = decisions,
                installed_total_streams,
                stream_ceiling = self.admission.stream_ceiling,
                "Egress stream admission rejection ratio above threshold (debugging \
                 breadcrumb; the alert is authoritative)"
            ),
            // `installed_total_streams` and `stream_ceiling` are on this line so
            // it cannot be misread as an all-clear. The latch also re-arms when
            // the window EMPTIES — MC stopped offering, not the handler
            // recovering — so "recovered, window_decisions=0,
            // installed_total_streams == stream_ceiling" is a still-full (idle
            // or ratcheted) handler, and says so from this one line.
            Some(ThresholdCrossing::Recovered) => tracing::info!(
                target: "mh.session.policy",
                key_custody = common::observability::labels::KEY_CUSTODY_OPERATOR,
                rejection_ratio = ratio,
                rejection_ratio_threshold = threshold,
                window_decisions = decisions,
                installed_total_streams,
                stream_ceiling = self.admission.stream_ceiling,
                "Egress stream admission rejection ratio back below threshold (if \
                 window_decisions is 0 this only means nothing was offered; compare \
                 installed_total_streams with stream_ceiling)"
            ),
            None => {}
        }
    }

    #[expect(
        clippy::too_many_lines,
        reason = "a pure dispatch: one arm per SessionMessage variant"
    )]
    fn handle_message(&mut self, msg: SessionMessage) {
        match msg {
            SessionMessage::RegisterMeeting {
                meeting_id,
                registration,
                policy_rejection,
                max_registered_meetings,
                respond_to,
            } => {
                // Every gauge publish happens INSIDE the handler, i.e. before
                // this send. A caller reading the gauge after the reply must see
                // the moved value; do not move a publish after the send.
                let result = self.handle_register_meeting(
                    meeting_id,
                    registration,
                    policy_rejection,
                    max_registered_meetings,
                );
                let _ = respond_to.send(result);
            }
            SessionMessage::EndMeeting {
                meeting_id,
                mc_id,
                kind,
                respond_to,
            } => {
                // Same ordering rule: the release republishes the gauges before
                // this reply is sent.
                let outcome = self.handle_end_meeting(&meeting_id, &mc_id, kind);
                let _ = respond_to.send(outcome);
            }
            SessionMessage::HeartbeatReleased {
                meeting_id,
                fence,
                cause,
            } => self.handle_heartbeat_released(&meeting_id, fence, cause),
            SessionMessage::HeartbeatOwned { meeting_id, fence } => {
                self.handle_heartbeat_owned(&meeting_id, fence);
            }
            SessionMessage::ShedAll { respond_to } => {
                let shed = self.handle_shed_all();
                let _ = respond_to.send(shed);
            }
            SessionMessage::IsMeetingRegistered {
                meeting_id,
                respond_to,
            } => {
                let result = self.state.registered_meetings.contains_key(&meeting_id);
                let _ = respond_to.send(result);
            }
            SessionMessage::GetMcEndpoint {
                meeting_id,
                respond_to,
            } => {
                let result = self
                    .state
                    .registered_meetings
                    .get(&meeting_id)
                    .map(|r| r.mc_grpc_endpoint.clone());
                let _ = respond_to.send(result);
            }
            SessionMessage::MediaDialKey {
                meeting_id,
                respond_to,
            } => {
                let key = self
                    .state
                    .registered_meetings
                    .get(&meeting_id)
                    .map(|r| r.media_dial_key);
                let _ = respond_to.send(key);
            }
            SessionMessage::AdmitConnection {
                meeting_id,
                entry,
                verified_key,
                max_awaiting_bind,
                respond_to,
            } => {
                let outcome = self.handle_admit_connection(
                    meeting_id,
                    entry,
                    verified_key,
                    max_awaiting_bind,
                );
                let _ = respond_to.send(outcome);
            }
            SessionMessage::BindConnection {
                meeting_id,
                connection_id,
                sender,
                respond_to,
            } => {
                let outcome = self.handle_bind_connection(&meeting_id, &connection_id, sender);
                let _ = respond_to.send(outcome);
            }
            SessionMessage::RemoveConnection {
                meeting_id,
                connection_id,
                respond_to,
            } => {
                let result = self.handle_remove_connection(&meeting_id, &connection_id);
                let _ = respond_to.send(result);
            }
            SessionMessage::ActiveConnectionCount { respond_to } => {
                let count = self
                    .state
                    .active_connections
                    .values()
                    .flat_map(|m| m.values())
                    .map(Vec::len)
                    .sum();
                let _ = respond_to.send(count);
            }
        }
    }

    /// Register (upsert) a meeting's record.
    ///
    /// This runs sequentially inside the actor, eliminating the TOCTOU race
    /// that existed with `Arc<RwLock<SessionState>>` — and it is why the
    /// registration cap is checked HERE, atomically with the insert, rather
    /// than by a caller that read the count first.
    #[expect(
        clippy::needless_pass_by_value,
        reason = "meeting_id is used as owned key in insert/entry calls; &str would require .to_string() at each site"
    )]
    fn handle_register_meeting(
        &mut self,
        meeting_id: String,
        registration: MeetingRegistration,
        policy_rejection: Option<PolicyRejection>,
        max_registered_meetings: usize,
    ) -> Result<(), RegisterRefusal> {
        // An ordinary re-assert and a change of OWNING MC are the same insert,
        // and before this they were also the same INFO line. They are not the
        // same event, and the generation ratchet is why: `handle_config_apply`
        // refuses anything below the installed generation, so a registration
        // from a different MC carrying a high `policy_generation` wedges every
        // subsequent re-assert from the owning MC onto `rejected_stale` —
        // while `accepted: true` and `mh_grpc_requests_total{method="register_meeting",status="success"}`
        // both stay green. (`EndMeeting` is now the in-process recovery; see the
        // runbook's ownership-reject arm.)
        //
        // MH cannot decide here whether that is an attack or a legitimate MC
        // failover: `MhAuthLayer` authorizes on scope and `service_type` only
        // and binds no caller to a `meeting_id`, so both look identical on the
        // wire. So registration stays an OVERWRITE — failover semantics are
        // untouched: a legitimate new owner re-registers first, taking over
        // `mc_id`, and may then release. What lands here is the DETECTION half,
        // through the same [`Ownership`] comparison `EndMeeting` enforces on.
        //
        // `mc_id` is safe as a field — a bounded service identity the handler
        // already length-caps and already logs — unlike the per-stream
        // identities ADR-0036 §11 bars. The field names match the
        // `EndMeeting` reject's so one search covers both events.
        match self.state.registered_meetings.get(&meeting_id) {
            Some(existing)
                if Ownership::of(&existing.mc_id, &registration.mc_id)
                    == Ownership::DifferentMc =>
            {
                tracing::warn!(
                    target: "mh.session",
                    key_custody = common::observability::labels::KEY_CUSTODY_OPERATOR,
                    meeting_id = %meeting_id,
                    registered_mc_id = %existing.mc_id,
                    caller_mc_id = %registration.mc_id,
                    "Meeting registration taken over by a DIFFERENT MC; MH does not \
                     verify meeting ownership, and the installed policy generation \
                     never moves back down"
                );
            }
            Some(existing) => {
                tracing::info!(
                    target: "mh.session",
                    meeting_id = %meeting_id,
                    "Overwriting existing meeting registration"
                );
                // DETECTION ONLY (ADR-0039 §5; docs/TODO.md "MH does not verify
                // meeting ownership"): MC never rotates a meeting's dial key
                // within its meeting actor, so the SAME MC re-registering with
                // a DIFFERENT key is anomalous by construction. The upsert
                // proceeds regardless — the last record-valid registration's
                // key wins. No key bytes, fingerprint or prefix is logged.
                if existing.media_dial_key != registration.media_dial_key {
                    tracing::warn!(
                        target: "mh.session",
                        key_custody = common::observability::labels::KEY_CUSTODY_OPERATOR,
                        meeting_id = %meeting_id,
                        registered_mc_id = %existing.mc_id,
                        caller_mc_id = %registration.mc_id,
                        media_dial_key_changed = true,
                        "Meeting re-registered by the SAME MC with a DIFFERENT media_dial key; \
                         MC never rotates it within a meeting, and MH does not verify meeting \
                         ownership. The new key is installed"
                    );
                }
            }
            // A NEW meeting id: the only case the registration cap applies to.
            // A re-registration of a held meeting is never refused — refusing
            // it would stop a full handler accepting policy for meetings it is
            // already serving, a blackhole caused by the resource guard itself.
            None if self.state.registered_meetings.len() >= max_registered_meetings => {
                let held = self.state.registered_meetings.len();
                tracing::warn!(
                    target: "mh.session",
                    key_custody = common::observability::labels::KEY_CUSTODY_OPERATOR,
                    registered_meetings = held,
                    max_registered_meetings,
                    "Refusing a NEW meeting registration: this handler holds \
                     MH_MAX_REGISTERED_MEETINGS registrations (a resource guard, not \
                     capacity). Held registrations are released only by EndMeeting; \
                     see the meeting-cap arm in docs/runbooks/mh-incident-response.md"
                );
                return Err(RegisterRefusal::MeetingCapReached {
                    held,
                    cap: max_registered_meetings,
                });
            }
            None => {}
        }

        // The heartbeat schedule starts HERE, at the record upsert — not at
        // the first successful apply (ADR-0039 §1).
        self.schedule_heartbeats(&meeting_id, &registration, policy_rejection);
        let previous = self
            .state
            .registered_meetings
            .insert(meeting_id.clone(), registration);
        if let Some(previous) = previous {
            self.evict_endpoint_if_unreferenced(previous.mc_grpc_endpoint);
        }
        // Owner-silence reset site 1 of 2 (`owner_silence` allow-list): the
        // record upsert SUCCEEDED, so the meeting's record now holds this
        // caller's `mc_id` — the owner (or, on a takeover, the new owner)
        // communicated. A record-invalid request never reaches the actor.
        self.note_owner_contact(&meeting_id);
        self.publish_held();
        Ok(())
    }

    /// Release a meeting (story 2 R-20; story 4 MH-2; semantics normative on
    /// `EndMeetingRequest` in `proto/dark_tower/internal/v1/internal.proto`).
    ///
    /// THE one release path: `EndMeeting(cause)` and a RELEASED heartbeat
    /// verdict both land here (the verdict with the REGISTERED `mc_id`, so the
    /// ownership check below holds trivially and is kept). Unconditional BY
    /// MEETING ID, with no generation, by contract.
    ///
    /// STORY-2 ASSUMPTION this rests on: MC stops every `RegisterMeeting` push
    /// for the meeting before calling `EndMeeting` (the quiesce rule stated on
    /// `EndMeetingRequest`, which is the source of truth — not restated here).
    /// MH cannot enforce the quiesce itself, but it does close one half of its
    /// deadline residual. An apply that a registration queued BEFORE this
    /// release, and that runs after it (the RPC having already timed out), is
    /// REFUSED at apply time: the meeting is no longer registered. See the
    /// released-meeting guard at the top of `handle_config_apply`, counted on
    /// `mh_media_released_meeting_apply_refusals_total`. The other half is NOT closed
    /// here: a registration whose upsert lands AFTER this release
    /// re-registers the meeting, and its apply is then indistinguishable from
    /// a live meeting's. MC orders that one (its teardown waits one further
    /// attempt window on a quiesce timeout); and a late registration MC has
    /// released is answered RELEASED by the next heartbeat (ADR-0039 §6).
    ///
    /// `kind` decides two things only — never WHETHER to release: where the
    /// release is counted (one home per event: a removal on
    /// `mh_media_handler_releases_total`, everything else on the teardown
    /// series), and whether connections still awaiting their bind are closed
    /// ([`ReleaseKind::closes_awaiting_bind`]).
    fn handle_end_meeting(
        &mut self,
        meeting_id: &str,
        mc_id: &str,
        kind: ReleaseKind,
    ) -> MeetingTeardownOutcome {
        let Some(registered) = self.state.registered_meetings.get(meeting_id) else {
            // Nothing held. Routes cannot exist without a registration — every
            // apply follows its registration's upsert, and release removes both.
            debug_assert!(
                self.routing
                    .load()
                    .routes_for(&MeetingKey::new(meeting_id))
                    .is_none(),
                "routes installed for a meeting with no registration"
            );
            tracing::info!(
                target: "mh.session",
                key_custody = common::observability::labels::KEY_CUSTODY_OPERATOR,
                meeting_id = %meeting_id,
                caller_mc_id = %mc_id,
                "EndMeeting for a meeting this handler does not hold; acknowledged as a no-op"
            );
            self.metrics
                .record_teardown(MeetingTeardownOutcome::UnknownMeeting);
            return MeetingTeardownOutcome::UnknownMeeting;
        };

        if Ownership::of(&registered.mc_id, mc_id) == Ownership::DifferentMc {
            // Both ids in the SERVER-SIDE log only; the caller's status carries
            // neither (a scoped-but-wrong caller must not learn the owner's id,
            // which is exactly what a matching forged release would need).
            tracing::warn!(
                target: "mh.session",
                key_custody = common::observability::labels::KEY_CUSTODY_OPERATOR,
                meeting_id = %meeting_id,
                registered_mc_id = %registered.mc_id,
                caller_mc_id = %mc_id,
                "Refusing EndMeeting from an MC that did not register this meeting; \
                 nothing released. A legitimate new owner re-registers first"
            );
            self.metrics
                .record_teardown(MeetingTeardownOutcome::RejectedOwnership);
            return MeetingTeardownOutcome::RejectedOwnership;
        }

        // Read BEFORE the connections go: `clients` describes the meeting at
        // release, from the same predicate as `mh_media_meetings_without_clients`.
        let clients = ReleaseClients::from_present(self.has_clients(meeting_id));
        let Some(registration) = self.state.registered_meetings.remove(meeting_id) else {
            return MeetingTeardownOutcome::UnknownMeeting;
        };
        let meeting = MeetingKey::new(meeting_id);
        // Removing the routes entry is also what FORGETS the applied
        // generation, so a same-id re-create installs fresh from generation 1.
        let routes_removed = self.routing.remove(&meeting);
        let (closed_connections, left_to_bind) = self.close_active_connections(meeting_id, kind);
        self.unschedule_heartbeats(meeting_id, registration.mc_grpc_endpoint);

        let snapshot = self.routing.load();
        self.metrics.publish_egress_edges(snapshot.total_edges());
        self.metrics
            .publish_stream_sources_declared(self.routing.stream_sources_declared());
        self.publish_held();
        match kind {
            ReleaseKind::Removal(trigger) => self
                .metrics
                .record_handler_release(ReleaseTrigger::Removal(trigger), clients),
            ReleaseKind::OwnerSilence => self
                .metrics
                .record_handler_release(ReleaseTrigger::OwnerSilence, clients),
            ReleaseKind::MeetingEnded | ReleaseKind::NoCause => self
                .metrics
                .record_teardown(MeetingTeardownOutcome::Released),
            // Counted ONLY on `mh_drain_meetings_shed_total`, in bulk by the
            // drain coordinator from `ShedAll`'s reply: one home per event.
            ReleaseKind::DrainShed => {}
        }

        tracing::info!(
            target: "mh.session",
            key_custody = common::observability::labels::KEY_CUSTODY_OPERATOR,
            meeting_id = %meeting_id,
            mc_id = %mc_id,
            release_kind = ?kind,
            clients = clients.as_label(),
            routes_removed,
            closed_connections,
            left_to_bind,
            installed_total_streams = snapshot.total_edges(),
            registered_meetings = self.state.registered_meetings.len(),
            "Meeting released"
        );
        MeetingTeardownOutcome::Released
    }

    /// Close a released meeting's connections and drop its entries. Every
    /// BOUND connection closes with `HANDLER_RELEASED` and sends no
    /// `NotifyParticipantDisconnected` (`webtransport::connection`'s
    /// `ConnectionEnd::MeetingReleased`). One still awaiting its bind is closed
    /// the same way only when the handler is leaving
    /// ([`ReleaseKind::closes_awaiting_bind`]); on `MEETING_ENDED` it is left to
    /// the bind outcome (ADR-0039 §6) — its entry is gone, so a nonzero answer
    /// binds nothing ([`Self::handle_bind_connection`]). Returns (closed, left
    /// to the bind outcome).
    fn close_active_connections(&mut self, meeting_id: &str, kind: ReleaseKind) -> (usize, usize) {
        let mut closed = 0_usize;
        let mut left_to_bind = 0_usize;
        if let Some(meeting_conns) = self.state.active_connections.remove(meeting_id) {
            for entry in meeting_conns.values().flatten() {
                if entry.is_bound || kind.closes_awaiting_bind() {
                    entry.close.cancel();
                    closed += 1;
                } else {
                    left_to_bind += 1;
                }
            }
        }
        (closed, left_to_bind)
    }

    /// Whether the meeting has at least one ACTIVE connection: THE "has
    /// clients" predicate behind both `clients=present|none` at release and
    /// `mh_media_meetings_without_clients`. A session that has begun its bind
    /// (admitted) counts.
    fn has_clients(&self, meeting_id: &str) -> bool {
        self.state
            .active_connections
            .get(meeting_id)
            .is_some_and(|participants| participants.values().any(|conns| !conns.is_empty()))
    }

    /// Recompute-and-set `mh_media_meetings_without_clients` (actor tick).
    fn publish_meetings_without_clients(&self) {
        let without = self
            .state
            .registered_meetings
            .keys()
            .filter(|meeting_id| !self.has_clients(meeting_id))
            .count();
        self.metrics.publish_meetings_without_clients(without);
    }

    // -----------------------------------------------------------------------
    // Heartbeat (story 4 MH-2; ADR-0039 §1, §6)
    // -----------------------------------------------------------------------

    /// Upsert the meeting's heartbeat schedule at the registration upsert,
    /// and record a policy validation reject as its `apply_refusal`.
    fn schedule_heartbeats(
        &mut self,
        meeting_id: &str,
        registration: &MeetingRegistration,
        policy_rejection: Option<PolicyRejection>,
    ) {
        let identity_changed =
            self.state
                .registered_meetings
                .get(meeting_id)
                .is_some_and(|existing| {
                    existing.mc_id != registration.mc_id
                        || existing.mc_grpc_endpoint != registration.mc_grpc_endpoint
                });
        let Some(hb) = self.heartbeat.as_mut() else {
            return;
        };
        let now = tokio::time::Instant::now();
        hb.schedule.upsert(
            meeting_id,
            registration.heartbeat_interval,
            now,
            identity_changed,
        );
        // A meeting registered DURING the drain (accepted: MH keeps serving)
        // tells its MC at once, unjittered, that this handler is draining.
        if crate::drain::is_draining(&hb.drain) {
            hb.schedule.due_now(meeting_id, now);
        }
        if let Some(rejection) = policy_rejection {
            hb.schedule.apply_refusal_effect(
                meeting_id,
                apply_refusal_of(ApplyAttempt::Rejected(rejection)),
            );
        }
    }

    /// Release removes the schedule; tell the sender task to forget the
    /// meeting and, if nothing references it any more, the endpoint.
    fn unschedule_heartbeats(&mut self, meeting_id: &str, endpoint: String) {
        if let Some(hb) = self.heartbeat.as_mut() {
            hb.schedule.remove(meeting_id);
            // The meeting is no longer held: its owner-silence timer goes too.
            hb.owner_silence.forget(meeting_id);
            // Best-effort: the sender's caps are the backstop.
            let _ = hb.commands.try_send(SenderCommand::Forget {
                meeting_id: meeting_id.to_owned(),
            });
        }
        self.evict_endpoint_if_unreferenced(endpoint);
    }

    /// Drop the sender's cached channel for `endpoint` once no registration
    /// references it (a release, or a re-registration to a new endpoint).
    fn evict_endpoint_if_unreferenced(&self, endpoint: String) {
        let Some(hb) = self.heartbeat.as_ref() else {
            return;
        };
        let referenced = self
            .state
            .registered_meetings
            .values()
            .any(|r| r.mc_grpc_endpoint == endpoint);
        if !referenced {
            let _ = hb.commands.try_send(SenderCommand::Evict { endpoint });
        }
    }

    /// The timer arm: build and hand off up to [`MAX_BEATS_PER_WAKE`] due
    /// beats. Each is built HERE, from the actor's own state, so a sent beat
    /// implies a live actor. Never awaits: a full queue drops the beat and
    /// counts it.
    fn emit_due_beats(&mut self, now: tokio::time::Instant) {
        let due = match self.heartbeat.as_mut() {
            Some(hb) => hb.schedule.take_due(now, MAX_BEATS_PER_WAKE),
            None => return,
        };
        for meeting_id in due {
            let Some(beat) = self.build_beat(&meeting_id) else {
                continue;
            };
            let Some(hb) = self.heartbeat.as_mut() else {
                return;
            };
            match hb.commands.try_send(SenderCommand::Beat(beat)) {
                Ok(()) => {
                    if hb.queue_full_streak > 0 {
                        tracing::info!(
                            target: "mh.session.heartbeat",
                            dropped = hb.queue_full_streak,
                            "MC heartbeat queue accepting beats again"
                        );
                        hb.queue_full_streak = 0;
                    }
                }
                Err(mpsc::error::TrySendError::Full(_)) => {
                    mh_metrics::record_mc_heartbeat(McHeartbeatOutcome::DroppedQueueFull);
                    if hb.queue_full_streak == 0 {
                        tracing::warn!(
                            target: "mh.session.heartbeat",
                            queue_capacity = heartbeat::HEARTBEAT_QUEUE_CAPACITY,
                            "MC heartbeat queue full; dropping beats (the sender task is not \
                             keeping up). Logged once per streak"
                        );
                    }
                    hb.queue_full_streak = hb.queue_full_streak.saturating_add(1);
                }
                // The sender task is gone: shutdown, or it died. Either way NO
                // meeting is heartbeating any more, which a live MC will read
                // as this handler being dead — so never silent. Logged once.
                Err(mpsc::error::TrySendError::Closed(_)) => {
                    if !hb.sender_gone_logged {
                        hb.sender_gone_logged = true;
                        tracing::error!(
                            target: "mh.session.heartbeat",
                            "MC heartbeat sender is gone; no heartbeats will be sent for any \
                             meeting (expected only during shutdown)"
                        );
                    }
                }
            }
        }
    }

    /// One meeting's beat, from the actor's state (`MeetingHeartbeatRequest`):
    /// the REGISTERED `mc_id`; `applied_generation` read from the live routing
    /// snapshot, never from any received request; the latest deterministic
    /// `apply_refusal`; and THIS meeting's begun-not-Disconnected connection
    /// set (`active_connections` gains an entry before
    /// `NotifyParticipantConnected` begins and loses it before
    /// `NotifyParticipantDisconnected` is sent).
    fn build_beat(&self, meeting_id: &str) -> Option<OutboundBeat> {
        let hb = self.heartbeat.as_ref()?;
        let registration = self.state.registered_meetings.get(meeting_id)?;
        let fence = hb.schedule.fence_of(meeting_id)?;
        let connection_ids = self
            .state
            .active_connections
            .get(meeting_id)
            .map_or_default(|participants| {
                participants
                    .values()
                    .flatten()
                    .map(|c| c.connection_id.clone())
                    .collect()
            });
        // DRAINING carries the time left, derived from the ONE deadline at
        // build time (relative: no clock skew; MH's grace is the only copy).
        let (serving_state, drain_remaining_ms) = match *hb.drain.borrow() {
            Some(deadline) => (
                ServingState::Draining,
                deadline.remaining_ms(tokio::time::Instant::now()),
            ),
            None => (ServingState::Serving, 0),
        };
        Some(OutboundBeat {
            request: MeetingHeartbeatRequest {
                meeting_id: meeting_id.to_owned(),
                mc_id: registration.mc_id.clone(),
                handler_id: hb.handler_id.clone(),
                serving_state: serving_state as i32,
                drain_remaining_ms,
                applied_generation: self
                    .routing
                    .load()
                    .generation_for(&MeetingKey::new(meeting_id)),
                apply_refusal: hb.schedule.refusal_of(meeting_id) as i32,
                connection_ids,
            },
            endpoint: registration.mc_grpc_endpoint.clone(),
            fence,
            interval: registration.heartbeat_interval,
        })
    }

    /// An OWNED verdict: owner-silence reset site 2 of 2 (`owner_silence`
    /// allow-list) — only when the beat was built for the registration that
    /// still holds the meeting. A beat in flight across a takeover (or a
    /// re-registration to another endpoint) carries the OLD fence and never
    /// refreshes the new owner's timer.
    fn handle_heartbeat_owned(&mut self, meeting_id: &str, fence: u64) {
        let current = self
            .heartbeat
            .as_ref()
            .and_then(|hb| hb.schedule.fence_of(meeting_id));
        if current == Some(fence) {
            self.note_owner_contact(meeting_id);
        }
    }

    /// THE owner-silence reset, called ONLY from the two allow-listed sites
    /// above (see `owner_silence`'s module docs).
    fn note_owner_contact(&mut self, meeting_id: &str) {
        if let Some(hb) = self.heartbeat.as_mut() {
            hb.owner_silence
                .note_owner_contact(meeting_id, tokio::time::Instant::now());
        }
    }

    /// The owner-silence timer arm (ADR-0039 §6): release every meeting whose
    /// owning MC has been silent for the whole timeout, through THE release
    /// path, exactly like a RELEASED verdict (`HANDLER_RELEASED`, no
    /// Disconnected). Capacity reclamation, not authorization, and not an
    /// MC-failover mechanism (`owner_silence` module docs).
    fn release_silent_owners(&mut self, now: tokio::time::Instant) {
        let expired = match self.heartbeat.as_mut() {
            Some(hb) => hb.owner_silence.take_expired(now, MAX_RELEASES_PER_WAKE),
            None => return,
        };
        for expired in expired {
            let Some(mc_id) = self
                .state
                .registered_meetings
                .get(&expired.meeting_id)
                .map(|r| r.mc_id.clone())
            else {
                continue;
            };
            // One INFO per release; ids are allowed in logs (never labels).
            tracing::info!(
                target: "mh.session.owner_silence",
                key_custody = common::observability::labels::KEY_CUSTODY_OPERATOR,
                meeting_id = %expired.meeting_id,
                mc_id = %mc_id,
                silence_seconds = expired.silence.as_secs(),
                "Releasing a meeting whose owning MC has been silent for the owner-silence \
                 timeout (MH_MEETING_OWNER_SILENCE_TIMEOUT_SECONDS); capacity reclamation, not \
                 MC failover"
            );
            self.handle_end_meeting(&expired.meeting_id, &mc_id, ReleaseKind::OwnerSilence);
        }
    }

    /// The process started draining (story 4 MH-3; ADR-0039 §1 "DRAINING
    /// resets every meeting's deadline to now"): every held meeting's next beat
    /// is due immediately and carries DRAINING. Logged once (a transition).
    fn enter_drain(&mut self, now: tokio::time::Instant) {
        let Some(hb) = self.heartbeat.as_mut() else {
            return;
        };
        if !crate::drain::is_draining(&hb.drain) {
            return;
        }
        hb.schedule.due_all_now(now);
        tracing::info!(
            target: "mh.session.heartbeat",
            meetings_held = self.state.registered_meetings.len(),
            "Draining: every held meeting's MC gets an immediate DRAINING heartbeat"
        );
    }

    /// The drain deadline: release every held meeting through THE release
    /// path with [`ReleaseKind::DrainShed`], so each session closes
    /// `HANDLER_RELEASED` (only about its own meeting). Returns how many.
    fn handle_shed_all(&mut self) -> usize {
        let held: Vec<(String, String)> = self
            .state
            .registered_meetings
            .iter()
            .map(|(meeting_id, r)| (meeting_id.clone(), r.mc_id.clone()))
            .collect();
        let mut shed = 0;
        for (meeting_id, mc_id) in &held {
            if self.handle_end_meeting(meeting_id, mc_id, ReleaseKind::DrainShed)
                == MeetingTeardownOutcome::Released
            {
                shed += 1;
            }
        }
        shed
    }

    /// The registered-meeting count, to its gauge AND to the drain
    /// coordinator's held watch. Every count change goes through here.
    fn publish_held(&self) {
        let held = self.state.registered_meetings.len();
        self.metrics.publish_registered_meetings(held);
        self.held.send_replace(held);
    }

    /// A RELEASED verdict (ADR-0039 §6): end the meeting through THE release
    /// path with the REGISTERED `mc_id` — but only if the beat was built for
    /// the registration that still holds it. A verdict whose fence no longer
    /// matches (released since, or re-registered to a different MC or
    /// endpoint while the beat was in flight) is dropped and counted: it must
    /// never end the newer registration.
    fn handle_heartbeat_released(&mut self, meeting_id: &str, fence: u64, cause: i32) {
        let current = self
            .heartbeat
            .as_ref()
            .and_then(|hb| hb.schedule.fence_of(meeting_id));
        let registered_mc_id = self
            .state
            .registered_meetings
            .get(meeting_id)
            .map(|r| r.mc_id.clone());
        let Some(mc_id) = registered_mc_id.filter(|_| current == Some(fence)) else {
            mh_metrics::record_mc_heartbeat_verdict(McHeartbeatVerdict::ReleasedStale);
            tracing::info!(
                target: "mh.session.heartbeat",
                key_custody = common::observability::labels::KEY_CUSTODY_OPERATOR,
                meeting_id = %meeting_id,
                "RELEASED verdict for a registration that no longer holds this meeting; ignored"
            );
            return;
        };
        let kind = ReleaseKind::of(cause);
        mh_metrics::record_mc_heartbeat_verdict(match kind {
            ReleaseKind::NoCause => McHeartbeatVerdict::Misroute,
            // The MH-local kinds are listed for exhaustiveness only:
            // `ReleaseKind::of` never produces them from a wire cause.
            ReleaseKind::Removal(_)
            | ReleaseKind::MeetingEnded
            | ReleaseKind::OwnerSilence
            | ReleaseKind::DrainShed => McHeartbeatVerdict::Released,
        });
        if kind == ReleaseKind::NoCause {
            tracing::warn!(
                target: "mh.session.heartbeat",
                key_custody = common::observability::labels::KEY_CUSTODY_OPERATOR,
                meeting_id = %meeting_id,
                mc_id = %mc_id,
                "MC answered RELEASED with no cause (misroute: a live meeting whose set never \
                 held this handler); releasing the meeting"
            );
        }
        self.handle_end_meeting(meeting_id, &mc_id, kind);
    }

    /// Admit a credential-verified connection — ONE turn: the meeting is
    /// still held, this `(meeting, sub)` has fewer than `max_awaiting_bind`
    /// connections awaiting their bind, then insert. The checks and the insert
    /// cannot be split by a release or a racing dial.
    fn handle_admit_connection(
        &mut self,
        meeting_id: String,
        mut entry: ConnectionEntry,
        verified_key: MediaDialKey,
        max_awaiting_bind: usize,
    ) -> AdmitOutcome {
        // The SAME key that verified the token must still be the meeting's: a
        // re-registration with another key (or a release then re-register)
        // between the lookup and here admits nothing, so `meeting_id` is
        // always the meeting whose CURRENT key verified this connection.
        let held_under_that_key = self
            .state
            .registered_meetings
            .get(&meeting_id)
            .is_some_and(|r| r.media_dial_key == verified_key);
        if !held_under_that_key {
            return AdmitOutcome::MeetingNotHeld;
        }
        let awaiting = self
            .state
            .active_connections
            .get(&meeting_id)
            .and_then(|m| m.get(&entry.participant_id))
            .map_or(0, |conns| conns.iter().filter(|c| !c.is_bound).count());
        if awaiting >= max_awaiting_bind {
            return AdmitOutcome::PendingCapReached;
        }
        entry.is_bound = false;
        self.state
            .active_connections
            .entry(meeting_id)
            .or_default()
            .entry(entry.participant_id.clone())
            .or_default()
            .push(entry);
        AdmitOutcome::Admitted
    }

    /// Apply MC's nonzero bind answer — ONE turn: the meeting is still held
    /// AND this connection's entry still exists (a release removes it), then
    /// claim the ordinal and mark the entry bound. A release that landed while
    /// the answer was in flight therefore binds nothing.
    fn handle_bind_connection(
        &mut self,
        meeting_id: &str,
        connection_id: &str,
        sender: SenderId,
    ) -> BindOutcome {
        if !self.state.registered_meetings.contains_key(meeting_id) {
            return BindOutcome::NotHeld;
        }
        let Some(entry) = self
            .state
            .active_connections
            .get_mut(meeting_id)
            .and_then(|m| {
                m.values_mut()
                    .flatten()
                    .find(|c| c.connection_id == connection_id)
            })
        else {
            return BindOutcome::NotHeld;
        };
        if let Err(conflict) = self.sender_bindings.bind(
            MeetingKey::new(meeting_id),
            &entry.participant_id,
            connection_id,
            sender,
        ) {
            return BindOutcome::Conflict(conflict);
        }
        entry.is_bound = true;
        BindOutcome::Bound
    }

    fn handle_remove_connection(&mut self, meeting_id: &str, connection_id: &str) -> bool {
        let Some(meeting_conns) = self.state.active_connections.get_mut(meeting_id) else {
            return false;
        };
        let mut emptied_participant = None;
        let mut found = false;
        for (participant_id, participant_conns) in meeting_conns.iter_mut() {
            if let Some(pos) = participant_conns
                .iter()
                .position(|c| c.connection_id == connection_id)
            {
                participant_conns.remove(pos);
                if participant_conns.is_empty() {
                    emptied_participant = Some(participant_id.clone());
                }
                found = true;
                break;
            }
        }
        // Drop entries this removal emptied, so the map holds only live
        // connections rather than one husk per participant and meeting ever
        // seen.
        if let Some(participant_id) = emptied_participant {
            meeting_conns.remove(&participant_id);
        }
        if meeting_conns.is_empty() {
            self.state.active_connections.remove(meeting_id);
        }
        found
    }
}

/// Sleep until `deadline`, or forever when there is none. The heartbeat arm
/// is also guarded by `if next_beat.is_some()`, so the `None` branch is never
/// polled; it exists so the arm's future has one type.
async fn sleep_until_or_never(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

/// Wait for the drain state to change. `true` on a change; `false` once the
/// sender is gone (the arm is then disabled). Only polled while `rx` is
/// `Some` (the arm's guard).
async fn drain_changed(rx: &mut Option<DrainWatch>) -> bool {
    match rx {
        Some(rx) => rx.changed().await.is_ok(),
        None => std::future::pending().await,
    }
}

/// How an OWNED relay went.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OwnedRelay {
    /// Queued on the actor's lifecycle mailbox.
    Delivered,
    /// The mailbox was full; dropped (never blocks the beat task).
    MailboxFull,
    /// The actor is gone.
    ActorGone,
}

/// Where the heartbeat sender task relays a RELEASED verdict: the actor's
/// LIFECYCLE mailbox, held WEAKLY so the sender task can never keep the actor
/// alive (no shutdown cycle: the actor holds the sender's queue, the sender
/// holds only this).
#[derive(Debug, Clone)]
pub struct VerdictSink {
    sender: mpsc::WeakSender<SessionMessage>,
}

impl VerdictSink {
    /// Relay an OWNED verdict for the beat built for `(meeting_id, fence)`:
    /// the owner-silence reset. NON-blocking (`try_send`): an OWNED arrives on
    /// every beat, and awaiting mailbox space would hold the beat's in-flight
    /// slot and skip the meeting's next beat. A dropped relay matters only
    /// after >= 30 consecutive drops (the owner-silence floor spans 30
    /// intervals), i.e. a wedged actor, which already shows as missed beats.
    #[must_use]
    pub fn owned(&self, meeting_id: String, fence: u64) -> OwnedRelay {
        let Some(sender) = self.sender.upgrade() else {
            return OwnedRelay::ActorGone;
        };
        match sender.try_send(SessionMessage::HeartbeatOwned { meeting_id, fence }) {
            Ok(()) => OwnedRelay::Delivered,
            Err(mpsc::error::TrySendError::Full(_)) => OwnedRelay::MailboxFull,
            Err(mpsc::error::TrySendError::Closed(_)) => OwnedRelay::ActorGone,
        }
    }

    /// Relay a RELEASED verdict for the beat built for `(meeting_id, fence)`.
    /// Awaits mailbox space (it runs on the beat's own task, so it delays no
    /// other meeting). Returns `false` when the actor is gone.
    pub async fn released(&self, meeting_id: String, fence: u64, cause: i32) -> bool {
        let Some(sender) = self.sender.upgrade() else {
            return false;
        };
        sender
            .send(SessionMessage::HeartbeatReleased {
                meeting_id,
                fence,
                cause,
            })
            .await
            .is_ok()
    }
}

// ---------------------------------------------------------------------------
// Local subscriber registry (ADR-0036 §2/§7 forward path)
// ---------------------------------------------------------------------------

/// A subscriber, addressable only within one meeting.
///
/// **Unconstructible without a [`MeetingKey`]**, for the same reason
/// [`crate::routing::RoutingSnapshot::attribute`] takes one: a
/// `sender_id` is a 16-bit **per-meeting ordinal**, so `sender_id` 5 exists
/// concurrently in every meeting on this handler and a flat
/// `HashMap<SenderId, _>` would be a cross-meeting media-crossing primitive.
/// The wrong index is a missing type here, not a remembered rule.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SubscriberKey {
    meeting: MeetingKey,
    sender: SenderId,
}

impl SubscriberKey {
    /// The only constructor: naming a meeting is not optional.
    #[must_use]
    pub fn new(meeting: MeetingKey, sender: SenderId) -> Self {
        Self { meeting, sender }
    }
}

/// The set of subscriber connections live on this handler, as one snapshot.
///
/// Read by the forward path on every frame; replaced wholesale on connect and
/// disconnect. Same shape and same reasoning as
/// [`crate::routing::RoutingSnapshot`]: connect/disconnect is rare, per-frame
/// reads are not, and a lock on this path would let one connection's teardown
/// stall every other connection's audio.
#[derive(Debug, Default)]
pub struct LocalSubscriberSnapshot {
    connections: HashMap<SubscriberKey, SubscriberEntry>,
}

/// One connected subscriber's egress queue, tagged with the connection that owns
/// it.
///
/// The `connection_id` is what makes teardown a **compare-and-remove**
/// ([`LocalSubscribers::unregister`]), symmetric to [`SenderBindings`]. A
/// connection superseded by a same-participant reconnect holds the same
/// `(meeting, sender)` ordinal as its successor; without the tag, the superseded
/// connection's teardown would clear the LIVE successor's egress queue. The
/// successor then stays connected but vanishes from the snapshot, so every frame
/// addressed to it counts `no_local_subscriber` — a permanent silent-audio
/// failure under a label the catalog documents as ordinary. This is the same
/// failure `SenderBindings`' compare-and-remove prevents one registry over
/// (@security SEC-2 / the media-handler reviewer's independent finding).
#[derive(Debug, Clone)]
struct SubscriberEntry {
    connection_id: String,
    queue: Arc<EgressQueue>,
    /// Where new downlink group streams for this subscriber are handed to its
    /// stream egress task (story 3 MH-A2). `None` for a connection with no
    /// stream egress task (test rigs exercising only datagrams).
    streams: Option<DownlinkSender>,
}

impl LocalSubscriberSnapshot {
    /// The egress queue for one meeting-scoped subscriber, if it is connected
    /// **to this handler**.
    ///
    /// `None` is a legitimate, counted outcome (`no_local_subscriber`): under
    /// ADR-0036 §9 a meeting's participants can be spread across handlers, so
    /// an edge naming a subscriber this handler does not hold is ordinary, not
    /// an error.
    #[must_use]
    pub fn egress_queue(
        &self,
        meeting: &MeetingKey,
        sender: SenderId,
    ) -> Option<&Arc<EgressQueue>> {
        // Cloning the key to probe costs one `Arc<str>` refcount bump and no
        // allocation; `HashMap::get` needs an owned-shaped key here because
        // `SubscriberKey` is a composite and `Borrow` cannot decompose it.
        self.connections
            .get(&SubscriberKey::new(meeting.clone(), sender))
            .map(|entry| &entry.queue)
    }

    /// The downlink channel for one meeting-scoped subscriber's stream egress
    /// task, if it is connected to this handler with one. `None` counts
    /// `no_local_subscriber` exactly like [`Self::egress_queue`].
    #[must_use]
    pub fn stream_egress(&self, meeting: &MeetingKey, sender: SenderId) -> Option<&DownlinkSender> {
        self.connections
            .get(&SubscriberKey::new(meeting.clone(), sender))
            .and_then(|entry| entry.streams.as_ref())
    }

    /// How many subscriber connections this handler holds.
    #[must_use]
    pub fn len(&self) -> usize {
        self.connections.len()
    }

    /// Whether this handler holds no subscriber connections.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.connections.is_empty()
    }
}

/// A registry entry owned by ONE connection: what compare-and-remove compares.
pub(crate) trait HeldByConnection {
    /// The connection id that holds this entry.
    fn holder(&self) -> &str;
}

impl HeldByConnection for SubscriberEntry {
    fn holder(&self) -> &str {
        &self.connection_id
    }
}

/// **Compare-and-remove**, the ONE body behind every connection-held registry
/// on this handler ([`LocalSubscribers`] and
/// `crate::media::keyframe::PublisherKeyframesRegistry`): remove `key` only if
/// `connection_id` still holds it, and say whether it did.
///
/// A connection superseded by a same-participant reconnect holds the same
/// `(meeting, sender)` ordinal as its successor; without the comparison, the
/// superseded connection's teardown would clear the LIVE successor's entry
/// (see [`SubscriberEntry`] for the silent failure that produces). Callers run
/// it inside `ArcSwap::rcu` (see [`LocalSubscribers::register`] for why the
/// writers race), on a fresh clone each attempt.
pub(crate) fn remove_if_held<K, V>(map: &mut HashMap<K, V>, key: &K, connection_id: &str) -> bool
where
    K: std::hash::Hash + Eq,
    V: HeldByConnection,
{
    let held = map
        .get(key)
        .is_some_and(|entry| entry.holder() == connection_id);
    if held {
        map.remove(key);
    }
    held
}

/// Lock-free publication of [`LocalSubscriberSnapshot`] to the forward path.
#[derive(Debug)]
pub struct LocalSubscribers {
    snapshot: ArcSwap<LocalSubscriberSnapshot>,
}

impl Default for LocalSubscribers {
    fn default() -> Self {
        Self::new()
    }
}

impl LocalSubscribers {
    /// A registry with no connections.
    #[must_use]
    pub fn new() -> Self {
        Self {
            snapshot: ArcSwap::from_pointee(LocalSubscriberSnapshot::default()),
        }
    }

    /// The current snapshot. Lock-free; safe to call per frame.
    #[must_use]
    pub fn load(&self) -> Arc<LocalSubscriberSnapshot> {
        self.snapshot.load_full()
    }

    /// Register one connection's egress queue. Setup, not hot path.
    ///
    /// # `rcu`, not load-clone-store — the writers here RACE
    ///
    /// [`crate::routing::RoutingTable::install`] has the same outward shape and
    /// is safe with a plain load-modify-store, because its only writer is the
    /// session-manager actor and its writes are serialized by the actor loop.
    /// **These writers are different**: `register` and `unregister` are called
    /// from `handle_connection`, one task per connection, all racing on the same
    /// runtime. A plain read-modify-write loses an update when two participants
    /// connect concurrently.
    ///
    /// The lost update is a **silent availability failure wearing a
    /// normal-looking label**: a dropped `register` leaves a participant
    /// connected but absent from the snapshot, so every frame addressed to them
    /// is counted `no_local_subscriber` — which the catalog documents as
    /// ordinary, because a subscriber held by another handler produces it
    /// legitimately. The participant hears nothing, permanently, and the only
    /// signal says "this is normal". A dropped `unregister` leaves a departed
    /// participant's queue being pushed into and never drained.
    ///
    /// `ArcSwap::rcu` is the compare-exchange retry loop for exactly this; the
    /// closure body is the same work.
    ///
    /// `connection_id` tags the entry so [`Self::unregister`] can tell a live
    /// holder from a superseded one; see [`SubscriberEntry`].
    pub fn register(
        &self,
        meeting: MeetingKey,
        sender: SenderId,
        connection_id: &str,
        queue: &Arc<EgressQueue>,
    ) {
        self.register_with_streams(meeting, sender, connection_id, queue, None);
    }

    /// [`Self::register`], plus the subscriber's stream egress channel (story 3
    /// MH-A2). Setup, not hot path; same `rcu` reasoning.
    pub fn register_with_streams(
        &self,
        meeting: MeetingKey,
        sender: SenderId,
        connection_id: &str,
        queue: &Arc<EgressQueue>,
        streams: Option<DownlinkSender>,
    ) {
        let key = SubscriberKey::new(meeting, sender);
        let entry = SubscriberEntry {
            connection_id: connection_id.to_string(),
            queue: Arc::clone(queue),
            streams,
        };
        self.snapshot.rcu(|current| {
            let mut connections = current.connections.clone();
            connections.insert(key.clone(), entry.clone());
            LocalSubscriberSnapshot { connections }
        });
    }

    /// Remove one connection's egress queue, but only if `connection_id` still
    /// holds the `(meeting, sender)` slot. Teardown, not hot path.
    ///
    /// **Compare-and-remove**, for the same reason [`SenderBindings::unbind`] is:
    /// a connection superseded by a same-participant reconnect no longer owns the
    /// slot, and its teardown must not clear the live successor's queue. See
    /// [`SubscriberEntry`] for the silent-audio failure this prevents.
    ///
    /// `rcu` for the same concurrency reason as [`Self::register`].
    ///
    /// Returns whether the caller WAS the holder (and so was removed): only
    /// then did the subscriber leave this handler.
    pub fn unregister(&self, meeting: &MeetingKey, sender: SenderId, connection_id: &str) -> bool {
        let key = SubscriberKey::new(meeting.clone(), sender);
        let mut removed = false;
        self.snapshot.rcu(|current| {
            let mut connections = current.connections.clone();
            removed = remove_if_held(&mut connections, &key, connection_id);
            LocalSubscriberSnapshot { connections }
        });
        removed
    }
}

/// Meeting-scoped sender-ordinal bindings: **which connection holds which
/// `sender_id` in which meeting**.
///
/// # What this type is FOR: uniqueness enforcement at the last hop
///
/// The binding itself arrives over the control plane — MC answers
/// [`NotifyParticipantConnected`] with the `sender_id` it allocated, and
/// `crate::webtransport::connection` validates it through
/// [`crate::routing::SenderId::from_wire`] and hands the resulting value
/// *directly* to the media tasks. **Nothing in the forward path reads this
/// registry**, and that is deliberate: `start_media_session` takes a validated
/// [`SenderId`] by value, so "a media session started without a binding" is
/// unrepresentable rather than being a property of the call graph that a reader
/// has to re-derive.
///
/// What this registry does is enforce the one invariant that no single
/// connection can check for itself: **within one meeting, one `sender_id` has
/// one holder**. Two different participants bound to the same ordinal is the
/// precise cross-participant collision the ordinal exists to prevent — MH would
/// forward one participant's frames onto the other's edges — and MH is the
/// component that would *act* on such a collision, so the last hop is where it
/// has to be detected. [`Self::bind`] refuses rather than overwrites, and the
/// refusal is counted (`mh_media_session_starts_total{outcome="declined_sender_binding_conflict"}`).
///
/// # Why the key is `(meeting, sender)` and not `(meeting, participant)`
///
/// The invariant is about the ORDINAL's uniqueness, so the ordinal is the key.
/// Keyed the other way, two different participants holding one ordinal are two
/// different map keys and a plain insert accepts both silently — the collision
/// would be undetectable by construction, and a counter named for it would name
/// a condition the code cannot see.
///
/// **Sender ids are meeting-scoped** (`internal.proto`: ordinal 5 exists
/// concurrently in every meeting), so the meeting is part of the key and a
/// collision in meeting A says nothing about meeting B. A global index would be
/// a cross-meeting media-crossing primitive.
///
/// # The value carries the connection, not just the participant
///
/// Teardown is a **compare-and-remove**: a connection only clears the binding it
/// actually holds. Without that, a superseded connection for the same
/// participant tearing down would clear a live connection's entry — which does
/// not break the running session (the session holds its own [`SenderId`]) but
/// *silently frees the ordinal for the uniqueness check*, i.e. a control about a
/// control failing open, which is the worse of the two failures.
///
/// Residual, bounded rather than chased: a participant reconnecting with a
/// **different** MC-allocated ordinal leaves its old entry held until the old
/// connection tears down. Since ADR-0036 §4's 2026-09-26 amendment a `sender_id`
/// CAN be reissued — but only across a KEK-generation boundary, via MC's epoch
/// reset, whose exclusion snapshot covers every id MC has answered a binding for
/// and not yet seen released (MC's `HandedOutBindings`, keyed by
/// (handler, `connection_id`) — the same key this map's teardown clears on).
/// MH binds on that answer; teardown unbinds *here* BEFORE MH sends
/// `NotifyParticipantDisconnected` (see `webtransport::connection`), which is
/// what releases the id at MC — so an id MC is free to reissue has already been
/// cleared here. If the two ever race,
/// incumbent-wins is the fail-closed backstop: it refuses the newcomer rather
/// than handing over a live holder's edges, and crosses no media. Uniqueness is
/// therefore scoped per (KEK generation, `sender_id`); the older
/// non-recycling-across-a-meeting bound no longer holds.
#[derive(Debug)]
pub struct SenderBindings {
    bindings: ArcSwap<HashMap<(MeetingKey, SenderId), BoundConnection>>,
}

/// Who holds one `(meeting, sender_id)` ordinal.
#[derive(Debug, Clone, PartialEq, Eq)]
struct BoundConnection {
    /// The participant the ordinal was allocated to, from the validated meeting
    /// token's `sub`. Compared against on [`SenderBindings::bind`] to tell a
    /// cross-participant collision from a same-participant re-bind.
    participant_id: String,
    /// The connection that currently holds it. Compared against on
    /// [`SenderBindings::unbind`] so a superseded connection cannot clear a live
    /// one's binding.
    connection_id: String,
}

/// Why a [`SenderBindings::bind`] was refused.
///
/// One variant, because there is one refusable condition. It is an enum rather
/// than a `bool` so a second condition arrives as a compile error at every match
/// site instead of as a silently widened meaning.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BindConflict {
    /// The ordinal is already held by a **different** participant in this
    /// meeting. The incumbent is untouched; the newcomer is refused.
    HeldByAnotherParticipant,
}

impl Default for SenderBindings {
    fn default() -> Self {
        Self::new()
    }
}

impl SenderBindings {
    /// A registry with no bindings.
    #[must_use]
    pub fn new() -> Self {
        Self {
            bindings: ArcSwap::from_pointee(HashMap::new()),
        }
    }

    /// Claim `sender` for `participant_id` on `connection_id`, within `meeting`.
    ///
    /// **Incumbent wins.** If the ordinal is already held by a different
    /// participant, this refuses and mutates nothing; the incumbent connection
    /// keeps its binding and its edges. Overwriting instead would blackhole the
    /// incumbent and hand its edges to the newcomer, which is exactly the
    /// primitive this check exists to prevent.
    ///
    /// A re-bind by the **same** participant (a reconnect) takes over the entry
    /// rather than conflicting: it crosses no media between participants, so it
    /// is not an anomaly and has no operator remedy.
    ///
    /// # Errors
    ///
    /// [`BindConflict::HeldByAnotherParticipant`] — the caller must decline the
    /// media session and count it; see
    /// `crate::observability::metrics::MediaSessionStartOutcome::DeclinedSenderBindingConflict`.
    pub fn bind(
        &self,
        meeting: MeetingKey,
        participant_id: &str,
        connection_id: &str,
        sender: SenderId,
    ) -> Result<(), BindConflict> {
        let key = (meeting, sender);
        let claimant = BoundConnection {
            participant_id: participant_id.to_string(),
            connection_id: connection_id.to_string(),
        };

        // `rcu` for the same reason as `LocalSubscribers::register` — the
        // writers are per-connection tasks racing on one runtime, and a plain
        // read-modify-write loses an update when two participants connect
        // concurrently.
        //
        // The conflict check lives INSIDE the closure, not before it. A check
        // outside the compare-and-swap loop is a TOCTOU on precisely the
        // concurrent-connect race the `rcu` exists for: two connections could
        // both observe the ordinal free and both claim it. `rcu` may run the
        // closure more than once, so `conflict` is reset at the top of every
        // attempt rather than accumulated across them.
        let mut conflict = false;
        self.bindings.rcu(|current| {
            conflict = false;
            if let Some(incumbent) = current.get(&key) {
                if incumbent.participant_id != claimant.participant_id {
                    conflict = true;
                    // Store the map unchanged: refusing must not mutate.
                    return current.as_ref().clone();
                }
            }
            let mut bindings = current.as_ref().clone();
            bindings.insert(key.clone(), claimant.clone());
            bindings
        });

        if conflict {
            return Err(BindConflict::HeldByAnotherParticipant);
        }
        Ok(())
    }

    /// Release `sender` in `meeting`, but only if `connection_id` still holds it.
    ///
    /// Compare-and-remove: a connection that was superseded by a reconnect for
    /// the same participant no longer holds the entry, and its teardown must not
    /// clear the live connection's binding. See the type docs for why a
    /// clear-anyway `unbind` fails the uniqueness check open rather than
    /// breaking the running session.
    pub fn unbind(&self, meeting: &MeetingKey, sender: SenderId, connection_id: &str) {
        let key = (meeting.clone(), sender);
        self.bindings.rcu(|current| {
            let holder_is_caller = current
                .get(&key)
                .is_some_and(|held| held.connection_id == connection_id);
            if !holder_is_caller {
                return current.as_ref().clone();
            }
            let mut bindings = current.as_ref().clone();
            bindings.remove(&key);
            bindings
        });
    }

    /// The participant currently holding `sender` in `meeting`, if any.
    ///
    /// The registry's read API. Its production consumer is [`Self::bind`]'s own
    /// conflict check; this exposes the same question to tests and to future
    /// diagnostics without handing out the map.
    #[must_use]
    pub fn holder_of(&self, meeting: &MeetingKey, sender: SenderId) -> Option<String> {
        self.bindings
            .load()
            .get(&(meeting.clone(), sender))
            .map(|held| held.participant_id.clone())
    }

    /// The connection currently holding `sender` in `meeting`, if any.
    ///
    /// [`Self::holder_of`] names the participant, which cannot tell a reconnect's
    /// two sessions apart; this names the session, which is what
    /// [`Self::unbind`]'s compare-and-remove keys on.
    #[must_use]
    pub fn holding_connection(&self, meeting: &MeetingKey, sender: SenderId) -> Option<String> {
        self.bindings
            .load()
            .get(&(meeting.clone(), sender))
            .map(|held| held.connection_id.clone())
    }
}

// ---------------------------------------------------------------------------
// Handle (public API)
// ---------------------------------------------------------------------------

/// Handle to the `SessionManagerActor`.
///
/// This is the public interface for session management. Cloneable via the
/// inner `mpsc::Sender`. All methods are async and use message passing
/// to communicate with the actor task.
#[derive(Debug, Clone)]
pub struct SessionManagerHandle {
    sender: mpsc::Sender<SessionMessage>,
    config_sender: mpsc::Sender<ConfigApplyMessage>,
    /// Shared with the actor. The actor is the only **writer**; handles read it
    /// directly, without a mailbox round trip, which is what lets the RPC
    /// response report the live applied generation even when the actor is
    /// unreachable.
    routing: Arc<RoutingTable>,
    /// Which subscriber connections live on this handler, for the forward
    /// path's egress lookup. Written at connect/disconnect, read per frame.
    /// Not behind the mailbox for the same reason `routing` is not: a per-frame
    /// read must not take a mailbox round trip.
    subscribers: Arc<LocalSubscribers>,
    /// Which connection holds which `sender_id` in which meeting. Written at
    /// connect and cleared at teardown; see [`SenderBindings`] for why the
    /// forward path does not read it.
    sender_bindings: Arc<SenderBindings>,
    /// The actor's held-meeting count (story 4 MH-3's drain wait).
    held: watch::Receiver<usize>,
}

impl SessionManagerHandle {
    /// FOR TESTS ONLY: create a `SessionManagerActor` whose routing table's
    /// stream edges use a never-binding backlog cap (see
    /// `RoutingTable::unbounded_for_tests`), and return a handle to it.
    /// Production uses [`Self::with_edge_context`].
    ///
    /// Spawns the actor task immediately. The actor runs until all handles
    /// are dropped (channels close).
    #[must_use]
    pub fn new_for_tests(admission: StreamAdmission) -> Self {
        let (handle, actor) = Self::new_with_parts_for_tests(admission);
        tokio::spawn(actor.run());
        handle
    }

    /// [`Self::new_with_parts_for_tests`] with a heartbeat sink (story 4
    /// MH-2): the actor builds beats into `setup.commands`. Not spawned.
    #[must_use]
    pub fn new_with_heartbeat_for_tests(
        admission: StreamAdmission,
        setup: HeartbeatSetup,
    ) -> (Self, SessionManagerActor) {
        Self::new_with_parts_and_table(admission, RoutingTable::unbounded_for_tests(), Some(setup))
    }

    /// [`Self::new_for_tests`] with the PRODUCTION routing table's stream-edge context (story 3
    /// MH-A2): the per-destination backlog cap and the handles downlinks count
    /// through. Production's constructor.
    ///
    /// `heartbeat` is the per-meeting MH -> MC heartbeat's sink (story 4
    /// MH-2); production always passes one.
    #[must_use]
    pub fn with_edge_context(
        admission: StreamAdmission,
        edge_context: EdgeContext,
        heartbeat: HeartbeatSetup,
    ) -> Self {
        let (handle, actor) = Self::new_with_parts_and_table(
            admission,
            RoutingTable::with_edge_context(edge_context),
            Some(heartbeat),
        );
        tokio::spawn(actor.run());
        handle
    }

    /// Build a handle and its actor **without spawning**, leaving the caller to
    /// decide when — or whether — the actor runs.
    ///
    /// The two-part actor constructor ([`Self::new_for_tests`] is written in
    /// terms of it), named for tests because it installs the never-binding
    /// stream-edge context. It matters because the two
    /// config-apply failure paths (mailbox full, apply timeout) are otherwise
    /// only reachable by racing a live actor, and a gate that depends on
    /// winning a race is a flake rather than a gate. With the actor built and
    /// deliberately not spawned, the consumer is *structurally absent*: a full
    /// mailbox stays full because nothing exists that could drain it, and a
    /// reply never arrives because no task holds the sending half.
    #[must_use]
    pub fn new_with_parts_for_tests(admission: StreamAdmission) -> (Self, SessionManagerActor) {
        Self::new_with_parts_and_table(admission, RoutingTable::unbounded_for_tests(), None)
    }

    fn new_with_parts_and_table(
        admission: StreamAdmission,
        routing: RoutingTable,
        heartbeat: Option<HeartbeatSetup>,
    ) -> (Self, SessionManagerActor) {
        let (sender, receiver) = mpsc::channel(SESSION_CHANNEL_BUFFER);
        let (config_sender, config_receiver) = mpsc::channel(CONFIG_APPLY_CHANNEL_BUFFER);
        let routing = Arc::new(routing);
        let sender_bindings = Arc::new(SenderBindings::new());
        let (held_tx, held) = watch::channel(0);
        let actor = SessionManagerActor::new(
            receiver,
            config_receiver,
            Arc::clone(&routing),
            Arc::clone(&sender_bindings),
            admission,
            heartbeat,
            held_tx,
        );
        (
            Self {
                sender,
                config_sender,
                subscribers: Arc::clone(routing.subscribers()),
                routing,
                sender_bindings,
                held,
            },
            actor,
        )
    }

    /// The lock-free routing table itself, for consumers that must re-read it
    /// per frame rather than hold one snapshot.
    ///
    /// The forward path takes this, not [`Self::routing_snapshot`]: a snapshot
    /// captured once and held would be a stale edge list, and ADR-0036 §7
    /// enforces server mute and participant removal through this lookup.
    #[must_use]
    pub fn routing_table(&self) -> Arc<RoutingTable> {
        Arc::clone(&self.routing)
    }

    /// The subscriber registry the forward path reads on every frame.
    #[must_use]
    pub fn subscribers(&self) -> &Arc<LocalSubscribers> {
        &self.subscribers
    }

    /// The meeting-scoped sender-ordinal bindings.
    #[must_use]
    pub fn sender_bindings(&self) -> &Arc<SenderBindings> {
        &self.sender_bindings
    }

    /// The weak handle the heartbeat sender task relays RELEASED verdicts
    /// through (see [`VerdictSink`]).
    #[must_use]
    pub fn verdict_sink(&self) -> VerdictSink {
        VerdictSink {
            sender: self.sender.downgrade(),
        }
    }

    /// The number of meetings this handler holds, as a watch the drain
    /// coordinator awaits (story 4 MH-3). Updated by the actor at every
    /// registration change.
    #[must_use]
    pub fn held_meetings(&self) -> watch::Receiver<usize> {
        self.held.clone()
    }

    /// The drain deadline (story 4 MH-3): shed every held meeting in one actor
    /// turn, each session closing `HANDLER_RELEASED`. `None` when the actor
    /// is gone (nothing could be shed with a code).
    pub async fn shed_all(&self) -> Option<usize> {
        let (respond_to, rx) = oneshot::channel();
        self.sender
            .send(SessionMessage::ShedAll { respond_to })
            .await
            .ok()?;
        rx.await.ok()
    }

    /// Remaining headroom in the **connection-lifecycle** mailbox.
    ///
    /// Exposed alongside [`Self::config_apply_capacity`] because ADR-0036 §8
    /// requires the two workloads not to contend, and a requirement about
    /// mailbox contention needs the depths to be *observable* — "declared in
    /// one place, assumed in another, verified nowhere" is the precedent §8
    /// itself warns about.
    #[must_use]
    pub fn lifecycle_capacity(&self) -> usize {
        self.sender.capacity()
    }

    /// Remaining headroom in the **config-apply** mailbox.
    #[must_use]
    pub fn config_apply_capacity(&self) -> usize {
        self.config_sender.capacity()
    }

    /// The live routing snapshot the data plane forwards against.
    ///
    /// Lock-free and mailbox-free, so it is safe on the per-frame path and
    /// still answerable when the actor is wedged.
    ///
    /// **This is the single source for `RegisterMeetingResponse`'s
    /// `applied_generation` and `applied_source_streams`.** ADR-0036 §8: an implementer
    /// who writes `applied_generation: req.policy_generation` "has deleted the
    /// feature while leaving the field". Sourcing both from here means the
    /// received generation is not merely forbidden as an answer — it is not in
    /// scope at the point the response is built.
    #[must_use]
    pub fn routing_snapshot(&self) -> Arc<RoutingSnapshot> {
        self.routing.load()
    }

    /// Hand a validated policy to the actor's config-apply mailbox.
    ///
    /// Never blocks on a full mailbox (`try_send`) and never awaits the reply
    /// unbounded: a wedged actor must yield a truthful stale
    /// `applied_generation` with a failure outcome, not a hung RPC that
    /// consumes MC's deadline.
    ///
    /// # Instrumentation
    ///
    /// Spanned here and **only** here on this path. This runs on the caller's
    /// task, so the span is a genuine child of `register_meeting`'s and
    /// isolates the two steps the handler cannot otherwise tell apart: the
    /// `try_send`, and the bounded await. That distinction is the difference
    /// between "apply failed, timeout" and "apply failed, and here is the
    /// 1000 ms" — there is no histogram on this path, so the span is the only
    /// evidence of where the time went.
    ///
    /// `skip_all` is mandatory, not stylistic: [`MeetingPolicy`] carries the
    /// entire egress set, so a default `#[instrument]` would render every
    /// `sender_id`, `slot_id` and `egress_stream_id` into span attributes —
    /// `label-taxonomy.md` §R2 on the span surface.
    ///
    /// **The actor-side handler is deliberately NOT instrumented.** It runs on
    /// a different task reached over an mpsc, so an `#[instrument]` there
    /// produces a disconnected ROOT span rather than a child: it would look
    /// like instrumentation while splitting the trace into two unrelated
    /// pieces, which is worse than none. Per-actor timing, if ever wanted,
    /// needs explicit context propagation across the message.
    #[tracing::instrument(skip_all)]
    pub async fn apply_policy(
        &self,
        policy: MeetingPolicy,
        max_total_egress_edges: usize,
        timeout: Duration,
    ) -> ApplyOutcome {
        let (tx, rx) = oneshot::channel();
        if self
            .config_sender
            .try_send(ConfigApplyMessage::ApplyPolicy {
                policy: Box::new(policy),
                max_total_egress_edges,
                respond_to: tx,
            })
            .is_err()
        {
            // Covers both a full mailbox and a closed one. Distinguished for
            // the operator because the remedies differ: back-pressure on the
            // control plane versus an actor that is gone.
            let failure = if self.config_sender.is_closed() {
                ApplyFailure::ActorUnavailable
            } else {
                ApplyFailure::MailboxFull
            };
            tracing::warn!(
                target: "mh.session.policy",
                key_custody = common::observability::labels::KEY_CUSTODY_OPERATOR,
                reason = failure.reason(),
                config_apply_capacity = CONFIG_APPLY_CHANNEL_BUFFER,
                "Policy apply not attempted; prior generation stays live"
            );
            return ApplyOutcome::Failed(failure);
        }

        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(outcome)) => outcome,
            Ok(Err(_)) => {
                tracing::warn!(
                    target: "mh.session.policy",
                    key_custody = common::observability::labels::KEY_CUSTODY_OPERATOR,
                    reason = ApplyFailure::ActorUnavailable.reason(),
                    "Policy apply reply dropped; prior generation stays live"
                );
                ApplyOutcome::Failed(ApplyFailure::ActorUnavailable)
            }
            Err(_) => {
                tracing::warn!(
                    target: "mh.session.policy",
                    key_custody = common::observability::labels::KEY_CUSTODY_OPERATOR,
                    reason = ApplyFailure::Timeout.reason(),
                    timeout_ms = u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX),
                    "Policy apply timed out; prior generation stays live"
                );
                ApplyOutcome::Failed(ApplyFailure::Timeout)
            }
        }
    }

    /// Register a meeting on this MH instance.
    ///
    /// Called when MC sends `RegisterMeeting` RPC: upserts the record,
    /// including the meeting's `media_dial` key.
    ///
    /// # Errors
    ///
    /// [`RegisterRefusal::MeetingCapReached`] when this is a NEW meeting id and
    /// the handler already holds `max_registered_meetings` registrations.
    /// Nothing was upserted.
    pub async fn register_meeting(
        &self,
        meeting_id: String,
        registration: MeetingRegistration,
        policy_rejection: Option<PolicyRejection>,
        max_registered_meetings: usize,
    ) -> Result<(), RegisterRefusal> {
        let (tx, rx) = oneshot::channel();
        if self
            .sender
            .send(SessionMessage::RegisterMeeting {
                meeting_id,
                registration,
                policy_rejection,
                max_registered_meetings,
                respond_to: tx,
            })
            .await
            .is_err()
        {
            tracing::warn!(target: "mh.session", "SessionManagerActor channel closed on register_meeting");
            return Err(RegisterRefusal::ActorUnavailable);
        }
        rx.await.unwrap_or(Err(RegisterRefusal::ActorUnavailable))
    }

    /// Release a meeting (story 2 R-20): the actor decides released / unknown
    /// / rejected-ownership and counts it.
    ///
    /// The await is BOUNDED by `timeout` (the caller passes
    /// `MH_POLICY_APPLY_TIMEOUT_MS`, the one "how long an RPC waits for the
    /// session actor" bound): a wedged actor must yield an error, not a hung
    /// RPC that consumes MC's deadline and stacks its retries. Uses the
    /// lifecycle mailbox's `send().await`, bounded by the same timeout.
    ///
    /// # Errors
    ///
    /// [`EndMeetingFailure`] when the actor is gone or did not answer in time.
    /// The actor may still process a timed-out request afterwards; that is
    /// safe, because a release is idempotent and a later retry of the same
    /// request answers `unknown_meeting`.
    pub async fn end_meeting(
        &self,
        meeting_id: String,
        mc_id: String,
        kind: ReleaseKind,
        timeout: Duration,
    ) -> Result<MeetingTeardownOutcome, EndMeetingFailure> {
        let (tx, rx) = oneshot::channel();
        let exchange = async {
            self.sender
                .send(SessionMessage::EndMeeting {
                    meeting_id,
                    mc_id,
                    kind,
                    respond_to: tx,
                })
                .await
                .map_err(|_| EndMeetingFailure::ActorUnavailable)?;
            rx.await.map_err(|_| EndMeetingFailure::ActorUnavailable)
        };
        match tokio::time::timeout(timeout, exchange).await {
            Ok(result) => result,
            Err(_) => Err(EndMeetingFailure::Timeout),
        }
    }

    /// Whether this handler holds a registration for `meeting_id` — the read
    /// behind `MediaHandlerService.GetMeetingRegistration`.
    ///
    /// Reads the SAME record `EndMeeting`'s ownership decision reads (the
    /// actor's registered-meetings map) and changes nothing: no teardown
    /// outcome, no owner-silence reset, no log line on either answer.
    ///
    /// Unlike [`Self::is_meeting_registered`] it is BOUNDED by `timeout` (the
    /// same "how long an RPC waits for the session actor" bound as
    /// [`Self::end_meeting`]) and FALLIBLE: an actor that is gone or slow is an
    /// error, never `false`.
    ///
    /// # Errors
    ///
    /// [`RegistrationQueryFailure`] when the actor is gone or did not answer
    /// in time.
    pub async fn meeting_registration(
        &self,
        meeting_id: String,
        timeout: Duration,
    ) -> Result<bool, RegistrationQueryFailure> {
        let (tx, rx) = oneshot::channel();
        let exchange = async {
            self.sender
                .send(SessionMessage::IsMeetingRegistered {
                    meeting_id,
                    respond_to: tx,
                })
                .await
                .map_err(|_| RegistrationQueryFailure::ActorUnavailable)?;
            rx.await
                .map_err(|_| RegistrationQueryFailure::ActorUnavailable)
        };
        match tokio::time::timeout(timeout, exchange).await {
            Ok(result) => result,
            Err(_) => Err(RegistrationQueryFailure::Timeout),
        }
    }

    /// Check if a meeting is registered on this MH instance.
    pub async fn is_meeting_registered(&self, meeting_id: &str) -> bool {
        let (tx, rx) = oneshot::channel();
        if self
            .sender
            .send(SessionMessage::IsMeetingRegistered {
                meeting_id: meeting_id.to_string(),
                respond_to: tx,
            })
            .await
            .is_err()
        {
            tracing::warn!(target: "mh.session", "SessionManagerActor channel closed on is_meeting_registered");
            return false;
        }
        rx.await.unwrap_or(false)
    }

    /// Get the MC gRPC endpoint for a registered meeting.
    pub async fn get_mc_endpoint(&self, meeting_id: &str) -> Option<String> {
        let (tx, rx) = oneshot::channel();
        if self
            .sender
            .send(SessionMessage::GetMcEndpoint {
                meeting_id: meeting_id.to_string(),
                respond_to: tx,
            })
            .await
            .is_err()
        {
            tracing::warn!(target: "mh.session", "SessionManagerActor channel closed on get_mc_endpoint");
            return None;
        }
        rx.await.unwrap_or(None)
    }

    /// The meeting's registered `media_dial` verification key, or `None` when
    /// this handler does not hold the meeting (story 4 MH-1, step c).
    /// Read-only: an unknown meeting creates no state.
    pub async fn media_dial_key(&self, meeting_id: &str) -> Option<MediaDialKey> {
        let (tx, rx) = oneshot::channel();
        if self
            .sender
            .send(SessionMessage::MediaDialKey {
                meeting_id: meeting_id.to_string(),
                respond_to: tx,
            })
            .await
            .is_err()
        {
            tracing::warn!(target: "mh.session", "SessionManagerActor channel closed on media_dial_key");
            return None;
        }
        rx.await.ok().flatten()
    }

    /// Admit a credential-verified connection for `meeting_id` — only while
    /// `verified_key` is still the meeting's registered key — under the cap of
    /// `max_awaiting_bind` connections awaiting their bind per `(meeting, sub)`
    /// (ADR-0039 §5). One actor turn; see [`AdmitOutcome`]. A gone actor
    /// answers `MeetingNotHeld` (fail closed).
    pub async fn admit_connection(
        &self,
        meeting_id: &str,
        entry: ConnectionEntry,
        verified_key: MediaDialKey,
        max_awaiting_bind: usize,
    ) -> AdmitOutcome {
        let (tx, rx) = oneshot::channel();
        if self
            .sender
            .send(SessionMessage::AdmitConnection {
                meeting_id: meeting_id.to_string(),
                entry,
                verified_key,
                max_awaiting_bind,
                respond_to: tx,
            })
            .await
            .is_err()
        {
            tracing::warn!(target: "mh.session", "SessionManagerActor channel closed on admit_connection");
            return AdmitOutcome::MeetingNotHeld;
        }
        rx.await.unwrap_or(AdmitOutcome::MeetingNotHeld)
    }

    /// Apply MC's nonzero bind answer for `connection_id`: held-check, ordinal
    /// claim and mark, in one actor turn. See [`BindOutcome`]. A gone actor
    /// answers `NotHeld` (fail closed).
    pub async fn bind_connection(
        &self,
        meeting_id: &str,
        connection_id: &str,
        sender: SenderId,
    ) -> BindOutcome {
        let (tx, rx) = oneshot::channel();
        if self
            .sender
            .send(SessionMessage::BindConnection {
                meeting_id: meeting_id.to_string(),
                connection_id: connection_id.to_string(),
                sender,
                respond_to: tx,
            })
            .await
            .is_err()
        {
            tracing::warn!(target: "mh.session", "SessionManagerActor channel closed on bind_connection");
            return BindOutcome::NotHeld;
        }
        rx.await.unwrap_or(BindOutcome::NotHeld)
    }

    /// Remove a connection by `connection_id`. Returns true if found and removed.
    pub async fn remove_connection(&self, meeting_id: &str, connection_id: &str) -> bool {
        let (tx, rx) = oneshot::channel();
        if self
            .sender
            .send(SessionMessage::RemoveConnection {
                meeting_id: meeting_id.to_string(),
                connection_id: connection_id.to_string(),
                respond_to: tx,
            })
            .await
            .is_err()
        {
            tracing::warn!(target: "mh.session", "SessionManagerActor channel closed on remove_connection");
            return false;
        }
        rx.await.unwrap_or(false)
    }

    /// Get count of active connections across all meetings.
    pub async fn active_connection_count(&self) -> usize {
        let (tx, rx) = oneshot::channel();
        if self
            .sender
            .send(SessionMessage::ActiveConnectionCount { respond_to: tx })
            .await
            .is_err()
        {
            tracing::warn!(target: "mh.session", "SessionManagerActor channel closed on active_connection_count");
            return 0;
        }
        rx.await.unwrap_or(0)
    }
}

// There is deliberately no `Default` impl: a session manager with no stream
// ceiling is not a representable state (story 2 R-19), and a default would
// have to invent one.

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::admission::test_admission;
    use super::*;

    /// The cap tests run with when they are not ABOUT the cap — the `src/`
    /// fixture's value, so there is one source.
    const TEST_CAP: usize = crate::config::PolicyLimits::for_tests().max_registered_meetings;

    /// The forge's meeting key as THIS crate's type (`mh_test_utils` links a
    /// second copy of `mh_service`, so its `meeting_dial_key` is a different
    /// type here).
    fn test_dial_key() -> MediaDialKey {
        MediaDialKey::from_wire(&mh_test_utils::media_dial::meeting_public_key()).unwrap()
    }

    fn make_registration(mc_id: &str, endpoint: &str) -> MeetingRegistration {
        MeetingRegistration {
            mc_id: mc_id.to_string(),
            mc_grpc_endpoint: endpoint.to_string(),
            heartbeat_interval: mh_test_utils::media_policy::TEST_HEARTBEAT_INTERVAL,
            registered_at: Instant::now(),
            media_dial_key: test_dial_key(),
        }
    }

    fn make_connection(conn_id: &str, participant_id: &str) -> ConnectionEntry {
        ConnectionEntry {
            connection_id: conn_id.to_string(),
            participant_id: participant_id.to_string(),
            connected_at: Instant::now(),
            close: CancellationToken::new(),
            is_bound: false,
        }
    }

    async fn registered(meeting_id: &str) -> SessionManagerHandle {
        let handle = SessionManagerHandle::new_for_tests(test_admission());
        handle
            .register_meeting(
                meeting_id.to_string(),
                make_registration("mc-1", "https://10.0.0.1:50052"),
                None,
                TEST_CAP,
            )
            .await
            .unwrap();
        handle
    }

    #[tokio::test]
    async fn test_register_meeting() {
        let handle = SessionManagerHandle::new_for_tests(test_admission());
        assert!(!handle.is_meeting_registered("meeting-1").await);
        assert!(handle.media_dial_key("meeting-1").await.is_none());

        handle
            .register_meeting(
                "meeting-1".to_string(),
                make_registration("mc-1", "https://10.0.0.1:50052"),
                None,
                TEST_CAP,
            )
            .await
            .unwrap();

        assert!(handle.is_meeting_registered("meeting-1").await);
        assert_eq!(
            handle.media_dial_key("meeting-1").await,
            Some(test_dial_key()),
            "the registration upsert installs the key"
        );
        assert_eq!(
            handle.get_mc_endpoint("meeting-1").await.unwrap(),
            "https://10.0.0.1:50052"
        );
    }

    /// A key lookup for a meeting MH does not hold creates nothing: the
    /// meeting stays unregistered and no connection state appears.
    #[tokio::test]
    async fn an_unknown_meeting_key_lookup_creates_nothing() {
        let handle = SessionManagerHandle::new_for_tests(test_admission());
        assert!(handle.media_dial_key("never").await.is_none());
        assert!(!handle.is_meeting_registered("never").await);
        assert_eq!(handle.active_connection_count().await, 0);
    }

    /// The last registration's key wins, and a release drops it.
    #[tokio::test]
    async fn the_last_registration_key_wins_and_release_drops_it() {
        let handle = registered("meeting-1").await;
        let mut second = make_registration("mc-1", "https://10.0.0.1:50052");
        second.media_dial_key = MediaDialKey::from_wire(&[9; 32]).unwrap();
        handle
            .register_meeting("meeting-1".to_string(), second, None, TEST_CAP)
            .await
            .unwrap();
        assert_eq!(
            handle.media_dial_key("meeting-1").await,
            MediaDialKey::from_wire(&[9; 32])
        );
        handle
            .end_meeting(
                "meeting-1".to_string(),
                "mc-1".to_string(),
                ReleaseKind::MeetingEnded,
                Duration::from_secs(5),
            )
            .await
            .unwrap();
        assert!(handle.media_dial_key("meeting-1").await.is_none());
    }

    #[tokio::test]
    async fn test_admit_and_remove_connection() {
        let handle = registered("meeting-1").await;
        for (conn, user) in [("conn-1", "user-1"), ("conn-2", "user-2")] {
            assert_eq!(
                handle
                    .admit_connection("meeting-1", make_connection(conn, user), test_dial_key(), 2)
                    .await,
                AdmitOutcome::Admitted
            );
        }
        assert_eq!(handle.active_connection_count().await, 2);

        assert!(handle.remove_connection("meeting-1", "conn-1").await);
        assert_eq!(handle.active_connection_count().await, 1);

        // Removing non-existent connection returns false
        assert!(!handle.remove_connection("meeting-1", "conn-999").await);
    }

    /// Admission to a meeting MH does not hold inserts nothing.
    #[tokio::test]
    async fn admission_to_an_unheld_meeting_inserts_nothing() {
        let handle = SessionManagerHandle::new_for_tests(test_admission());
        assert_eq!(
            handle
                .admit_connection(
                    "meeting-1",
                    make_connection("conn-1", "user-1"),
                    test_dial_key(),
                    2
                )
                .await,
            AdmitOutcome::MeetingNotHeld
        );
        assert_eq!(handle.active_connection_count().await, 0);
    }

    /// The pending cap is per (meeting, sub) and counts only connections
    /// awaiting their bind: the cap-th is admitted, cap+1 refused; another
    /// sub and another meeting are unaffected; a bind or a removal frees a
    /// slot.
    #[tokio::test]
    async fn the_pending_cap_is_per_meeting_and_sub_and_frees_on_every_exit() {
        const CAP: usize = 3;
        let handle = registered("meeting-1").await;
        handle
            .register_meeting(
                "meeting-2".to_string(),
                make_registration("mc-1", "https://10.0.0.1:50052"),
                None,
                TEST_CAP,
            )
            .await
            .unwrap();
        let admit = |meeting: &'static str, conn: &'static str, user: &'static str| {
            let handle = handle.clone();
            async move {
                handle
                    .admit_connection(meeting, make_connection(conn, user), test_dial_key(), CAP)
                    .await
            }
        };
        for conn in ["c1", "c2", "c3"] {
            assert_eq!(admit("meeting-1", conn, "u").await, AdmitOutcome::Admitted);
        }
        assert_eq!(
            admit("meeting-1", "c4", "u").await,
            AdmitOutcome::PendingCapReached
        );
        assert_eq!(
            admit("meeting-1", "o1", "other").await,
            AdmitOutcome::Admitted
        );
        assert_eq!(admit("meeting-2", "m1", "u").await, AdmitOutcome::Admitted);
        assert_eq!(
            handle.active_connection_count().await,
            5,
            "the refusal inserted nothing"
        );

        // Exit 1: a bind frees the slot (the entry stays, bound).
        assert_eq!(
            handle.bind_connection("meeting-1", "c1", key(7)).await,
            BindOutcome::Bound
        );
        assert_eq!(admit("meeting-1", "c5", "u").await, AdmitOutcome::Admitted);
        // Exit 2: a removal (decline, disconnect) frees the slot.
        assert!(handle.remove_connection("meeting-1", "c2").await);
        assert_eq!(admit("meeting-1", "c6", "u").await, AdmitOutcome::Admitted);
        assert_eq!(
            admit("meeting-1", "c7", "u").await,
            AdmitOutcome::PendingCapReached
        );
        // Exit 3: a release removes every entry, so a re-registered meeting
        // starts with a full allowance.
        handle
            .end_meeting(
                "meeting-1".to_string(),
                "mc-1".to_string(),
                ReleaseKind::MeetingEnded,
                Duration::from_secs(5),
            )
            .await
            .unwrap();
        handle
            .register_meeting(
                "meeting-1".to_string(),
                make_registration("mc-1", "https://10.0.0.1:50052"),
                None,
                TEST_CAP,
            )
            .await
            .unwrap();
        for conn in ["d1", "d2", "d3"] {
            assert_eq!(admit("meeting-1", conn, "u").await, AdmitOutcome::Admitted);
        }
    }

    /// ADR-0039 §6, both arms: a release while the bind is in flight leaves
    /// nothing to bind (the answer is `NotHeld`); with no release the same
    /// answer binds. On a REMOVAL the awaiting connection's close token fires
    /// at the release; on `MEETING_ENDED` it does not (left to the bind
    /// outcome). A bound connection is closed on both.
    #[tokio::test]
    async fn a_release_during_the_bind_binds_nothing_and_closes_by_cause() {
        for kind in [
            ReleaseKind::MeetingEnded,
            ReleaseKind::Removal(common::observability::labels::RemovalTrigger::HeartbeatTimeout),
        ] {
            let handle = registered("meeting-1").await;
            let awaiting = make_connection("awaiting", "user-1");
            let awaiting_close = awaiting.close.clone();
            let bound = make_connection("bound", "user-2");
            let bound_close = bound.close.clone();
            handle
                .admit_connection("meeting-1", awaiting, test_dial_key(), 2)
                .await;
            handle
                .admit_connection("meeting-1", bound, test_dial_key(), 2)
                .await;
            assert_eq!(
                handle.bind_connection("meeting-1", "bound", key(2)).await,
                BindOutcome::Bound
            );
            handle
                .end_meeting(
                    "meeting-1".to_string(),
                    "mc-1".to_string(),
                    kind,
                    Duration::from_secs(5),
                )
                .await
                .unwrap();
            assert!(
                bound_close.is_cancelled(),
                "{kind:?}: a bound connection closes"
            );
            assert_eq!(
                awaiting_close.is_cancelled(),
                kind.closes_awaiting_bind(),
                "{kind:?}: an awaiting connection closes only when the handler leaves"
            );
            assert_eq!(
                handle
                    .bind_connection("meeting-1", "awaiting", key(1))
                    .await,
                BindOutcome::NotHeld,
                "{kind:?}: a late answer binds nothing"
            );
            assert!(handle
                .sender_bindings()
                .holder_of(&MeetingKey::new("meeting-1"), key(1))
                .is_none());
        }
        // Control: the same answer with no release binds.
        let handle = registered("meeting-1").await;
        handle
            .admit_connection(
                "meeting-1",
                make_connection("awaiting", "user-1"),
                test_dial_key(),
                2,
            )
            .await;
        assert_eq!(
            handle
                .bind_connection("meeting-1", "awaiting", key(1))
                .await,
            BindOutcome::Bound
        );
    }

    /// A process-wide default dispatcher that is interested in every callsite
    /// SOMETIMES and enabled for none. tracing combines callsite interest
    /// across the global dispatcher and every scoped one, so with this
    /// installed no callsite can be cached `Interest::never` by a thread that
    /// had no subscriber — the race that made the log-capturing test below
    /// lose its capture under parallel load. Each event then re-checks the
    /// emitting thread's (scoped) subscriber. Installed once per test process;
    /// no other mh-service unit test sets a global default.
    struct AlwaysSometimes;

    impl tracing::Subscriber for AlwaysSometimes {
        fn register_callsite(
            &self,
            _: &'static tracing::Metadata<'static>,
        ) -> tracing::subscriber::Interest {
            tracing::subscriber::Interest::sometimes()
        }
        fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
            false
        }
        fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }
        fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
        fn event(&self, _: &tracing::Event<'_>) {}
        fn enter(&self, _: &tracing::span::Id) {}
        fn exit(&self, _: &tracing::span::Id) {}
    }

    fn install_always_sometimes_global_dispatcher() {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            tracing::subscriber::set_global_default(AlwaysSometimes)
                .expect("no other mh-service unit test sets a global default");
        });
    }

    /// The `SameMc` key-change WARN fires on a changed key and not on a
    /// same-key re-registration; neither blocks the upsert.
    #[tokio::test(flavor = "current_thread")]
    async fn a_same_mc_key_change_warns_and_a_same_key_reregistration_does_not() {
        #[derive(Clone, Default)]
        struct Capture(Arc<std::sync::Mutex<Vec<u8>>>);
        impl std::io::Write for Capture {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        impl Capture {
            fn contains(&self, needle: &str) -> bool {
                String::from_utf8_lossy(&self.0.lock().unwrap()).contains(needle)
            }
        }
        install_always_sometimes_global_dispatcher();
        let capture = Capture::default();
        let sink = capture.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_writer(move || sink.clone())
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);
        tracing::callsite::rebuild_interest_cache();
        let handle = registered("meeting-1").await;
        handle
            .register_meeting(
                "meeting-1".to_string(),
                make_registration("mc-1", "https://10.0.0.1:50052"),
                None,
                TEST_CAP,
            )
            .await
            .unwrap();
        assert!(
            capture.contains("Overwriting existing meeting registration"),
            "capture works"
        );
        assert!(!capture.contains("media_dial_key_changed"));
        let mut changed = make_registration("mc-1", "https://10.0.0.1:50052");
        changed.media_dial_key = MediaDialKey::from_wire(&[9; 32]).unwrap();
        handle
            .register_meeting("meeting-1".to_string(), changed, None, TEST_CAP)
            .await
            .unwrap();
        assert!(capture.contains("media_dial_key_changed"));
        assert_eq!(
            handle.media_dial_key("meeting-1").await,
            MediaDialKey::from_wire(&[9; 32]),
            "detection only: the upsert still installs the new key"
        );
    }

    #[tokio::test]
    async fn test_get_mc_endpoint_unregistered() {
        let handle = SessionManagerHandle::new_for_tests(test_admission());
        assert!(handle.get_mc_endpoint("nonexistent").await.is_none());
    }

    #[tokio::test]
    async fn a_fresh_handle_is_empty() {
        let handle = SessionManagerHandle::new_for_tests(test_admission());
        assert!(!handle.is_meeting_registered("any").await);
        assert_eq!(handle.active_connection_count().await, 0);
    }

    // -----------------------------------------------------------------------
    // Subscriber registry and sender bindings
    // -----------------------------------------------------------------------

    fn key(value: u32) -> SenderId {
        SenderId::from_wire(value).unwrap()
    }

    fn queue() -> Arc<crate::media::forward::EgressQueue> {
        Arc::new(crate::media::queue::SharedQueue::new(4))
    }

    #[test]
    fn a_registered_subscriber_resolves_and_an_unregistered_one_does_not() {
        // Both arms: the negative alone also passes for a registry that
        // resolves nothing at all.
        let subscribers = LocalSubscribers::new();
        let meeting = MeetingKey::new("m-1");
        subscribers.register(meeting.clone(), key(5), "conn-a", &queue());

        assert!(subscribers.load().egress_queue(&meeting, key(5)).is_some());
        assert!(
            subscribers.load().egress_queue(&meeting, key(6)).is_none(),
            "an unregistered ordinal must not resolve"
        );
        assert_eq!(subscribers.load().len(), 1);
    }

    #[test]
    fn unregistering_removes_only_that_subscriber() {
        let subscribers = LocalSubscribers::new();
        let meeting = MeetingKey::new("m-1");
        subscribers.register(meeting.clone(), key(5), "conn-5", &queue());
        subscribers.register(meeting.clone(), key(6), "conn-6", &queue());

        subscribers.unregister(&meeting, key(5), "conn-5");

        assert!(subscribers.load().egress_queue(&meeting, key(5)).is_none());
        assert!(
            subscribers.load().egress_queue(&meeting, key(6)).is_some(),
            "unregistering one subscriber must not disturb another"
        );
    }

    #[test]
    fn a_superseded_connection_teardown_does_not_clear_the_live_subscriber() {
        // SEC-2, the subscriber-registry twin of
        // `a_superseded_connection_teardown_does_not_clear_the_live_binding`.
        // `conn-1` and `conn-2` are the SAME participant reconnecting, so both
        // hold ordinal 5. `conn-2` registers second and wins the slot. When the
        // superseded `conn-1` tears down it must NOT clear `conn-2`'s egress
        // queue — an unconditional remove here leaves `conn-2` connected but
        // absent from the snapshot, so every frame addressed to it counts
        // `no_local_subscriber` and the participant goes permanently silent.
        let subscribers = LocalSubscribers::new();
        let meeting = MeetingKey::new("m-1");
        let live = queue();
        subscribers.register(meeting.clone(), key(5), "conn-1", &queue());
        subscribers.register(meeting.clone(), key(5), "conn-2", &live);

        subscribers.unregister(&meeting, key(5), "conn-1");

        let held = subscribers
            .load()
            .egress_queue(&meeting, key(5))
            .cloned()
            .expect("the live successor's queue must survive the superseded teardown");
        assert!(
            Arc::ptr_eq(&held, &live),
            "the slot must still hold conn-2's queue, not be cleared by conn-1's teardown"
        );

        // And a real teardown by the current holder still releases it.
        subscribers.unregister(&meeting, key(5), "conn-2");
        assert!(
            subscribers.load().egress_queue(&meeting, key(5)).is_none(),
            "the holder's own unregister must release the slot"
        );
    }

    #[test]
    fn a_subscriber_registered_in_one_meeting_does_not_resolve_in_another() {
        // The load-bearing arm. A `sender_id` is a 16-bit PER-MEETING ordinal,
        // so ordinal 5 exists concurrently in every meeting on this handler; a
        // registry keyed on the ordinal alone would resolve meeting B's frames
        // onto meeting A's subscriber. Both arms, because the negative alone
        // also passes for a registry that resolves nothing anywhere.
        let subscribers = LocalSubscribers::new();
        let meeting_a = MeetingKey::new("meeting-a");
        let meeting_b = MeetingKey::new("meeting-b");
        subscribers.register(meeting_a.clone(), key(5), "conn-a", &queue());

        assert!(
            subscribers
                .load()
                .egress_queue(&meeting_a, key(5))
                .is_some(),
            "ordinal 5 must resolve within its own meeting"
        );
        assert!(
            subscribers
                .load()
                .egress_queue(&meeting_b, key(5))
                .is_none(),
            "ordinal 5 is meeting A's; resolving it in meeting B is cross-tenant leakage"
        );
    }

    #[test]
    fn an_ordinal_is_held_by_the_participant_that_bound_it() {
        let bindings = SenderBindings::new();
        let meeting = MeetingKey::new("m-1");

        bindings
            .bind(meeting.clone(), "participant-a", "conn-a", key(5))
            .expect("a free ordinal must bind");

        assert_eq!(
            bindings.holder_of(&meeting, key(5)),
            Some("participant-a".to_string())
        );
        assert_eq!(
            bindings.holder_of(&meeting, key(6)),
            None,
            "an unclaimed ordinal has no holder"
        );
    }

    #[test]
    fn a_second_participant_cannot_take_an_ordinal_the_first_holds() {
        // THE reason this type exists. Overwriting here would blackhole the
        // incumbent and hand its edges to the newcomer — one participant's
        // frames delivered to another participant's subscribers.
        let bindings = SenderBindings::new();
        let meeting = MeetingKey::new("m-1");
        bindings
            .bind(meeting.clone(), "participant-a", "conn-a", key(5))
            .expect("a free ordinal must bind");

        let refused = bindings.bind(meeting.clone(), "participant-b", "conn-b", key(5));

        assert_eq!(
            refused,
            Err(BindConflict::HeldByAnotherParticipant),
            "a second participant claiming a held ordinal must be refused, not accepted"
        );
        assert_eq!(
            bindings.holder_of(&meeting, key(5)),
            Some("participant-a".to_string()),
            "INCUMBENT WINS: the refusal must leave the incumbent's binding exactly as it was. \
             A refusal that also clears or overwrites the entry would deny both participants"
        );
    }

    #[test]
    fn the_same_participant_reconnecting_takes_over_its_own_ordinal() {
        // Self-collision crosses no media between participants, so it is not an
        // anomaly and must not be refused — a reconnect would otherwise be
        // permanently unable to start media until the old connection tore down.
        let bindings = SenderBindings::new();
        let meeting = MeetingKey::new("m-1");
        bindings
            .bind(meeting.clone(), "participant-a", "conn-1", key(5))
            .expect("a free ordinal must bind");

        bindings
            .bind(meeting.clone(), "participant-a", "conn-2", key(5))
            .expect("the same participant reconnecting must not be treated as a collision");

        assert_eq!(
            bindings.holder_of(&meeting, key(5)),
            Some("participant-a".to_string())
        );
    }

    #[test]
    fn unbinding_releases_the_ordinal_for_another_participant() {
        let bindings = SenderBindings::new();
        let meeting = MeetingKey::new("m-1");
        bindings
            .bind(meeting.clone(), "participant-a", "conn-a", key(5))
            .expect("a free ordinal must bind");

        bindings.unbind(&meeting, key(5), "conn-a");

        assert_eq!(bindings.holder_of(&meeting, key(5)), None);
        bindings
            .bind(meeting.clone(), "participant-b", "conn-b", key(5))
            .expect("a released ordinal must be claimable again");
    }

    #[test]
    fn a_superseded_connection_teardown_does_not_clear_the_live_binding() {
        // The control-about-a-control case. `conn-1` is superseded by `conn-2`
        // for the same participant; when `conn-1` finally tears down it must NOT
        // release the ordinal, because `conn-2` is still using it. A
        // clear-anyway unbind does not break `conn-2`'s running session — the
        // session holds its own `SenderId` — it silently frees the ordinal for
        // the uniqueness check, so the collision guard goes quiet rather than
        // anything visibly failing. That is why this is a test and not a comment.
        let bindings = SenderBindings::new();
        let meeting = MeetingKey::new("m-1");
        bindings
            .bind(meeting.clone(), "participant-a", "conn-1", key(5))
            .expect("a free ordinal must bind");
        bindings
            .bind(meeting.clone(), "participant-a", "conn-2", key(5))
            .expect("the same participant reconnecting must not be treated as a collision");

        bindings.unbind(&meeting, key(5), "conn-1");

        assert_eq!(
            bindings.holder_of(&meeting, key(5)),
            Some("participant-a".to_string()),
            "a superseded connection must not release an ordinal it no longer holds"
        );
        assert_eq!(
            bindings.bind(meeting.clone(), "participant-b", "conn-b", key(5)),
            Err(BindConflict::HeldByAnotherParticipant),
            "the uniqueness guard must still be armed after the superseded teardown — this is \
             the assertion that fails if `unbind` clears unconditionally"
        );
    }

    #[test]
    fn one_ordinal_is_held_independently_in_two_meetings() {
        // Sender ids are per-meeting ordinals (`internal.proto`): ordinal 5
        // exists concurrently in every meeting on this handler. A collision in
        // meeting A must say nothing about meeting B — a registry keyed on the
        // ordinal alone would refuse legitimate bindings AND, keyed the other
        // way, would let meeting B's forward path resolve an ordinal minted in
        // meeting A.
        let bindings = SenderBindings::new();
        let meeting_a = MeetingKey::new("meeting-a");
        let meeting_b = MeetingKey::new("meeting-b");

        bindings
            .bind(meeting_a.clone(), "participant-a", "conn-a", key(5))
            .expect("a free ordinal must bind");
        bindings
            .bind(meeting_b.clone(), "participant-b", "conn-b", key(5))
            .expect("the same ordinal in a DIFFERENT meeting is not a collision");

        assert_eq!(
            bindings.holder_of(&meeting_a, key(5)),
            Some("participant-a".to_string())
        );
        assert_eq!(
            bindings.holder_of(&meeting_b, key(5)),
            Some("participant-b".to_string()),
            "each meeting holds its own ordinal 5; conflating them is cross-tenant leakage"
        );
    }

    // =======================================================================
    // Story 2 R-20 / R-21: ownership, the registration cap, and release.
    // Driven on an UNSPAWNED actor so the handlers run synchronously and the
    // maps the RPC never exposes (notifiers, emptied connection entries) can
    // be inspected directly.
    // =======================================================================

    fn unspawned_actor() -> SessionManagerActor {
        SessionManagerHandle::new_with_parts_for_tests(test_admission()).1
    }

    #[test]
    fn ownership_is_a_byte_exact_comparison_with_no_normalisation() {
        assert_eq!(Ownership::of("mc-1", "mc-1"), Ownership::SameMc);
        for different in ["mc-2", "MC-1", " mc-1", "mc-1 ", "", "mc-1\u{0}"] {
            assert_eq!(
                Ownership::of("mc-1", different),
                Ownership::DifferentMc,
                "{different:?} must not match mc-1: any normalisation widens the accept set"
            );
        }
    }

    #[test]
    fn the_cap_refuses_only_a_new_meeting_id() {
        let mut actor = unspawned_actor();
        actor
            .handle_register_meeting(
                "m-1".into(),
                make_registration("mc-1", "https://mc"),
                None,
                1,
            )
            .unwrap();

        // The held meeting re-registers at the cap: admitted.
        assert!(actor
            .handle_register_meeting(
                "m-1".into(),
                make_registration("mc-1", "https://mc"),
                None,
                1
            )
            .is_ok());
        // A new one: refused, with the counts, and nothing inserted.
        assert_eq!(
            actor
                .handle_register_meeting(
                    "m-2".into(),
                    make_registration("mc-1", "https://mc"),
                    None,
                    1
                )
                .unwrap_err(),
            RegisterRefusal::MeetingCapReached { held: 1, cap: 1 }
        );
        assert!(!actor.state.registered_meetings.contains_key("m-2"));
    }

    /// Release closes every BOUND connection on every cause, an awaiting-bind
    /// one only when the handler is leaving (ADR-0039 §6), and reclaims the
    /// registration and the connection entries either way.
    #[test]
    fn release_closes_bound_connections_and_awaiting_ones_only_on_removal() {
        for kind in [
            ReleaseKind::MeetingEnded,
            ReleaseKind::Removal(common::observability::labels::RemovalTrigger::ApplyLag),
            ReleaseKind::NoCause,
        ] {
            let mut actor = unspawned_actor();
            actor
                .handle_register_meeting(
                    "m-1".into(),
                    make_registration("mc-1", "https://mc"),
                    None,
                    TEST_CAP,
                )
                .unwrap();
            let bound = make_connection("conn-bound", "user-1");
            let bound_close = bound.close.clone();
            let awaiting = make_connection("conn-awaiting", "user-2");
            let awaiting_close = awaiting.close.clone();
            actor.handle_admit_connection("m-1".into(), bound, test_dial_key(), TEST_CAP);
            actor.handle_admit_connection("m-1".into(), awaiting, test_dial_key(), TEST_CAP);
            assert_eq!(
                actor.handle_bind_connection("m-1", "conn-bound", SenderId::from_wire(3).unwrap()),
                BindOutcome::Bound
            );

            actor.handle_end_meeting("m-1", "mc-1", kind);
            assert!(bound_close.is_cancelled(), "{kind:?}");
            assert_eq!(
                awaiting_close.is_cancelled(),
                kind.closes_awaiting_bind(),
                "{kind:?}"
            );
            assert!(!actor.state.registered_meetings.contains_key("m-1"));
            assert!(!actor.state.active_connections.contains_key("m-1"));
        }
    }

    #[test]
    fn a_mismatched_release_mutates_nothing_and_an_unknown_one_is_a_no_op() {
        let mut actor = unspawned_actor();
        actor
            .handle_register_meeting(
                "m-1".into(),
                make_registration("mc-1", "https://mc"),
                None,
                TEST_CAP,
            )
            .unwrap();
        let conn = make_connection("conn-1", "user-1");
        let close = conn.close.clone();
        actor.handle_admit_connection("m-1".into(), conn, test_dial_key(), TEST_CAP);

        assert_eq!(
            actor.handle_end_meeting("m-1", "mc-2", ReleaseKind::MeetingEnded),
            MeetingTeardownOutcome::RejectedOwnership
        );
        assert!(actor.state.registered_meetings.contains_key("m-1"));
        assert!(!close.is_cancelled());

        assert_eq!(
            actor.handle_end_meeting("nope", "mc-1", ReleaseKind::MeetingEnded),
            MeetingTeardownOutcome::UnknownMeeting
        );
    }

    /// An admission that lands after the meeting was released (the key lookup
    /// passed, then `EndMeeting` ran) inserts nothing into a map nothing will
    /// ever release again; the caller closes it DECLINED.
    #[test]
    fn an_admission_for_a_released_meeting_inserts_nothing() {
        let mut actor = unspawned_actor();
        let conn = make_connection("conn-1", "user-1");
        assert_eq!(
            actor.handle_admit_connection("released".into(), conn, test_dial_key(), TEST_CAP),
            AdmitOutcome::MeetingNotHeld
        );
        assert!(!actor.state.active_connections.contains_key("released"));
    }

    /// Check-to-use (security F-SEC-1): a token verified against K1 is NOT
    /// admitted once the meeting was re-registered with K2 between the key
    /// lookup and admission; a token verified against K2 is.
    #[test]
    fn an_admission_verified_under_a_replaced_key_inserts_nothing() {
        let mut actor = unspawned_actor();
        actor
            .handle_register_meeting(
                "m-1".into(),
                make_registration("mc-1", "https://mc"),
                None,
                TEST_CAP,
            )
            .unwrap();
        let k1 = test_dial_key();
        let k2 = MediaDialKey::from_wire(&[9; 32]).unwrap();
        let mut rekeyed = make_registration("mc-1", "https://mc");
        rekeyed.media_dial_key = k2;
        actor
            .handle_register_meeting("m-1".into(), rekeyed, None, TEST_CAP)
            .unwrap();
        assert_eq!(
            actor.handle_admit_connection("m-1".into(), make_connection("c1", "u"), k1, TEST_CAP),
            AdmitOutcome::MeetingNotHeld
        );
        assert!(!actor.state.active_connections.contains_key("m-1"));
        assert_eq!(
            actor.handle_admit_connection("m-1".into(), make_connection("c2", "u"), k2, TEST_CAP),
            AdmitOutcome::Admitted
        );
    }

    /// A pending-cap refusal leaves no husk entry behind.
    #[test]
    fn a_pending_cap_refusal_leaves_no_husk() {
        let mut actor = unspawned_actor();
        actor
            .handle_register_meeting(
                "m-1".into(),
                make_registration("mc-1", "https://mc"),
                None,
                TEST_CAP,
            )
            .unwrap();
        assert_eq!(
            actor.handle_admit_connection(
                "m-1".into(),
                make_connection("c", "u"),
                test_dial_key(),
                0
            ),
            AdmitOutcome::PendingCapReached
        );
        assert!(!actor.state.active_connections.contains_key("m-1"));
    }

    /// An apply message as the gRPC handler would queue it, carrying one
    /// A<->B pair of egress streams and A server-muted, so an install is
    /// visible in routes, edges, generation AND the muted set.
    fn queued_apply(
        meeting_id: &str,
        generation: u64,
        respond_to: oneshot::Sender<ApplyOutcome>,
    ) -> ConfigApplyMessage {
        use mh_test_utils::media_policy::{egress, register_request_muted};
        let limits = crate::config::PolicyLimits::for_tests();
        let request = register_request_muted(
            meeting_id,
            generation,
            vec![egress(1, 5, 0, 6), egress(2, 6, 0, 5)],
            &[6],
        );
        ConfigApplyMessage::ApplyPolicy {
            policy: Box::new(MeetingPolicy::from_request(&request, &limits).unwrap()),
            max_total_egress_edges: limits.max_total_egress_edges,
            respond_to,
        }
    }

    /// Race A (story 2 R-20): an apply queued before `EndMeeting` released its
    /// meeting, and run after it, installs NOTHING, and the refusal is counted.
    ///
    /// The positive control comes first and is what makes the refusal
    /// meaningful: the SAME apply shape, run while the meeting is registered,
    /// DOES install (routes, edges, generation, muted set). Without it, a
    /// refusal assertion would also pass on a fixture that could never have
    /// installed at all.
    #[test]
    fn an_apply_queued_before_a_release_and_run_after_it_installs_nothing() {
        use common::observability::testing::MetricAssertion;
        // Snapshot BEFORE building the actor: its counter handles bind to the
        // recorder current at construction.
        let snap = MetricAssertion::snapshot();
        let mut actor = unspawned_actor();
        let key = MeetingKey::new("m-1");
        let a = SenderId::from_wire(6).unwrap();
        actor
            .handle_register_meeting(
                "m-1".into(),
                make_registration("mc-1", "https://mc"),
                None,
                TEST_CAP,
            )
            .unwrap();

        // POSITIVE CONTROL: registered, so this apply installs.
        let (tx, mut rx) = oneshot::channel();
        actor.handle_config_apply(queued_apply("m-1", 5, tx));
        assert_eq!(rx.try_recv().unwrap(), ApplyOutcome::Applied);
        let installed = actor.routing.load();
        assert_eq!(installed.total_edges(), 2, "control: the edges installed");
        assert_eq!(installed.generation_for(&key), 5);
        assert!(
            installed.is_server_muted(&key, a),
            "control: the mute installed"
        );

        // The release (the registering MC, so it releases).
        assert_eq!(
            actor.handle_end_meeting("m-1", "mc-1", ReleaseKind::MeetingEnded),
            MeetingTeardownOutcome::Released
        );
        let decisions_before = actor.admission_window.decisions();

        // RACE A: the carrying RPC already timed out, so its receiver is gone.
        // The generation is ABOVE the released one's forgotten 0, i.e. exactly
        // the arm that would install without the guard.
        let (tx, rx) = oneshot::channel();
        drop(rx);
        actor.handle_config_apply(queued_apply("m-1", 6, tx));

        let after = actor.routing.load();
        assert!(after.routes_for(&key).is_none(), "no routes resurrected");
        assert_eq!(after.total_edges(), 0, "no edge budget re-consumed");
        assert_eq!(after.generation_for(&key), 0, "generation stays forgotten");
        assert!(!after.is_server_muted(&key, a), "no muted set resurrected");
        assert!(
            !actor.state.registered_meetings.contains_key("m-1"),
            "the refusal does not re-register the meeting"
        );
        assert_eq!(
            actor.admission_window.decisions(),
            decisions_before,
            "a refusal is not an admission decision"
        );
        snap.counter("mh_media_released_meeting_apply_refusals_total")
            .with_labels(&[("key_custody", "operator")])
            .assert_delta(1);
    }

    /// A release INSIDE one live RPC (the reply is still awaited): the guard
    /// replies `RejectedStale`, which the handler counts as usual, and ALSO
    /// counts its own refusal. The two series are not disjoint by design.
    #[test]
    fn a_refusal_with_a_live_receiver_replies_rejected_stale() {
        use common::observability::testing::MetricAssertion;
        let snap = MetricAssertion::snapshot();
        let mut actor = unspawned_actor();

        let (tx, mut rx) = oneshot::channel();
        actor.handle_config_apply(queued_apply("never-registered", 1, tx));

        assert_eq!(rx.try_recv().unwrap(), ApplyOutcome::RejectedStale);
        assert_eq!(actor.routing.load().total_edges(), 0);
        snap.counter("mh_media_released_meeting_apply_refusals_total")
            .with_labels(&[("key_custody", "operator")])
            .assert_delta(1);
    }

    /// Every meeting-keyed map reclaims its entry: emptied connection entries
    /// are dropped.
    #[test]
    fn meeting_keyed_maps_do_not_keep_husks() {
        let mut actor = unspawned_actor();
        actor
            .handle_register_meeting(
                "m-1".into(),
                make_registration("mc-1", "https://mc"),
                None,
                TEST_CAP,
            )
            .unwrap();
        actor.handle_admit_connection(
            "m-1".into(),
            make_connection("conn-1", "user-1"),
            test_dial_key(),
            TEST_CAP,
        );
        assert!(actor.handle_remove_connection("m-1", "conn-1"));
        assert!(
            !actor.state.active_connections.contains_key("m-1"),
            "an emptied meeting entry is dropped"
        );
    }

    // =======================================================================
    // Story 4 MH-2: the heartbeat as the ACTOR builds it.
    // Driven on an UNSPAWNED actor: what the actor would put in a beat is read
    // through `build_beat` / `emit_due_beats` directly, deterministically.
    // =======================================================================

    /// Operations F1: an actor that never answers `ShedAll` (here: built and
    /// never run, holding one meeting) cannot hold the drain past its budget.
    /// The coordinator gives up after `SHED_BUDGET`, reports the shed as not
    /// completed, still lingers and cancels — all inside the shutdown margin.
    #[tokio::test(start_paused = true)]
    async fn an_unanswered_shed_cannot_hold_the_drain_past_its_budget() {
        use crate::config::{CLOSE_SESSION_LINGER, SHUTDOWN_MARGIN_SECONDS};
        use crate::drain::{self, DrainExit, SHED_BUDGET};
        let (handle, actor) = SessionManagerHandle::new_with_parts_for_tests(test_admission());
        actor.held.send_replace(1); // as if one meeting were held
        let (drain_tx, _rx) = drain::channel();
        let shutdown = CancellationToken::new();
        let window = Duration::from_secs(30);
        let started = tokio::time::Instant::now();
        let outcome = drain::run(&handle, &drain_tx, window, &shutdown).await;
        assert_eq!(outcome.exit, DrainExit::Deadline);
        assert!(!outcome.shed_completed, "said, never silent");
        assert_eq!(outcome.shed, 0);
        assert!(shutdown.is_cancelled());
        let total = tokio::time::Instant::now() - started;
        assert_eq!(total, window + SHED_BUDGET + CLOSE_SESSION_LINGER);
        assert!(total < window + Duration::from_secs(SHUTDOWN_MARGIN_SECONDS));
        drop(actor);
    }

    fn heartbeat_actor() -> (
        SessionManagerHandle,
        SessionManagerActor,
        mpsc::Receiver<SenderCommand>,
    ) {
        use rand::SeedableRng;
        let (tx, rx) = mpsc::channel(heartbeat::HEARTBEAT_QUEUE_CAPACITY);
        let (handle, actor) = SessionManagerHandle::new_with_heartbeat_for_tests(
            test_admission(),
            HeartbeatSetup {
                handler_id: "mh-unit".to_string(),
                commands: tx,
                rng: rand::rngs::SmallRng::seed_from_u64(1),
                drain: crate::drain::channel().1,
                owner_silence_timeout: Duration::from_secs(300),
            },
        );
        (handle, actor, rx)
    }

    fn beats(rx: &mut mpsc::Receiver<SenderCommand>) -> Vec<OutboundBeat> {
        let mut out = Vec::new();
        while let Ok(command) = rx.try_recv() {
            if let SenderCommand::Beat(beat) = command {
                out.push(beat);
            }
        }
        out
    }

    /// A wedged actor sends NO heartbeat: the beat is built inside the actor,
    /// so an actor that is not running (here: never spawned, with a meeting
    /// registered) produces nothing however long time runs. Positive arm:
    /// the same actor, once running, beats.
    #[tokio::test(start_paused = true)]
    async fn a_wedged_actor_sends_no_heartbeat_and_a_running_one_does() {
        let (_handle, mut actor, mut rx) = heartbeat_actor();
        actor
            .handle_register_meeting(
                "m-1".into(),
                make_registration("mc-1", "https://mc"),
                None,
                TEST_CAP,
            )
            .unwrap();
        tokio::time::advance(mh_test_utils::media_policy::TEST_HEARTBEAT_INTERVAL * 5).await;
        assert!(beats(&mut rx).is_empty(), "no live actor, no beat");

        tokio::spawn(actor.run());
        tokio::time::advance(mh_test_utils::media_policy::TEST_HEARTBEAT_INTERVAL).await;
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        let sent = beats(&mut rx);
        assert!(!sent.is_empty(), "positive arm: a running actor beats");
        assert_eq!(sent[0].request.mc_id, "mc-1");
    }

    /// A full config-apply mailbox is TRANSIENT: the beat keeps reporting the
    /// installed generation (lag) and NO `apply_refusal`. Positive arm: once
    /// the queued applies run, the beat reports the advanced generation.
    #[tokio::test]
    async fn a_full_config_mailbox_shows_as_lag_never_as_a_refusal() {
        let (handle, mut actor, _rx) = heartbeat_actor();
        actor
            .handle_register_meeting(
                "m-1".into(),
                make_registration("mc-1", "https://mc"),
                None,
                TEST_CAP,
            )
            .unwrap();
        let (tx, _) = oneshot::channel();
        actor.handle_config_apply(queued_apply("m-1", 4, tx));
        assert_eq!(
            actor.build_beat("m-1").unwrap().request.applied_generation,
            4
        );

        // Fill the mailbox: nothing drains it (the actor is not running).
        let limits = crate::config::PolicyLimits::for_tests();
        let policy = |g| {
            MeetingPolicy::from_request(
                &mh_test_utils::media_policy::register_request(
                    "m-1",
                    g,
                    vec![mh_test_utils::media_policy::egress(1, 5, 0, 6)],
                ),
                &limits,
            )
            .unwrap()
        };
        let mut queued = 0_u64;
        loop {
            // A zero reply bound: an apply that was ENQUEUED returns
            // `Timeout` at once (nothing drains it); the first that does not
            // fit returns `MailboxFull`. Anything else is a broken rig.
            let outcome = handle
                .apply_policy(
                    policy(5 + queued),
                    limits.max_total_egress_edges,
                    Duration::ZERO,
                )
                .await;
            if outcome == ApplyOutcome::Failed(ApplyFailure::MailboxFull) {
                break;
            }
            assert_eq!(
                outcome,
                ApplyOutcome::Failed(ApplyFailure::Timeout),
                "an enqueued apply times out; anything else is a broken rig"
            );
            queued += 1;
            assert!(
                queued <= CONFIG_APPLY_CHANNEL_BUFFER as u64,
                "the mailbox must fill"
            );
        }
        let beat = actor.build_beat("m-1").unwrap().request;
        assert_eq!(beat.applied_generation, 4, "lag: the installed generation");
        assert_eq!(
            beat.apply_refusal,
            proto_gen::dark_tower::internal::v1::ApplyRefusal::Unspecified as i32,
            "a transient failure is never a refusal"
        );

        // Drain: the queued applies run, and the beat advances.
        while let Ok(message) = actor.config_receiver.try_recv() {
            actor.handle_config_apply(message);
        }
        assert_eq!(
            actor.build_beat("m-1").unwrap().request.applied_generation,
            4 + queued,
            "every queued apply ran, in order"
        );
    }

    /// The connection set is THIS meeting's begun-not-Disconnected set:
    /// present for an admitted connection (including one still awaiting its
    /// `sender_id`), absent once
    /// removed — `connection.rs` removes it BEFORE sending
    /// `NotifyParticipantDisconnected`, so a disconnect whose notify exhausted
    /// its retries is already out of the set — and never another meeting's.
    #[test]
    fn the_connection_set_is_this_meetings_active_connections_only() {
        let (_handle, mut actor, _rx) = heartbeat_actor();
        for m in ["m-1", "m-2"] {
            actor
                .handle_register_meeting(
                    m.into(),
                    make_registration("mc-1", "https://mc"),
                    None,
                    TEST_CAP,
                )
                .unwrap();
        }
        actor.handle_admit_connection(
            "m-1".into(),
            make_connection("c-active", "u-1"),
            test_dial_key(),
            TEST_CAP,
        );
        actor.handle_admit_connection(
            "m-1".into(),
            make_connection("c-leaving", "u-2"),
            test_dial_key(),
            TEST_CAP,
        );
        actor.handle_admit_connection(
            "m-2".into(),
            make_connection("c-other", "u-3"),
            test_dial_key(),
            TEST_CAP,
        );

        let mut set = actor.build_beat("m-1").unwrap().request.connection_ids;
        set.sort();
        assert_eq!(
            set,
            ["c-active", "c-leaving"],
            "active only, this meeting only"
        );

        assert!(actor.handle_remove_connection("m-1", "c-leaving"));
        assert_eq!(
            actor.build_beat("m-1").unwrap().request.connection_ids,
            ["c-active"],
            "a removed connection is gone whatever its Disconnected notify does"
        );
        assert_eq!(
            actor.build_beat("m-2").unwrap().request.connection_ids,
            ["c-other"]
        );
    }

    /// The source-order half of the connection-set rule: EVERY site in
    /// `connection.rs` that sends `NotifyParticipantDisconnected` first
    /// removes the connection from the actor (within the same fn), so a
    /// notify exhausting `MAX_RETRY_ATTEMPTS` can never keep it in a
    /// heartbeat. The site count is pinned so a new site fails here loudly.
    #[test]
    fn every_disconnected_site_removes_the_connection_first() {
        let source = include_str!("../webtransport/connection.rs");
        let production = &source[..source.find("#[cfg(test)]").expect("the test module")];
        let mut sites = 0;
        for (at, _) in production.match_indices(".notify_participant_disconnected(") {
            let fn_start = production[..at].rfind("fn ").expect("inside a fn");
            let body = &production[fn_start..at];
            assert!(
                body.contains(".remove_connection(meeting_id, connection_id)"),
                "a NotifyParticipantDisconnected site whose fn does not remove the connection \
                 first: {}",
                &production[fn_start..(fn_start + 80).min(at)]
            );
            sites += 1;
        }
        assert_eq!(
            sites, 2,
            "the Disconnected sites are serve_session and close_declined_connection"
        );
    }

    /// `mh_media_meetings_without_clients` exists at 0 from construction,
    /// before any tick (an absent series must not read as "no zombies").
    #[test]
    fn meetings_without_clients_is_published_at_zero_on_construction() {
        use common::observability::testing::MetricAssertion;
        let snap = MetricAssertion::snapshot();
        let _actor = unspawned_actor();
        snap.gauge("mh_media_meetings_without_clients")
            .with_labels(&[("key_custody", "operator")])
            .assert_value(0.0);
    }

    fn evictions(rx: &mut mpsc::Receiver<SenderCommand>) -> Vec<String> {
        let mut out = Vec::new();
        while let Ok(command) = rx.try_recv() {
            if let SenderCommand::Evict { endpoint } = command {
                out.push(endpoint);
            }
        }
        out
    }

    /// The sender's channel for an MC endpoint is evicted exactly when NO
    /// registration references it any more: not while another meeting still
    /// uses it (distinguishing arm), yes once the last one is released, and
    /// yes for an endpoint a re-registration moved off.
    #[test]
    fn an_endpoint_is_evicted_only_when_no_registration_references_it() {
        let (_handle, mut actor, mut rx) = heartbeat_actor();
        for m in ["m-1", "m-2"] {
            actor
                .handle_register_meeting(
                    m.into(),
                    make_registration("mc-1", "http://e"),
                    None,
                    TEST_CAP,
                )
                .unwrap();
        }
        actor.handle_end_meeting("m-1", "mc-1", ReleaseKind::MeetingEnded);
        assert!(
            evictions(&mut rx).is_empty(),
            "m-2 still references the endpoint"
        );
        actor.handle_end_meeting("m-2", "mc-1", ReleaseKind::MeetingEnded);
        assert_eq!(
            evictions(&mut rx),
            ["http://e"],
            "the last reference is gone"
        );

        actor
            .handle_register_meeting(
                "m-3".into(),
                make_registration("mc-1", "http://f"),
                None,
                TEST_CAP,
            )
            .unwrap();
        actor
            .handle_register_meeting(
                "m-3".into(),
                make_registration("mc-1", "http://g"),
                None,
                TEST_CAP,
            )
            .unwrap();
        assert_eq!(
            evictions(&mut rx),
            ["http://f"],
            "moved off by re-registration"
        );
    }
}
