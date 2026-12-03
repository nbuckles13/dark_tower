//! One push worker per (meeting, handler): the MC→MH `RegisterMeeting` driver
//! (ADR-0036 §8; story 2 R-4).
//!
//! # Why a worker, and why one per handler
//!
//! Story 1 pushed once, at the first join, from a task spawned on the joining
//! connection. Story 2 re-pushes the FULL snapshot on every structural change
//! (join, leave, capability, mute), and spawning a task per change breaks two
//! things MH relies on:
//!
//! - a task that rendered an OLDER state could take its generation later and get
//!   the HIGHER number, so MH installs stale content and ignores the fresh one
//!   as stale — silent misrouting under a confirm that reads `match`; and
//! - with correct numbering, out-of-order arrival makes push N see applied
//!   N+1, which the retry loop reads as a transient mismatch, retries N (which
//!   MH ignores), and fails loudly on a policy that is actually newer.
//!
//! So the meeting actor — the single writer — renders and takes the generation,
//! then publishes `(generation, snapshot)` here through a `tokio::sync::watch`.
//! The watch is latest-wins, so a burst of changes coalesces, and this worker
//! pushes one handler's snapshots strictly in order.
//!
//! # Lifetime is the MEETING's, never a connection's
//!
//! The worker runs under the meeting actor's cancellation token. A
//! leave-triggered push must not be cancelled by the leave that caused it.
//!
//! # When nothing is sent
//!
//! The worker remembers the last generation MH CONFIRMED. A publish carrying
//! that generation is a no-op — no RPC — which is how "a cross-handler join
//! changes nothing on this handler" costs MH nothing. The actor publishes with
//! `send_replace` on EVERY reconcile, never behind an equality guard, so a
//! push that failed (and is therefore unconfirmed) is re-sent by the next
//! structural change of any kind even when this handler's snapshot did not
//! change. Recovery from a failed push is therefore "the next structural
//! change"; a push still unapplied shows up as applied-sequence lag on the
//! handler's heartbeat (ADR-0039 §1/§2), and a restarted MH is a new
//! incarnation that MC replaces rather than re-programs. A participant reconnect is not a structural change and
//! does not re-push.
//!
//! # After an MC restart: adopt MH's number
//!
//! [`PolicyGenerations`] is process memory; MH is not. A restarted MC pushes
//! generation 1 into a meeting MH holds at K. MH truthfully echoes K, so on a
//! classified `generation_mismatch` with `applied > sent` the worker adopts K
//! as a floor ([`PolicyGenerations::adopt_floor`]) and re-pushes at K+1 —
//! strictly above, because MH treats an equal generation as a no-op even when
//! the content differs. The re-push also replaces MH's pre-restart table
//! wholesale, so the window in which MH forwards under a stale topology is one
//! round trip after the first post-restart structural change. A lost or
//! restarted MH is a different case with a different remedy: it is a new
//! incarnation, so MC replaces the handler (ADR-0039 §3), never re-programs it.
//!
//! What no push can correct: a client→MH connection that OUTLIVES an MC
//! restart keeps the sender binding MH made when it connected, so if the
//! client's post-restart rejoin yields a different `sender_id`, frames on that
//! connection match no edge. A client that fully reconnects its MH transport
//! re-binds and recovers; closing the gap needs the client or MC to drop the MH
//! transport on MC-side session loss.
//!
//! # Retryable versus terminal
//!
//! Split per [`PushDisposition`]: `generation_mismatch` and
//! `no_applied_generation` are transient apply failures and consume retries (an
//! identical re-send is an idempotent MH no-op), while
//! `transport_mode_mismatch` is terminal — a version-skewed handler does not
//! become correct after backoff. A newer published snapshot abandons the retry
//! loop in favour of the newer snapshot.
//!
//! # Reporting registration back to the meeting actor (ADR-0039 §3)
//!
//! A handler enters the client-facing set only once its `RegisterMeeting` is
//! acked (register before token). The worker reports that, and the initial
//! failure the actor must not wait past, through its [`RegistrationReporter`]:
//! a non-blocking send on an unbounded channel the meeting actor drains in its
//! own `select!` arm — the actor never awaits MH inside a turn, and the worker
//! never holds anything that reaches back into a turn. At most two reports per
//! worker (one initial failure, then one `Registered`), so the channel is
//! bounded in practice. The reporter's `Drop` sends the initial failure if no
//! verdict was ever sent (a panicked, aborted or cancelled worker), so a parked
//! first join always gets a terminal event.
//!
//! # No key material
//!
//! A job carries a generation and a [`HandlerAssignment`] — sender ids, slot
//! ids, behaviours. No KEK, no transmit key, no identity key. A registration
//! report carries a handler id and ref only.

use super::assignment::HandlerAssignment;
use super::assignment::HandlerId;
use super::confirm::{PolicyPushOutcome, PushDisposition};
use super::generation::PolicyGenerations;
use super::placement::HandlerEndpoint;
use crate::errors::McError;
use crate::grpc::mh_client::{MeetingProgramming, MhRegistrationClient};
use crate::observability::metrics;
use std::num::{NonZeroU32, NonZeroU64};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn, Instrument};

/// Attempts per published snapshot before the worker gives up on it.
const MAX_REGISTER_ATTEMPTS: u32 = 3;

/// Backoff between attempts (one fewer entry than attempts).
pub(crate) const REGISTER_BACKOFF_DELAYS: [Duration; 2] =
    [Duration::from_secs(1), Duration::from_secs(2)];

/// The longest a worker's FIRST snapshot can take to settle without an ack:
/// every attempt hits its connect + RPC timeout, plus the backoffs between
/// them. THE one derivation of "how long registration may take" (story 4
/// MC-C): folded into the published replacement retry budget
/// (`media_routing::replacement::ReplacementTiming::retry_budget`), so the
/// awaiting-handler page and the env-test ceilings move with these constants.
#[must_use]
pub fn initial_registration_bound() -> Duration {
    let per_attempt =
        crate::grpc::mh_client::MH_RPC_TIMEOUT + crate::grpc::mh_client::MH_CONNECT_TIMEOUT;
    let backoffs: Duration = REGISTER_BACKOFF_DELAYS.iter().sum();
    per_attempt * MAX_REGISTER_ATTEMPTS + backoffs
}

/// One snapshot for one handler, and the generation the actor took for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PushJob {
    /// The number this snapshot is pushed under.
    pub generation: NonZeroU64,
    /// The handler's complete forwarding policy for the meeting.
    pub assignment: HandlerAssignment,
}

