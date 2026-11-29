//! Ending a test's own MC meeting, PROVED by asking the media handlers about
//! that meeting id (never a log line, never a fleet counter).
//!
//! # The rule (narrowed on purpose)
//!
//! A suite that releases MH state behind MC's back (the injection suites:
//! `fixtures::injection`), or a meeting that the `tests/40_resilience_*.rs` legs
//! depend on (its legs and their placement misses), MUST end its meeting
//! through this module before it returns. Such a meeting left alive is the
//! orphan class: MC holds it for its disconnect grace, declares the handlers
//! the test released Dead, and asks GC for a replacement — which GC may grant
//! from a later pool leg's run-owned MH.
//!
//! Every OTHER meeting-creating suite is outside the rule: it never releases a
//! meeting on MH behind MC, so MC's handlers keep heartbeating it and MC ends
//! it after its grace. That is the operator's "a meeting ends when its last
//! participant leaves" rule working, not a leak; nothing couples to it.
//!
//! # The proof, per meeting
//!
//! The probe is the wrong-owner `EndMeeting` ([`mh_grpc::holding`]): an MH
//! refuses it `FAILED_PRECONDITION` while it holds the meeting and
//! acknowledges it as a no-op when it does not, releasing nothing either way.
//! It is asked of EVERY serving MH pod ([`EndProbe::open`]), which is a
//! superset of "every handler the meeting used": a replacement MC acquired
//! after the participants last read a handler set is asked too.
//!
//! "Releasing nothing" is not "leaving no trace": MH counts each ask in
//! `mh_media_meeting_teardowns_total` (`rejected_ownership` while held,
//! `unknown_meeting` after) and logs its refusal WARN while held — once per
//! serving MH per poll, for every meeting end in the suite. Nothing in either
//! suite reads those; a read-only "is this meeting registered" RPC would
//! remove the side effect (pending the user's ruling; [`mh_grpc::holding`]
//! §Side effect).
//!
//! 1. **Positive control, before the leave** ([`EndProbe::witness`]) — at
//!    least one serving MH HOLDS the meeting whenever a participant's current
//!    handler set is non-empty ([`MEETING_NOT_HELD_BEFORE_LEAVE`]). Without it
//!    "nobody holds it" afterwards could mean the probe asks about the wrong
//!    id, or that the test itself released the meeting — which is why
//!    `injection::Injection::release_and_prove` leaves its pod holding the
//!    meeting under MC's own id.
//! 2. **Ended, after the leave** ([`EndProbe::await_ended`]) — every
//!    participant left gracefully, and then NO serving MH holds the meeting
//!    ([`MEETING_NOT_ENDED`]). MC releases a meeting on its handlers only when
//!    it ends it (or removes that handler), so "held before, held nowhere
//!    after" is MC's end of THIS meeting as the handlers saw it.
//!
//! # What this does NOT claim (asserted in-process instead)
//!
//! Why the meeting ended (`cause=empty`, `reason=last_participant_left`),
//! that it ended exactly once, that the release was complete on MC's side
//! (`failed == 0`, no quiesce timeout), and that no participant was removed by
//! grace expiry rather than a clean close: none of these has a form a client
//! or a probe can observe. They are asserted in
//! `crates/mc-service/tests/meeting_teardown_integration.rs`
//! (`the_last_leave_releases_every_handler_once_after_its_pushes_stopped`,
//! `a_clean_last_leave_still_ends_immediately_as_a_leave`) and
//! `crates/mc-service/tests/disconnect_latency_integration.rs`
//! (`clean_close_removes_immediately_emits_voluntary_and_broadcasts_left_frame`,
//! `abrupt_loss_keeps_grace_emits_connection_lost_then_timeout_left_after_grace`).
//! The grace path is still excluded here by the BOUND: a participant that was
//! dropped instead of left keeps the meeting for MC's idle timeout plus its
//! grace, past the ceiling below.
//!
//! # Bound (a failure ceiling only)
//!
//! MC's published disconnect grace ([`mc_disconnect_grace`], a config echo).
//! A clean leave ends the meeting at once, so the expected cost is one probe
//! round; the ceiling is spent only on a failure. A pod that is Terminating
//! when the probe opens is not asked (its gRPC is going away and MC has
//! already removed it from the meeting); it is named in the PASS line.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use crate::cluster::ClusterConnection;
use crate::fixtures::kube::{blocking, partition_serving, pods_json, MH_POD_SETTLE, MH_SELECTOR};
use crate::fixtures::metrics::{mc_disconnect_grace, PrometheusClient};
use crate::fixtures::mh_grpc::{self, Handler, Holding};
use crate::fixtures::participant::Participant;