/// What every push from one worker shares.
pub struct PushTarget {
    /// The MH registration client.
    pub mh_client: Arc<dyn MhRegistrationClient>,
    /// The shared generation registry (for floor adoption).
    pub policy_generations: Arc<PolicyGenerations>,
    /// The meeting being programmed.
    pub meeting_id: String,
    /// This MC's id.
    pub mc_id: String,
    /// This MC's advertised gRPC endpoint, for MH→MC callbacks.
    pub mc_grpc_endpoint: String,
    /// The handler this worker programs.
    pub handler: HandlerEndpoint,
    /// `RegisterMeetingRequest.heartbeat_interval_ms` (MC's derived interval).
    pub heartbeat_interval_ms: u32,
    /// `RegisterMeetingRequest.media_dial_public_key`: the PUBLIC half of the
    /// meeting's dial key (ADR-0039 §5). Only these 32 bytes reach the
    /// worker — never the signing key.
    pub media_dial_public_key: [u8; 32],
    /// Where this worker reports its handler's registration verdict.
    pub registration: RegistrationReporter,
}

/// A handler's registration verdict, as its push worker reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegistrationOutcome {
    /// The worker's first `RegisterMeeting` for this handler was acked: the
    /// handler may become Active.
    Registered,
    /// The worker's first snapshot settled without an ack (retries exhausted,
    /// a terminal refusal, or the worker ended) before any ack. Releases a
    /// parked first join; the handler stays Registering.
    InitialRegistrationFailed,
}

/// One registration report: ids only — never a `MeetingProgramming`, never key
/// material.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandlerRegistration {
    /// The handler.
    pub handler_id: HandlerId,
    /// Its incarnation's ref, so a late report for a removed incarnation is
    /// a no-op at the actor.
    pub handler_ref: NonZeroU32,
    /// The verdict.
    pub outcome: RegistrationOutcome,
}

/// A push worker's one-way line back to its meeting actor (module doc).
///
/// Holds only the sender and ids. Every send is non-blocking.
#[derive(Debug)]
pub struct RegistrationReporter {
    tx: mpsc::UnboundedSender<HandlerRegistration>,
    handler_id: HandlerId,
    handler_ref: NonZeroU32,
    has_registered: bool,
    has_sent_verdict: bool,
}

impl RegistrationReporter {
    /// A reporter for one handler incarnation.
    #[must_use]
    pub fn new(
        tx: mpsc::UnboundedSender<HandlerRegistration>,
        handler_id: HandlerId,
        handler_ref: NonZeroU32,
    ) -> Self {
        Self {
            tx,
            handler_id,
            handler_ref,
            has_registered: false,
            has_sent_verdict: false,
        }
    }

    fn send(&self, outcome: RegistrationOutcome) {
        // A closed receiver means the meeting actor is gone: nothing to tell.
        let _ = self.tx.send(HandlerRegistration {
            handler_id: self.handler_id.clone(),
            handler_ref: self.handler_ref,
            outcome,
        });
    }

    /// A push was confirmed. Reports `Registered` on the FIRST confirm only
    /// (including a first confirm after an initial failure).
    fn confirmed(&mut self) {
        if !self.has_registered {
            self.has_registered = true;
            self.has_sent_verdict = true;
            self.send(RegistrationOutcome::Registered);
        }
    }

    /// A snapshot settled without an ack. Reports the initial failure once,
    /// and only if no verdict was sent yet.
    fn failed(&mut self) {
        if !self.has_sent_verdict {
            self.has_sent_verdict = true;
            self.send(RegistrationOutcome::InitialRegistrationFailed);
        }
    }
}

impl Drop for RegistrationReporter {
    /// A worker that ends with no verdict (panic, abort, cancel) still
    /// releases whoever waits on it.
    fn drop(&mut self) {
        self.failed();
    }
}

/// Handle to one (meeting, handler) push worker.
///
/// # Two ways to stop, and they are NOT interchangeable
///
/// - **Dropped** (`Drop`): the task is ABORTED. An in-flight `RegisterMeeting`
///   is abandoned mid-RPC. That is right only for an UNCLEAN end — a meeting
///   actor that panicked, or an MC process that is exiting — where nothing will
///   call `EndMeeting` afterwards anyway.
/// - **Drained** ([`Self::into_task`] after cancelling the worker's token): the
///   caller awaits the returned handle, so every attempt already issued has
///   RETURNED. This is the ONLY stop a meeting teardown may use.
///   `EndMeetingRequest` (`internal.proto`) makes it a MUST: once MH's handler
///   has enqueued a policy and upserted the registration, a dropped client
///   future does not undo it, so an aborted attempt can land AFTER the release
///   and re-create the ended meeting.
pub struct HandlerPusher {
    jobs: watch::Sender<Option<PushJob>>,
    /// THIS worker's own token — a child of the meeting's `pushers_cancel`,
    /// created at spawn — so ONE handler's worker can be drained on its
    /// removal (ADR-0039 §6) without touching the survivors', while a meeting
    /// teardown's cancel of the parent still reaches every worker.
    cancel: CancellationToken,
    /// `Some` until [`Self::into_task`] takes it; `Drop` aborts only what is
    /// still here, which is what makes a drained worker un-abortable.
    task: Option<JoinHandle<()>>,
}

impl HandlerPusher {
    /// Spawn the worker. It lives until `cancel` fires or this handle drops.
    #[must_use]
    pub fn spawn(target: PushTarget, cancel: CancellationToken) -> Self {
        let (jobs, rx) = watch::channel(None);
        let span = tracing::info_span!(
            target: "mc.register_meeting.trigger",
            "register_meeting_worker",
            meeting_id = %target.meeting_id,
            mh_grpc_endpoint = %target.handler.grpc_endpoint,
        );
        let task = tokio::spawn(run(target, rx, cancel.clone()).instrument(span));
        Self {
            jobs,
            cancel,
            task: Some(task),
        }
    }

    /// Publish the latest snapshot. Always wakes the worker, even when the
    /// value equals the last one — that is what re-sends an unconfirmed push.
    pub fn publish(&self, job: PushJob) {
        self.jobs.send_replace(Some(job));
    }

    /// Re-send the CURRENT snapshot (ADR-0039 §2: "while Lagging, MC
    /// re-publishes the current snapshot to that handler's push worker").
    /// Wakes the worker through the same watch as [`Self::publish`] with the
    /// job it already holds — no new render, no new generation — so an
    /// unconfirmed push is retried. A push already confirmed at that
    /// generation stays a no-op (the worker's dedupe). Nothing happens before
    /// the first publish.
    pub fn republish(&self) {
        self.jobs.send_if_modified(|job| job.is_some());
    }

    /// Has the worker exited?
    #[must_use]
    pub fn is_finished(&self) -> bool {
        self.task.as_ref().is_none_or(JoinHandle::is_finished)
    }

    /// Give up this handle's right to abort the worker, returning its task for
    /// the caller to AWAIT.
    ///
    /// The teardown path's half of the drain. It does not stop anything by
    /// itself: the caller cancels the worker's token first (the worker honours
    /// cancel at attempt start, in backoff and while idle — never mid-RPC), then
    /// awaits this handle, so the one attempt that may be in flight RETURNS
    /// rather than being dropped. Dropping the returned handle detaches the
    /// task; it never aborts it.
    #[must_use]
    pub fn into_task(mut self) -> Option<JoinHandle<()>> {
        self.task.take()
    }

    /// Hand this ONE worker to a drain (handler removal, ADR-0039 §6): its
    /// own token and its task, for `teardown::quiesce` to cancel and AWAIT.
    /// Like [`Self::into_task`], the returned task is never aborted.
    #[must_use]
    pub fn into_drain(mut self) -> WorkerDrain {
        WorkerDrain {
            cancel: self.cancel.clone(),
            task: self.task.take(),
        }
    }
}

/// One push worker handed to a drain ([`HandlerPusher::into_drain`]).
#[derive(Debug)]
pub struct WorkerDrain {
    /// The worker's own token (a child of the meeting's).
    pub cancel: CancellationToken,
    /// Its task; `None` if it had no worker.
    pub task: Option<JoinHandle<()>>,
}

impl WorkerDrain {
    /// A drain with no worker (a removed handler that was never pushed to).
    #[must_use]
    pub fn none() -> Self {
        Self {
            cancel: CancellationToken::new(),
            task: None,
        }
    }
}

impl Drop for HandlerPusher {
    /// The UNCLEAN stop — see the type doc. A drained worker has already had its
    /// task taken, so there is nothing here to abort.
    fn drop(&mut self) {
        if let Some(task) = &self.task {
            task.abort();
        }
    }
}

/// Disposition of a RESTART-FLOOR reply — one MH reply that `confirm`
/// deliberately did not record on `mc_media_policy_pushes_total` (see
/// [`crate::grpc::mh_client::MeetingProgramming::restart_floor_adoptable`]).
///
/// The two values are a rare recovery event and a routine coalescing event, so
/// they are separate label values rather than one merged count: merging them
/// would put a churn rate inside a number a responder reads as "how many
/// meetings recovered". Their SUM is what keeps
/// `sum(mc_media_policy_pushes_total) + sum(mc_media_policy_generation_adoptions_total)`
/// the exact count of evaluated replies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FloorAdoption {
    /// The floor was adopted and the content re-pushed strictly above it. The
    /// recovery event: at most one per (meeting, handler) per MC process.
    Adopted,
    /// The reply was discarded because a newer render was already published,
    /// which is pushed (and evaluated) in its place. **No adoption happened**,
    /// so this (meeting, handler) stays adoptable and a later reply may record
    /// here again — this value has NO per-(meeting, handler) upper bound.
    /// Routine: it means renders are arriving faster than pushes settle, which
    /// is ordinary churn during a restart.
    Superseded,
}

impl FloorAdoption {
    /// Every variant, for exhaustive metric-vocabulary tests.
    pub const ALL: [Self; 2] = [Self::Adopted, Self::Superseded];

    /// Bounded metric-label form.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Adopted => "adopted",
            Self::Superseded => "superseded",
        }
    }
}

async fn run(
    mut target: PushTarget,
    mut jobs: watch::Receiver<Option<PushJob>>,
    cancel: CancellationToken,
) {
    let mut confirmed: Option<NonZeroU64> = None;
    // Set once a restart floor has been adopted; with `confirmed`, the
    // "first confirm in this process lifetime" discriminator for
    // `MeetingProgramming::restart_floor_adoptable`.
    let mut floor_adopted = false;
    // Set when a push was abandoned for a newer snapshot that the retry loop
    // has already observed; the newer job is taken without waiting again.
    let mut pending = false;
    loop {
        if !pending {
            tokio::select! {
                () = cancel.cancelled() => return,
                changed = jobs.changed() => {
                    if changed.is_err() {
                        return;
                    }
                }
            }
        }
        pending = false;
        let Some(job) = jobs.borrow_and_update().clone() else {
            continue;
        };
        if confirmed == Some(job.generation) {
            continue;
        }
        let first_confirm = confirmed.is_none();
        match push_until_settled(
            &target,
            job,
            first_confirm,
            &mut floor_adopted,
            &mut jobs,
            &cancel,
        )
        .await
        {
            Settled::Confirmed(generation) => {
                confirmed = Some(generation);
                target.registration.confirmed();
            }
            Settled::Failed => target.registration.failed(),
            Settled::Superseded => pending = true,
            Settled::Cancelled => return,
        }
    }
}

enum Settled {
    Confirmed(NonZeroU64),
    Failed,
    Superseded,
    Cancelled,
}