/// Reason token: no serving MH held the meeting BEFORE its participants left,
/// although a participant's handler set was non-empty (the positive control).
pub const MEETING_NOT_HELD_BEFORE_LEAVE: &str = "meeting-not-held-before-leave";
/// Reason token: a serving MH still holds the meeting after every passed
/// participant left (MC did not end it, or a participant of this meeting was
/// not passed to the end path, or one was dropped instead of left).
pub const MEETING_NOT_ENDED: &str = "meeting-not-ended";

/// How often the proof re-asks the handlers (a cadence, never a bound).
const POLL: Duration = Duration::from_millis(500);

/// One meeting witnessed HELD before its participants leave: what
/// [`EndProbe::await_ended`] proves ended.
#[derive(Clone, Debug)]
pub struct Witness {
    meeting_id: String,
    owner_mc: String,
    /// The serving MH pods that held the meeting at the witness.
    held_before: Vec<String>,
}

/// The meeting-end probe: this test's own gRPC forwards to every serving MH
/// pod, MC's service credential, and the failure ceiling. Open it AFTER the
/// last pod change of the scenario (a forward dies with its pod).
///
/// Not free of side effects on MH: every ask is a wrong-owner `EndMeeting`
/// that MH counts and (while it holds the meeting) logs — see
/// [`mh_grpc::holding`] §Side effect. Nothing in either suite reads those.
pub struct EndProbe {
    token: String,
    handlers: Vec<Handler>,
    /// Pods Terminating at open: not asked (module doc §Bound).
    terminating: Vec<String>,
    ceiling: Duration,
}

impl EndProbe {
    /// Forwards to every SERVING MH pod. Waits (bounded by
    /// [`MH_POD_SETTLE`]) for a not-Ready pod to turn Ready: a starting pod
    /// could hold the meeting a moment later, so it is never left out.
    ///
    /// # Panics
    /// PRECONDITION (`mh-pods-unserving`) if no MH pod serves or one stays
    /// not Ready; PRECONDITION from a forward or from AC.
    pub async fn open(cluster: &ClusterConnection, prom: &PrometheusClient) -> Self {
        let deadline = Instant::now() + MH_POD_SETTLE.timeout();
        let partition = loop {
            let p = blocking(|| {
                partition_serving(&pods_json(MH_SELECTOR), MH_SELECTOR)
                    .unwrap_or_else(|e| panic!("PRECONDITION (mh-pods-unserving): {e}"))
            })
            .await;
            if p.not_ready.is_empty() && !p.serving.is_empty() {
                break p;
            }
            assert!(
                Instant::now() < deadline,
                "PRECONDITION (mh-pods-unserving): after {:?}, MH pod(s) {:?} are not Ready \
                 (serving {:?}): the meeting-end probe must ask every MH that could hold the \
                 meeting",
                MH_POD_SETTLE.timeout(),
                p.not_ready,
                p.serving.iter().map(|s| &s.name).collect::<Vec<_>>()
            );
            tokio::time::sleep(POLL).await;
        };
        Self {
            token: mh_grpc::mc_service_token(&cluster.ac_base_url).await,
            handlers: mh_grpc::handlers_for(partition.serving).await,
            terminating: partition.terminating,
            ceiling: mc_disconnect_grace(prom).await,
        }
    }

    /// The serving MH pods that hold `meeting_id` right now.
    ///
    /// SIDE EFFECT, read by nothing: each ask is a wrong-owner `EndMeeting`,
    /// which MH counts in `mh_media_meeting_teardowns_total`
    /// (`rejected_ownership` while held, `unknown_meeting` after) and, while
    /// held, logs as a refusal WARN — once per serving MH per poll, for
    /// every meeting end in the suite ([`mh_grpc::holding`] §Side effect; a
    /// read-only RPC would remove it, pending the user's ruling).
    async fn holders(&self, meeting_id: &str, owner_mc: &str) -> Result<Vec<String>, String> {
        let mut held = Vec::new();
        for h in &self.handlers {
            if mh_grpc::try_holding(&self.token, h, meeting_id, owner_mc).await? == Holding::Held {
                held.push(h.name.clone());
            }
        }
        Ok(held)
    }

    /// The positive control (module doc step 1), taken while `ps` — the
    /// participants of ONE meeting — are still joined.
    ///
    /// # Panics
    /// `ps` is empty or spans two meetings; [`MEETING_NOT_HELD_BEFORE_LEAVE`].
    pub async fn witness(&self, phase: &str, ps: &[Participant]) -> Witness {
        self.try_witness(phase, ps)
            .await
            .unwrap_or_else(|e| panic!("{e}"))
    }

    /// [`Self::witness`], its failures as the message it would panic with.
    async fn try_witness(&self, phase: &str, ps: &[Participant]) -> Result<Witness, String> {
        let first = ps
            .first()
            .ok_or_else(|| format!("{phase}: witness needs the meeting's participants"))?;
        let meeting_id = first.gc.meeting_id.to_string();
        if !ps.iter().all(|p| p.gc.meeting_id == first.gc.meeting_id) {
            return Err(format!(
                "{phase}: witness takes the participants of ONE meeting"
            ));
        }
        let owner_mc = first.gc.mc_assignment.mc_id.clone();
        let held_before = self.holders(&meeting_id, &owner_mc).await?;
        let offered: Vec<Vec<String>> = ps.iter().map(Participant::offered).collect();
        control_verdict(offered.iter().any(|urls| !urls.is_empty()), &held_before).map_err(
            |e| {
                format!(
                    "{phase} {MEETING_NOT_HELD_BEFORE_LEAVE}: meeting {meeting_id}: {e}. Asked \
                 {:?}; the participants' current handler sets: {offered:?}",
                    self.asked()
                )
            },
        )?;
        Ok(Witness {
            meeting_id,
            owner_mc,
            held_before,
        })
    }

    /// Module doc step 2: every witnessed meeting is held by NO serving MH,
    /// within MC's disconnect grace. Call after every participant of those
    /// meetings left gracefully ([`Participant::leave`]).
    ///
    /// # Panics
    /// [`MEETING_NOT_ENDED`] at the ceiling, naming the pods still holding.
    pub async fn await_ended(&self, phase: &str, witnesses: &[Witness]) {
        self.try_await_ended(phase, witnesses)
            .await
            .unwrap_or_else(|e| panic!("{e}"));
    }

    /// [`Self::await_ended`], its failure as the message it would panic with.
    async fn try_await_ended(&self, phase: &str, witnesses: &[Witness]) -> Result<(), String> {
        let started = Instant::now();
        let deadline = started + self.ceiling;
        for w in witnesses {
            loop {
                let still = self.holders(&w.meeting_id, &w.owner_mc).await?;
                if still.is_empty() {
                    break;
                }
                if Instant::now() >= deadline {
                    return Err(format!(
                        "{phase} {MEETING_NOT_ENDED}: meeting {}: MH pod(s) {still:?} still hold \
                         it {:?} after its participants left (ceiling: MC's disconnect grace \
                         {:?}; held before the leave by {:?}). MC ends an emptied meeting at once \
                         and releases it on its handlers, so either a participant of this meeting \
                         was not passed to the end path and is still connected, or a session was \
                         dropped instead of left (MC then holds it for its idle timeout plus its \
                         grace), or MC did not end/release the meeting (product defect, not env)",
                        w.meeting_id,
                        started.elapsed(),
                        self.ceiling,
                        w.held_before
                    ));
                }
                tokio::time::sleep(POLL).await;
            }
            eprintln!(
                "[meeting_end] {phase}: meeting {} held by {:?} before the leave, by no serving \
                 MH ({:?}) after it; proved in {:?}{}",
                w.meeting_id,
                w.held_before,
                self.asked(),
                started.elapsed(),
                if self.terminating.is_empty() {
                    String::new()
                } else {
                    format!(" (not asked, Terminating: {:?})", self.terminating)
                }
            );
        }
        Ok(())
    }