async fn push_until_settled(
    target: &PushTarget,
    mut job: PushJob,
    first_confirm: bool,
    floor_adopted: &mut bool,
    jobs: &mut watch::Receiver<Option<PushJob>>,
    cancel: &CancellationToken,
) -> Settled {
    let grpc_endpoint = target.handler.grpc_endpoint.as_str();
    let mut last_error = None;
    let mut attempts_made = 0_u32;
    let mut ended_terminally = false;

    for attempt in 1..=MAX_REGISTER_ATTEMPTS {
        if cancel.is_cancelled() {
            info!(target: "mc.register_meeting.trigger", "RegisterMeeting cancelled during shutdown");
            return Settled::Cancelled;
        }
        attempts_made = attempt;
        let programming = MeetingProgramming {
            mh_grpc_endpoint: grpc_endpoint,
            expected_handler_id: target.handler.id.as_str(),
            meeting_id: &target.meeting_id,
            mc_id: &target.mc_id,
            mc_grpc_endpoint: &target.mc_grpc_endpoint,
            assignment: &job.assignment,
            policy_generation: job.generation,
            heartbeat_interval_ms: target.heartbeat_interval_ms,
            media_dial_public_key: target.media_dial_public_key,
            restart_floor_adoptable: first_confirm && !*floor_adopted,
        };
        match target.mh_client.register_meeting(&programming).await {
            Ok(()) => {
                debug!(
                    target: "mc.register_meeting.trigger",
                    mh_grpc_endpoint = %grpc_endpoint,
                    policy_generation = job.generation.get(),
                    "RegisterMeeting succeeded"
                );
                return Settled::Confirmed(job.generation);
            }
            // MC restarted under a live handler: adopt its number as a floor
            // and re-push strictly above it. Only from a CLASSIFIED reply (this
            // variant exists only when MH answered), and only on the first
            // confirm of this (meeting, handler) in this process lifetime — the
            // same predicate `confirm` used to NOT record the reply, so exactly
            // one of the adoption counter or `generation_mismatch` is recorded
            // below (or neither, if superseded: the newer job's reply is).
            Err(McError::MediaPolicyDivergence {
                outcome,
                applied_generation,
            }) if programming.is_restart_floor(outcome, applied_generation) => {
                // A newer render is already published: push THAT (it will be
                // adopted on its own reply) rather than install this stale
                // content at a fresh number, even transiently.
                // Counted with the adoptions (it is a restart-floor reply NOT
                // recorded as `generation_mismatch`), so pushes + adoptions
                // stays the exact count of evaluated replies.
                //
                // `floor_adopted` MUST STAY FALSE here, and that is
                // load-bearing: no adoption happened, so the pair has to remain
                // adoptable for the newer job's reply to adopt from.
                // Accountability moves to the newer push rather than
                // evaporating. Setting it here would cost the pair its one
                // adoption and the restart recovery would silently stop
                // working — with nothing to see, because this path is the
                // routine one.
                if jobs.has_changed().unwrap_or(false) {
                    metrics::record_policy_generation_adoption(FloorAdoption::Superseded);
                    return Settled::Superseded;
                }
                match target
                    .policy_generations
                    .adopt_floor(
                        &target.meeting_id,
                        &target.handler.id,
                        applied_generation,
                        &job.assignment,
                    )
                    .await
                {
                    Ok(generation) => {
                        *floor_adopted = true;
                        metrics::record_policy_generation_adoption(FloorAdoption::Adopted);
                        warn!(
                            target: "mc.register_meeting.trigger",
                            mh_grpc_endpoint = %grpc_endpoint,
                            sent_generation = job.generation.get(),
                            applied_generation = applied_generation,
                            adopted_generation = generation.get(),
                            "Handler holds a newer policy generation than this MC issued (an MC \
                             restart under a live meeting); adopting it as a floor and re-pushing \
                             above it"
                        );
                        job.generation = generation;
                    }
                    Err(e) => {
                        // A FAILED adoption pages: `confirm` did not record this
                        // reply, so record it now as what it is.
                        metrics::record_media_policy_push(PolicyPushOutcome::GenerationMismatch);
                        error!(
                            target: "mc.register_meeting.trigger",
                            mh_grpc_endpoint = %grpc_endpoint,
                            error = %e,
                            "Could not adopt the handler's generation; MH not programmed"
                        );
                        return Settled::Failed;
                    }
                }
            }
            Err(e) => {
                // A terminal divergence does not become correct after backoff.
                let terminal = matches!(&e, McError::HandlerReplaced)
                    || matches!(
                        &e,
                        McError::MediaPolicyDivergence { outcome, .. }
                            if outcome.disposition() == PushDisposition::Terminal
                    );
                warn!(
                    target: "mc.register_meeting.trigger",
                    attempt = attempt,
                    max_attempts = MAX_REGISTER_ATTEMPTS,
                    mh_grpc_endpoint = %grpc_endpoint,
                    terminal = terminal,
                    error = %e,
                    "RegisterMeeting attempt failed"
                );
                last_error = Some(e);
                if terminal {
                    ended_terminally = true;
                    break;
                }
                // A newer snapshot supersedes this one: stop retrying stale
                // content. `run` picks the newer job up immediately.
                if jobs.has_changed().unwrap_or(false) {
                    return Settled::Superseded;
                }
                if let Some(&delay) = attempt
                    .checked_sub(1)
                    .and_then(|i| REGISTER_BACKOFF_DELAYS.get(i as usize))
                {
                    tokio::select! {
                        () = cancel.cancelled() => {
                            info!(target: "mc.register_meeting.trigger", "RegisterMeeting cancelled during shutdown");
                            return Settled::Cancelled;
                        }
                        // A newer snapshot during backoff supersedes this one.
                        changed = jobs.changed() => {
                            return if changed.is_ok() { Settled::Superseded } else { Settled::Cancelled };
                        }
                        () = tokio::time::sleep(delay) => {}
                    }
                }
            }
        }
    }

    // TWO EXIT MESSAGES, because the two dispositions have OPPOSITE remedies.
    // `mc-incident-response.md` Scenario 12 keys on the literal string
    // "RegisterMeeting retries exhausted" (flaky coordination: investigate the
    // transport). A terminal `transport_mode_mismatch` is a genuine two-ends
    // version skew whose remedy is to roll MH FORWARD; reporting it as retries
    // exhausted would assert a retry history that never happened.
    if let Some(e) = last_error {
        if ended_terminally {
            error!(
                target: "mc.register_meeting.trigger",
                mh_grpc_endpoint = %grpc_endpoint,
                attempts_made = attempts_made,
                terminal = true,
                error = %e,
                "RegisterMeeting failed terminally; not retried"
            );
        } else {
            error!(
                target: "mc.register_meeting.trigger",
                mh_grpc_endpoint = %grpc_endpoint,
                total_attempts = MAX_REGISTER_ATTEMPTS,
                attempts_made = attempts_made,
                terminal = false,
                error = %e,
                "RegisterMeeting retries exhausted"
            );
        }
    }
    Settled::Failed
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::media_routing::assignment::HandlerId;
    use std::collections::VecDeque;
    use std::pin::Pin;
    use std::sync::Mutex;
    use tokio::sync::Notify;

    /// The `[Ns]` / `[Nm]` durations the rule files and the scrape config use;
    /// anything else is `None` (the caller fails closed, never a unit guess).
    fn rule_duration(raw: &str) -> Option<Duration> {
        let raw = raw.trim();
        if let Some(n) = raw.strip_suffix('m') {
            return n.parse::<u64>().ok().map(|m| Duration::from_secs(m * 60));
        }
        raw.strip_suffix('s')?
            .parse::<u64>()
            .ok()
            .map(Duration::from_secs)
    }

    /// The awaiting-handler page's REGISTERING-DIP BRIDGE (story 4 OBS-ALERTS,
    /// observability + meeting-controller, Gate 3): the committed
    /// `MCMediaMeetingsAwaitingHandler` reads
    /// `max_over_time(mc_media_meetings_without_handlers[w])`, and the bridge
    /// works only while `w >= initial_registration_bound() + one MC scrape`.
    /// A grant still Registering takes a dark meeting out of the gauge for up
    /// to that bound; a shorter `w` lets each dip reset the page's `for:`.
    /// This test sits beside the formula so a change to `MH_RPC_TIMEOUT`,
    /// `MH_CONNECT_TIMEOUT`, `MAX_REGISTER_ATTEMPTS` or
    /// `REGISTER_BACKOFF_DELAYS` that grows the bound past the window goes red.
    /// Reads the committed rule and the cluster Prometheus config (not a
    /// fixture). Fails closed: a missing rule, expr, window or scrape interval
    /// is COULD-NOT-EVALUATE, never a pass.
    #[test]
    fn awaiting_handler_bridge_window_covers_the_registration_bound() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let rules_text =
            std::fs::read_to_string(root.join("infra/docker/prometheus/rules/mc-alerts.yaml"))
                .expect("COULD-NOT-EVALUATE: mc-alerts.yaml is readable from the crate");
        let rules: serde_norway::Value =
            serde_norway::from_str(&rules_text).expect("COULD-NOT-EVALUATE: mc-alerts.yaml parses");
        let expr = rules["groups"]
            .as_sequence()
            .expect("COULD-NOT-EVALUATE: groups")
            .iter()
            .filter_map(|g| g["rules"].as_sequence())
            .flatten()
            .find(|r| r["alert"].as_str() == Some("MCMediaMeetingsAwaitingHandler"))
            .and_then(|r| r["expr"].as_str())
            .expect("COULD-NOT-EVALUATE: MCMediaMeetingsAwaitingHandler with an expr")
            .to_string();
        let after = expr
            .split_once("max_over_time(mc_media_meetings_without_handlers[")
            .expect("COULD-NOT-EVALUATE: the rule has no max_over_time bridge")
            .1;
        let window = rule_duration(after.split(']').next().unwrap_or(""))
            .expect("COULD-NOT-EVALUATE: the bridge window is not an Ns/Nm duration");

        let prom_text =
            std::fs::read_to_string(root.join("infra/kubernetes/observability/prometheus.yml"))
                .expect("COULD-NOT-EVALUATE: prometheus.yml is readable from the crate");
        let prom: serde_norway::Value =
            serde_norway::from_str(&prom_text).expect("COULD-NOT-EVALUATE: prometheus.yml parses");
        let job = prom["scrape_configs"]
            .as_sequence()
            .expect("COULD-NOT-EVALUATE: scrape_configs")
            .iter()
            .find(|j| j["job_name"].as_str() == Some("mc-service"))
            .expect("COULD-NOT-EVALUATE: an mc-service scrape job");
        let scrape = job["scrape_interval"]
            .as_str()
            .or_else(|| prom["global"]["scrape_interval"].as_str())
            .and_then(rule_duration)
            .expect("COULD-NOT-EVALUATE: an mc-service scrape interval");

        let needed = initial_registration_bound() + scrape;
        assert!(
            window >= needed,
            "BRIDGE-WINDOW-OUT-OF-RANGE: MCMediaMeetingsAwaitingHandler's max_over_time window \
             {window:?} is shorter than initial_registration_bound() {:?} + the mc-service \
             scrape interval {scrape:?}: Registering dips would reset the page's `for:`. Widen \
             the window and re-derive the `for:` (env-test 33 checks the sum)",
            initial_registration_bound()
        );
    }

    /// Scripted MH client: pops one result per call and records every
    /// generation it was sent.
    struct ScriptedMh {
        results: Mutex<VecDeque<Result<(), McError>>>,
        sent: Mutex<Vec<u64>>,
        /// Every assignment sent, paired with the generation it carried.
        sent_assignments: Mutex<Vec<(u64, HandlerAssignment)>>,
        /// `restart_floor_adoptable` as sent on each call.
        sent_adoptable: Mutex<Vec<bool>>,
        called: Notify,
        /// When set, each call waits here before returning (holds an RPC
        /// "in flight" under test control).
        gate: Option<Arc<tokio::sync::Semaphore>>,
    }

    impl ScriptedMh {
        fn new(results: Vec<Result<(), McError>>) -> Arc<Self> {
            Arc::new(Self {
                results: Mutex::new(VecDeque::from(results)),
                sent: Mutex::new(Vec::new()),
                sent_assignments: Mutex::new(Vec::new()),
                sent_adoptable: Mutex::new(Vec::new()),
                called: Notify::new(),
                gate: None,
            })
        }

        fn gated(
            results: Vec<Result<(), McError>>,
            gate: Arc<tokio::sync::Semaphore>,
        ) -> Arc<Self> {
            Arc::new(Self {
                results: Mutex::new(VecDeque::from(results)),
                sent: Mutex::new(Vec::new()),
                sent_assignments: Mutex::new(Vec::new()),
                sent_adoptable: Mutex::new(Vec::new()),
                called: Notify::new(),
                gate: Some(gate),
            })
        }

        fn sent(&self) -> Vec<u64> {
            self.sent.lock().unwrap().clone()
        }
    }

    impl MhRegistrationClient for ScriptedMh {
        fn register_meeting<'a>(
            &'a self,
            programming: &'a MeetingProgramming<'a>,
        ) -> Pin<Box<dyn std::future::Future<Output = Result<(), McError>> + Send + 'a>> {
            self.sent
                .lock()
                .unwrap()
                .push(programming.policy_generation.get());
            self.sent_adoptable
                .lock()
                .unwrap()
                .push(programming.restart_floor_adoptable);
            self.sent_assignments.lock().unwrap().push((
                programming.policy_generation.get(),
                programming.assignment.clone(),
            ));
            let result = self.results.lock().unwrap().pop_front().unwrap_or(Ok(()));
            self.called.notify_one();
            let gate = self.gate.clone();
            Box::pin(async move {
                if let Some(gate) = gate {
                    gate.acquire().await.expect("gate never closed").forget();
                }
                result
            })
        }

        /// Not exercised by the pusher's own tests (the pusher never releases);
        /// the teardown's tests cover `EndMeeting`. Records nothing because
        /// nothing here calls it — an assertion that relied on it would be
        /// written against `teardown`'s double instead.
        fn end_meeting<'a>(
            &'a self,
            _call: &'a crate::media_routing::teardown::EndMeetingCall,
        ) -> Pin<
            Box<
                dyn std::future::Future<
                        Output = Result<(), crate::media_routing::teardown::EndMeetingFailure>,
                    > + Send
                    + 'a,
            >,
        > {
            Box::pin(async { Ok(()) })
        }
    }

    fn target(mh: Arc<ScriptedMh>, generations: Arc<PolicyGenerations>) -> PushTarget {
        reporting_target(mh, generations).0
    }

    fn reporting_target(
        mh: Arc<ScriptedMh>,
        generations: Arc<PolicyGenerations>,
    ) -> (PushTarget, mpsc::UnboundedReceiver<HandlerRegistration>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let target = PushTarget {
            mh_client: mh,
            policy_generations: generations,
            meeting_id: "m".to_string(),
            mc_id: "mc".to_string(),
            mc_grpc_endpoint: "https://mc:50052".to_string(),
            handler: HandlerEndpoint {
                id: HandlerId::new("mh-0"),
                webtransport_url: "https://mh-0:4434".to_string(),
                grpc_endpoint: "https://mh-0:50053".to_string(),
            },
            heartbeat_interval_ms: 2_000,
            media_dial_public_key: [0x5a; 32],
            registration: RegistrationReporter::new(tx, HandlerId::new("mh-0"), REF),
        };
        (target, rx)
    }

    const REF: NonZeroU32 = NonZeroU32::MIN;

    fn reports(rx: &mut mpsc::UnboundedReceiver<HandlerRegistration>) -> Vec<RegistrationOutcome> {
        let mut out = Vec::new();
        while let Ok(report) = rx.try_recv() {
            assert_eq!(report.handler_id, HandlerId::new("mh-0"));
            assert_eq!(report.handler_ref, REF);
            out.push(report.outcome);
        }
        out
    }

    /// `republish` re-sends the CURRENT job: a push that failed (unconfirmed)
    /// is retried at the SAME generation with no new publish; a confirmed one
    /// stays a no-op; nothing happens before the first publish.
    #[tokio::test(start_paused = true)]
    async fn republish_retries_an_unconfirmed_push_and_is_a_no_op_once_confirmed() {
        let down = || Err(McError::Grpc("down".into()));
        let mh = ScriptedMh::new(vec![down(), down(), down(), Ok(())]);
        let pusher = HandlerPusher::spawn(
            target(Arc::clone(&mh), Arc::default()),
            CancellationToken::new(),
        );
        pusher.republish();
        settle().await;
        assert!(mh.sent().is_empty(), "nothing to re-send before a publish");
        pusher.publish(job(1));
        tokio::time::sleep(Duration::from_secs(10)).await;
        assert_eq!(mh.sent(), vec![1, 1, 1], "retries exhausted, unconfirmed");
        pusher.republish();
        settle().await;
        assert_eq!(
            mh.sent(),
            vec![1, 1, 1, 1],
            "re-sent at the same generation"
        );
        pusher.republish();
        settle().await;
        assert_eq!(mh.sent().len(), 4, "confirmed: a republish is a no-op");
    }

    /// `into_drain` hands out THIS worker's own token: cancelling it stops
    /// this worker and no other (the per-handler drain on removal).
    #[tokio::test(start_paused = true)]
    async fn a_drained_worker_is_cancelled_alone() {
        let parent = CancellationToken::new();
        let mh = ScriptedMh::new(vec![]);
        let one = HandlerPusher::spawn(
            target(Arc::clone(&mh), Arc::default()),
            parent.child_token(),
        );
        let other = HandlerPusher::spawn(
            target(Arc::clone(&mh), Arc::default()),
            parent.child_token(),
        );
        let drain = one.into_drain();
        drain.cancel.cancel();
        drain.task.unwrap().await.unwrap();
        settle().await;
        assert!(!other.is_finished(), "the survivor's worker runs on");
        parent.cancel();
        settle().await;
        assert!(other.is_finished(), "the meeting's token still reaches it");
    }

    /// Registered on the first confirm only; nothing on later confirms, and
    /// nothing when a registered worker is dropped.
    #[tokio::test(start_paused = true)]
    async fn the_first_confirm_reports_registered_once() {
        let mh = ScriptedMh::new(vec![]);
        let (target, mut rx) = reporting_target(Arc::clone(&mh), Arc::default());
        let pusher = HandlerPusher::spawn(target, CancellationToken::new());
        assert!(reports(&mut rx).is_empty(), "no verdict before a push");
        pusher.publish(job(1));
        settle().await;
        pusher.publish(job(2));
        settle().await;
        assert_eq!(reports(&mut rx), vec![RegistrationOutcome::Registered]);
        drop(pusher);
        settle().await;
        assert!(
            reports(&mut rx).is_empty(),
            "a registered worker's drop sends nothing"
        );
    }

    /// Retries exhausted and a terminal refusal both report the initial
    /// failure exactly once; a later confirm still reports Registered (the
    /// two-report bound).
    #[tokio::test(start_paused = true)]
    async fn an_initial_failure_is_reported_once_and_a_later_confirm_still_registers() {
        let down = || Err(McError::Grpc("down".into()));
        let mh = ScriptedMh::new(vec![down(), down(), down(), down(), down(), down(), Ok(())]);
        let (target, mut rx) = reporting_target(Arc::clone(&mh), Arc::default());
        let pusher = HandlerPusher::spawn(target, CancellationToken::new());
        pusher.publish(job(1));
        tokio::time::sleep(Duration::from_secs(10)).await;
        assert_eq!(
            reports(&mut rx),
            vec![RegistrationOutcome::InitialRegistrationFailed],
            "retries exhausted"
        );
        pusher.publish(job(1));
        tokio::time::sleep(Duration::from_secs(10)).await;
        assert!(
            reports(&mut rx).is_empty(),
            "a second failure reports nothing"
        );
        pusher.publish(job(1));
        settle().await;
        assert_eq!(reports(&mut rx), vec![RegistrationOutcome::Registered]);

        let terminal = ScriptedMh::new(vec![Err(McError::MediaPolicyDivergence {
            outcome: PolicyPushOutcome::TransportModeMismatch,
            applied_generation: 1,
        })]);
        let (target, mut rx) = reporting_target(Arc::clone(&terminal), Arc::default());
        let pusher = HandlerPusher::spawn(target, CancellationToken::new());
        pusher.publish(job(1));
        settle().await;
        assert_eq!(
            reports(&mut rx),
            vec![RegistrationOutcome::InitialRegistrationFailed],
            "terminal"
        );
    }

    /// A worker cancelled (or dropped) before any verdict reports the initial
    /// failure exactly once, so a parked join is never stranded.
    #[tokio::test(start_paused = true)]
    async fn a_worker_ending_without_a_verdict_reports_failure_once() {
        let mh = ScriptedMh::new(vec![]);
        let (target, mut rx) = reporting_target(Arc::clone(&mh), Arc::default());
        let cancel = CancellationToken::new();
        let pusher = HandlerPusher::spawn(target, cancel.clone());
        settle().await;
        assert!(reports(&mut rx).is_empty());
        cancel.cancel();
        settle().await;
        assert_eq!(
            reports(&mut rx),
            vec![RegistrationOutcome::InitialRegistrationFailed]
        );
        drop(pusher);
        settle().await;
        assert!(reports(&mut rx).is_empty(), "exactly once");
    }

    fn job(generation: u64) -> PushJob {
        PushJob {
            generation: NonZeroU64::new(generation).unwrap(),
            assignment: HandlerAssignment::default(),
        }
    }

    fn mismatch(applied: u64) -> Result<(), McError> {
        Err(McError::MediaPolicyDivergence {
            outcome: PolicyPushOutcome::GenerationMismatch,
            applied_generation: applied,
        })
    }

    /// Settle: let the worker drain whatever it has been published.
    async fn settle() {
        for _ in 0..50 {
            tokio::task::yield_now().await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_confirmed_generation_is_not_pushed_again() {
        let mh = ScriptedMh::new(vec![]);
        let pusher = HandlerPusher::spawn(
            target(Arc::clone(&mh), Arc::default()),
            CancellationToken::new(),
        );
        pusher.publish(job(1));
        settle().await;
        pusher.publish(job(1));
        settle().await;
        assert_eq!(
            mh.sent(),
            vec![1],
            "an unchanged, confirmed snapshot costs MH nothing"
        );
    }

    /// A failed push stays unconfirmed, so the next publish of the SAME
    /// generation — e.g. after a cross-handler join left this handler's
    /// snapshot unchanged — re-sends it exactly once.
    #[tokio::test(start_paused = true)]
    async fn an_unconfirmed_generation_is_retried_on_the_next_publish_at_the_same_number() {
        let mh = ScriptedMh::new(vec![
            Err(McError::Grpc("down".into())),
            Err(McError::Grpc("down".into())),
            Err(McError::Grpc("down".into())),
        ]);
        let pusher = HandlerPusher::spawn(
            target(Arc::clone(&mh), Arc::default()),
            CancellationToken::new(),
        );
        pusher.publish(job(1));
        tokio::time::sleep(Duration::from_secs(10)).await;
        assert_eq!(mh.sent(), vec![1, 1, 1], "three attempts, then give up");

        pusher.publish(job(1));
        settle().await;
        assert_eq!(
            mh.sent(),
            vec![1, 1, 1, 1],
            "exactly one re-send at the same generation"
        );
    }

    /// ADR-0039 §7 (protocol condition (a)): a reply from another handler
    /// incarnation gives NO credit — the worker stops at once (no retry can
    /// reach a gone incarnation) and reports the initial registration FAILED,
    /// so the dialed handler stays Registering. Positive arm: an ack is
    /// `Registered`.
    #[tokio::test(start_paused = true)]
    async fn a_replaced_handler_is_terminal_and_never_credited() {
        let mh = ScriptedMh::new(vec![Err(McError::HandlerReplaced)]);
        let (target, mut rx) = reporting_target(Arc::clone(&mh), Arc::default());
        let pusher = HandlerPusher::spawn(target, CancellationToken::new());
        pusher.publish(job(1));
        tokio::time::sleep(Duration::from_secs(10)).await;
        assert_eq!(mh.sent(), vec![1], "not retried");
        assert_eq!(
            reports(&mut rx),
            vec![RegistrationOutcome::InitialRegistrationFailed],
            "the dialed handler is not advanced"
        );

        let ok = ScriptedMh::new(vec![Ok(())]);
        let (target, mut rx) = reporting_target(Arc::clone(&ok), Arc::default());
        let pusher = HandlerPusher::spawn(target, CancellationToken::new());
        pusher.publish(job(1));
        settle().await;
        assert_eq!(reports(&mut rx), vec![RegistrationOutcome::Registered]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_terminal_divergence_is_not_retried() {
        let mh = ScriptedMh::new(vec![Err(McError::MediaPolicyDivergence {
            outcome: PolicyPushOutcome::TransportModeMismatch,
            applied_generation: 1,
        })]);
        let pusher = HandlerPusher::spawn(
            target(Arc::clone(&mh), Arc::default()),
            CancellationToken::new(),
        );
        pusher.publish(job(1));
        tokio::time::sleep(Duration::from_secs(10)).await;
        assert_eq!(mh.sent(), vec![1]);
    }

    /// OPS-16: an MC restart against a handler holding K. The registry is
    /// rebuilt from scratch (the restart), MC sends 1, MH echoes 7, MC adopts
    /// and re-pushes at 8, and MH confirms — no unbounded mismatch loop.
    #[tokio::test(start_paused = true)]
    async fn an_mc_restart_adopts_the_handlers_generation_and_pushes_strictly_above_it() {
        let generations = Arc::new(PolicyGenerations::new());
        let first = generations
            .next_generation("m", &HandlerId::new("mh-0"), &HandlerAssignment::default())
            .await
            .unwrap();
        assert_eq!(first.get(), 1);

        let mh = ScriptedMh::new(vec![mismatch(7), Ok(())]);
        let pusher = HandlerPusher::spawn(
            target(Arc::clone(&mh), Arc::clone(&generations)),
            CancellationToken::new(),
        );
        pusher.publish(PushJob {
            generation: first,
            assignment: HandlerAssignment::default(),
        });
        settle().await;
        assert_eq!(mh.sent(), vec![1, 8], "re-push at K+1, never at K");

        // Steady state afterwards: the unchanged snapshot carries 8 and is a no-op.
        let again = generations
            .next_generation("m", &HandlerId::new("mh-0"), &HandlerAssignment::default())
            .await
            .unwrap();
        assert_eq!(again.get(), 8);
        pusher.publish(PushJob {
            generation: again,
            assignment: HandlerAssignment::default(),
        });
        settle().await;
        assert_eq!(mh.sent(), vec![1, 8]);
    }

    const KEY_CUSTODY: (&str, &str) = ("key_custody", "operator");

    /// Exactly one of the adoption counter or `generation_mismatch` per
    /// restart-floor reply: a successful adopt records the adoption and NOT a
    /// mismatch, so `MCMediaGenerationDivergence` does not page on a rollout.
    #[tokio::test(start_paused = true)]
    async fn a_successful_adoption_is_counted_and_not_recorded_as_a_mismatch() {
        use ::common::observability::testing::MetricAssertion;
        let snap = MetricAssertion::snapshot();
        let generations = Arc::new(PolicyGenerations::new());
        let first = generations
            .next_generation("m", &HandlerId::new("mh-0"), &HandlerAssignment::default())
            .await
            .unwrap();
        let mh = ScriptedMh::new(vec![mismatch(7), Ok(())]);
        let pusher = HandlerPusher::spawn(
            target(Arc::clone(&mh), Arc::clone(&generations)),
            CancellationToken::new(),
        );
        pusher.publish(PushJob {
            generation: first,
            assignment: HandlerAssignment::default(),
        });
        settle().await;
        assert_eq!(mh.sent(), vec![1, 8]);
        assert_eq!(
            *mh.sent_adoptable.lock().unwrap(),
            vec![true, false],
            "only the first confirm is adoptable; the re-push above the floor is not"
        );
        snap.counter("mc_media_policy_generation_adoptions_total")
            .with_labels(&[("outcome", "adopted"), KEY_CUSTODY])
            .assert_delta(1);
        snap.counter("mc_media_policy_generation_adoptions_total")
            .with_labels(&[("outcome", "superseded"), KEY_CUSTODY])
            .assert_delta(0);
        snap.counter("mc_media_policy_pushes_total")
            .with_labels(&[("outcome", "generation_mismatch"), KEY_CUSTODY])
            .assert_delta(0);
    }

    /// A FAILED adoption still pages: the reply `confirm` declined to record is
    /// recorded as `generation_mismatch`, and nothing is counted as adopted.
    /// `u64::MAX` is the ratchet wedge: no floor above it exists.
    #[tokio::test(start_paused = true)]
    async fn a_failed_adoption_is_recorded_as_a_mismatch() {
        use ::common::observability::testing::MetricAssertion;
        let snap = MetricAssertion::snapshot();
        let mh = ScriptedMh::new(vec![mismatch(u64::MAX)]);
        let pusher = HandlerPusher::spawn(
            target(Arc::clone(&mh), Arc::default()),
            CancellationToken::new(),
        );
        pusher.publish(job(1));
        settle().await;
        assert_eq!(mh.sent(), vec![1], "no re-push without a floor");
        snap.counter("mc_media_policy_pushes_total")
            .with_labels(&[("outcome", "generation_mismatch"), KEY_CUSTODY])
            .assert_delta(1);
        for o in FloorAdoption::ALL {
            snap.counter("mc_media_policy_generation_adoptions_total")
                .with_labels(&[("outcome", o.label()), KEY_CUSTODY])
                .assert_delta(0);
        }
    }

    /// Fail-closed discriminator: once a push is confirmed, a later higher
    /// echo is NOT adoptable (so `confirm` records it and it pages) and the
    /// pusher does not adopt it.
    #[tokio::test(start_paused = true)]
    async fn a_higher_echo_after_a_confirm_is_not_adopted() {
        let mh = ScriptedMh::new(vec![Ok(()), mismatch(50)]);
        let pusher = HandlerPusher::spawn(
            target(Arc::clone(&mh), Arc::default()),
            CancellationToken::new(),
        );
        pusher.publish(job(1));
        settle().await;
        pusher.publish(job(2));
        settle().await;
        assert_eq!(&mh.sent()[..2], &[1, 2], "no adoption re-push at 51");
        assert!(
            !mh.sent().contains(&51),
            "never adopted after a confirm: {:?}",
            mh.sent()
        );
        assert_eq!(mh.sent_adoptable.lock().unwrap()[..2], [true, false]);
    }

    fn assignment_for(subscriber: u16) -> HandlerAssignment {
        use crate::media_routing::assignment::{
            EgressStreamPlan, AUDIO_PRIORITY_GROUP, MAIN_AUDIO_STREAM_NUMBER,
        };
        use std::num::NonZeroU16;
        let sender =
            |n: u16| crate::media_admission::SenderId::from_nonzero(NonZeroU16::new(n).unwrap());
        HandlerAssignment {
            egress_streams: vec![EgressStreamPlan {
                egress_stream_id: u32::from(subscriber) << 8,
                subscriber: sender(subscriber),
                slot_id: 0,
                candidate_sources: vec![sender(subscriber + 100)],
                stream_number: MAIN_AUDIO_STREAM_NUMBER,
                priority_group: AUDIO_PRIORITY_GROUP,
                supersede_on_independent_frame: false,
            }],
            ..HandlerAssignment::default()
        }
    }

    /// @paired-media-handler F1: MC restart, then a burst of renders while the
    /// first (stale) push is in flight. MH holds 3. The LAST assignment MH
    /// accepts must be the newest render, never the stale one under a borrowed
    /// number.
    #[tokio::test(start_paused = true)]
    async fn a_render_burst_during_adoption_never_leaves_stale_content_installed() {
        let generations = Arc::new(PolicyGenerations::new());
        let h = HandlerId::new("mh-0");
        let a = assignment_for(1);
        let d = assignment_for(4);
        let g1 = generations.next_generation("m", &h, &a).await.unwrap();

        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        // Reply 1: MH holds 3 (echo 3 > 1). Every later reply: applied.
        let mh = ScriptedMh::gated(vec![mismatch(3)], Arc::clone(&gate));
        let pusher = HandlerPusher::spawn(
            target(Arc::clone(&mh), Arc::clone(&generations)),
            CancellationToken::new(),
        );
        pusher.publish(PushJob {
            generation: g1,
            assignment: a.clone(),
        });
        mh.called.notified().await; // (1, A) is in flight

        // The actor renders B, C and D meanwhile and publishes (4, D).
        for n in 2..=3 {
            generations
                .next_generation("m", &h, &assignment_for(n))
                .await
                .unwrap();
        }
        let g4 = generations.next_generation("m", &h, &d).await.unwrap();
        assert_eq!(g4.get(), 4);
        pusher.publish(PushJob {
            generation: g4,
            assignment: d.clone(),
        });

        gate.add_permits(100); // let every RPC complete
        settle().await;

        let accepted = mh.sent_assignments.lock().unwrap().clone();
        let (last_gen, last) = accepted.last().cloned().unwrap();
        assert_eq!(
            last, d,
            "MH must end on the newest render, not the stale one: {accepted:?}"
        );
        assert!(
            !accepted.iter().any(|(g, x)| *x == a && *g > 1),
            "stale content must never be re-pushed at a fresh number: {accepted:?}"
        );
        assert!(last_gen > 3, "above the handler's pre-restart generation");
    }

    /// A lower echo is the ordinary transient mismatch, not an adoption.
    #[tokio::test(start_paused = true)]
    async fn a_lower_echo_is_retried_not_adopted() {
        let mh = ScriptedMh::new(vec![mismatch(3), Ok(())]);
        let pusher = HandlerPusher::spawn(
            target(Arc::clone(&mh), Arc::default()),
            CancellationToken::new(),
        );
        pusher.publish(job(5));
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert_eq!(mh.sent(), vec![5, 5]);
    }

    /// Two structural changes in flight: the worker is serialized, the newest
    /// snapshot wins, and a stale retry is abandoned rather than failing loudly
    /// on a policy that is actually newer.
    #[tokio::test(start_paused = true)]
    async fn a_newer_publish_supersedes_a_retrying_older_one() {
        let mh = ScriptedMh::new(vec![Err(McError::Grpc("blip".into())), Ok(())]);
        let pusher = HandlerPusher::spawn(
            target(Arc::clone(&mh), Arc::default()),
            CancellationToken::new(),
        );
        pusher.publish(job(1));
        mh.called.notified().await;
        pusher.publish(job(2));
        settle().await;
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert_eq!(
            mh.sent(),
            vec![1, 2],
            "generation 1 abandoned, 2 pushed and confirmed"
        );
    }

    /// Rapid distinct publishes coalesce: the worker pushes the latest, not one
    /// RPC per publish.
    #[tokio::test(start_paused = true)]
    async fn a_burst_of_publishes_coalesces() {
        let mh = ScriptedMh::new(vec![]);
        let pusher = HandlerPusher::spawn(
            target(Arc::clone(&mh), Arc::default()),
            CancellationToken::new(),
        );
        for g in 1..=20 {
            pusher.publish(job(g));
        }
        settle().await;
        let sent = mh.sent();
        assert_eq!(sent.last(), Some(&20));
        assert!(
            sent.len() < 5,
            "20 publishes coalesced into {} pushes",
            sent.len()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn cancellation_stops_the_worker() {
        let cancel = CancellationToken::new();
        let mh = ScriptedMh::new(vec![]);
        let pusher = HandlerPusher::spawn(target(Arc::clone(&mh), Arc::default()), cancel.clone());
        cancel.cancel();
        settle().await;
        assert!(pusher.is_finished());
    }
}