    /// Witness every meeting among `ps`, leave every participant gracefully,
    /// then [`Self::await_ended`].
    ///
    /// # Panics
    /// `ps` is empty; any token of [`Self::witness`] / [`Self::await_ended`]
    /// — raised only AFTER every participant left (see
    /// [`Self::try_leave_and_await_ended`]).
    pub async fn leave_and_await_ended(&self, phase: &str, ps: Vec<Participant>) {
        self.try_leave_and_await_ended(phase, ps)
            .await
            .unwrap_or_else(|e| panic!("{e}"));
    }

    /// [`Self::leave_and_await_ended`] for a caller that already HAS a
    /// failure to report and must end its meeting first: nothing here panics,
    /// so the caller's own failure stays the one the test reports.
    ///
    /// Every participant LEAVES on every path — a failed witness included —
    /// so no path through this function drops a joined participant (the
    /// orphan class of the module doc). A meeting whose witness failed gets
    /// the clean leave but no end proof, and its witness failure is returned.
    ///
    /// # Errors
    /// `ps` is empty; every failed step's message (the tokens of
    /// [`Self::witness`] / [`Self::await_ended`], a probe PRECONDITION), one
    /// per line.
    pub async fn try_leave_and_await_ended(
        &self,
        phase: &str,
        ps: Vec<Participant>,
    ) -> Result<(), String> {
        if ps.is_empty() {
            return Err(format!(
                "{phase}: leave_and_await_ended called with no participant"
            ));
        }
        let mut by_meeting: BTreeMap<uuid::Uuid, Vec<Participant>> = BTreeMap::new();
        for p in ps {
            by_meeting.entry(p.gc.meeting_id).or_default().push(p);
        }
        let mut witnesses = Vec::new();
        let mut failures = Vec::new();
        for members in by_meeting.values() {
            match self.try_witness(phase, members).await {
                Ok(w) => witnesses.push(w),
                Err(e) => failures.push(e),
            }
        }
        for p in by_meeting.into_values().flatten() {
            p.leave();
        }
        if let Err(e) = self.try_await_ended(phase, &witnesses).await {
            failures.push(e);
        }
        if failures.is_empty() {
            Ok(())
        } else {
            Err(failures.join("\n"))
        }
    }

    fn asked(&self) -> Vec<&str> {
        self.handlers.iter().map(|h| h.name.as_str()).collect()
    }
}

/// [`EndProbe::open`], then [`EndProbe::leave_and_await_ended`]: the one-call
/// end path for a suite whose pods no longer change.
///
/// # Panics
/// As those two.
pub async fn leave_and_await_ended(
    phase: &str,
    cluster: &ClusterConnection,
    prom: &PrometheusClient,
    ps: Vec<Participant>,
) {
    EndProbe::open(cluster, prom)
        .await
        .leave_and_await_ended(phase, ps)
        .await;
}

/// PURE: the positive control's verdict. A meeting whose participants hold a
/// non-empty handler set must be held by at least one serving MH before they
/// leave; a meeting with no handler at all (every set empty) has no control
/// to take, and is accepted as such.
///
/// # Errors
/// Handlers were offered, yet no serving MH holds the meeting.
pub fn control_verdict(offered_any: bool, held_before: &[String]) -> Result<(), String> {
    if offered_any && held_before.is_empty() {
        return Err(
            "a participant's current MediaHandlerSet is non-empty, yet NO serving MH holds the \
             meeting before the leave — so \"held nowhere\" after it would prove nothing. The \
             probe asks about the wrong meeting or owner, or the test released the meeting on \
             its handlers itself and left none holding it"
                .to_string(),
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_meeting_with_handlers_must_be_held_before_the_leave() {
        let held = vec!["mh-s0-a".to_string()];
        assert!(control_verdict(true, &held).is_ok());
        let err = control_verdict(true, &[]).unwrap_err();
        assert!(err.contains("prove nothing"), "{err}");
    }

    #[test]
    fn a_meeting_with_no_handler_has_no_control_to_take() {
        assert!(control_verdict(false, &[]).is_ok());
        // Held without an offered set is not refused: the participants' view
        // may lag a replacement MC acquired.
        assert!(control_verdict(false, &["mh-s1-b".to_string()]).is_ok());
    }
}
