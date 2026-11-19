//! Actor metrics and mailbox monitoring (ADR-0023 Section 2).
//!
//! Provides mailbox depth monitoring with configurable thresholds:
//!
//! | Actor Type | Normal | Warning | Critical |
//! |------------|--------|---------|----------|
//! | Meeting    | < 100  | 100-500 | > 500    |
//! | Connection | < 50   | 50-200  | > 200    |
//!
//! All metrics are emitted with the `mc_` prefix per ADR-0023 naming conventions.
//!
//! # Prometheus Integration
//!
//! Internal metrics are wired to Prometheus via the observability module:
//! - `ControllerMetrics` holds the live meeting and participant counts
//!   (`LiveGauge`s publishing `mc_meetings_active` / `mc_participants_active`).
//!   The SAME counts feed the GC heartbeats and admission.
//! - `ActorMetrics` holds the live connection count (`mc_connections_active`)
//!   and updates `mc_actor_panics_total`
//! - `MailboxMonitor` updates `mc_actor_mailbox_depth`, `mc_messages_dropped_total`
//!
//! # Live counts are slots, not paired calls
//!
//! Each counted entity (a controller's `ManagedMeeting`, a meeting's
//! `Participant`, a meeting's `ManagedConnection`) HOLDS a `LiveSlot`, so
//! removal, bulk drain, actor drop, cancellation and unwind all release the
//! count by construction. Paired increment/decrement calls drifted: the
//! participant and connection counts leaked on cancel/panic, and nothing
//! wrote the heartbeat meeting count at all.

use common::observability::live_gauge::{LiveGauge, LiveSlot};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use tracing::{debug, warn};

use crate::observability::metrics as prom;

/// Mailbox depth thresholds for meeting actors.
pub const MEETING_MAILBOX_NORMAL: usize = 100;
pub const MEETING_MAILBOX_WARNING: usize = 500;

/// Mailbox depth thresholds for participant actors.
pub const PARTICIPANT_MAILBOX_NORMAL: usize = 50;
pub const PARTICIPANT_MAILBOX_WARNING: usize = 200;

/// Actor type for metrics labeling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActorType {
    /// MeetingControllerActor (singleton).
    Controller,
    /// MeetingActor (one per meeting).
    Meeting,
    /// ParticipantActor (one per participant).
    Participant,
}

impl ActorType {
    /// Returns the actor type as a string for metric labels.
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            ActorType::Controller => "controller",
            ActorType::Meeting => "meeting",
            ActorType::Participant => "participant",
        }
    }

    /// Returns the warning threshold for this actor type.
    #[must_use]
    pub const fn warning_threshold(&self) -> usize {
        match self {
            ActorType::Controller => MEETING_MAILBOX_WARNING, // Use meeting thresholds
            ActorType::Meeting => MEETING_MAILBOX_WARNING,
            ActorType::Participant => PARTICIPANT_MAILBOX_WARNING,
        }
    }

    /// Returns the normal threshold for this actor type.
    #[must_use]
    pub const fn normal_threshold(&self) -> usize {
        match self {
            ActorType::Controller => MEETING_MAILBOX_NORMAL,
            ActorType::Meeting => MEETING_MAILBOX_NORMAL,
            ActorType::Participant => PARTICIPANT_MAILBOX_NORMAL,
        }
    }
}

/// Mailbox depth level for alerting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MailboxLevel {
    /// Below normal threshold.
    Normal,
    /// Between normal and warning thresholds.
    Warning,
    /// Above warning threshold.
    Critical,
}

/// Mailbox monitor for tracking queue depth and emitting metrics.
#[derive(Debug)]
pub struct MailboxMonitor {
    /// Actor type for labeling.
    actor_type: ActorType,
    /// Actor identifier (meeting_id, connection_id, etc.).
    actor_id: String,
    /// Current mailbox depth.
    depth: AtomicUsize,
    /// Peak mailbox depth since last reset.
    peak_depth: AtomicUsize,
    /// Total messages processed.
    messages_processed: AtomicU64,
    /// Messages dropped due to backpressure.
    messages_dropped: AtomicU64,
}

impl MailboxMonitor {
    /// Create a new mailbox monitor for the given actor.
    #[must_use]
    pub fn new(actor_type: ActorType, actor_id: impl Into<String>) -> Self {
        Self {
            actor_type,
            actor_id: actor_id.into(),
            depth: AtomicUsize::new(0),
            peak_depth: AtomicUsize::new(0),
            messages_processed: AtomicU64::new(0),
            messages_dropped: AtomicU64::new(0),
        }
    }

    /// Record a message being added to the mailbox.
    ///
    /// Updates internal tracking and emits to Prometheus gauge.
    pub fn record_enqueue(&self) {
        let new_depth = self.depth.fetch_add(1, Ordering::Relaxed) + 1;

        // Update peak if necessary
        let mut current_peak = self.peak_depth.load(Ordering::Relaxed);
        while new_depth > current_peak {
            match self.peak_depth.compare_exchange_weak(
                current_peak,
                new_depth,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(actual) => current_peak = actual,
            }
        }

        // Emit to Prometheus
        prom::set_actor_mailbox_depth(self.actor_type.as_str(), new_depth);

        // Check thresholds and log warnings
        let level = self.level_for_depth(new_depth);
        if level == MailboxLevel::Critical {
            warn!(
                target: "mc.actor.mailbox",
                actor_type = self.actor_type.as_str(),
                actor_id = %self.actor_id,
                depth = new_depth,
                threshold = self.actor_type.warning_threshold(),
                "Mailbox depth critical"
            );
        } else if level == MailboxLevel::Warning && new_depth == self.actor_type.normal_threshold()
        {
            // Log once when crossing the warning threshold
            debug!(
                target: "mc.actor.mailbox",
                actor_type = self.actor_type.as_str(),
                actor_id = %self.actor_id,
                depth = new_depth,
                "Mailbox depth elevated"
            );
        }
    }

    /// Record a message being removed from the mailbox (processed).
    ///
    /// Updates internal tracking and emits to Prometheus gauge.
    pub fn record_dequeue(&self) {
        let new_depth = self.depth.fetch_sub(1, Ordering::Relaxed).saturating_sub(1);
        self.messages_processed.fetch_add(1, Ordering::Relaxed);

        // Emit to Prometheus
        prom::set_actor_mailbox_depth(self.actor_type.as_str(), new_depth);
    }

    /// Record a message being dropped due to backpressure.
    ///
    /// Increments internal counter and emits to Prometheus counter.
    pub fn record_drop(&self) {
        self.messages_dropped.fetch_add(1, Ordering::Relaxed);

        // Emit to Prometheus
        prom::record_message_dropped(self.actor_type.as_str());

        warn!(
            target: "mc.actor.mailbox",
            actor_type = self.actor_type.as_str(),
            actor_id = %self.actor_id,
            dropped = self.messages_dropped.load(Ordering::Relaxed),
            "Message dropped due to backpressure"
        );
    }

    /// Get the current mailbox depth.
    #[must_use]
    pub fn current_depth(&self) -> usize {
        self.depth.load(Ordering::Relaxed)
    }

    /// Get the peak mailbox depth.
    #[must_use]
    pub fn peak_depth(&self) -> usize {
        self.peak_depth.load(Ordering::Relaxed)
    }

    /// Get total messages processed.
    #[must_use]
    pub fn messages_processed(&self) -> u64 {
        self.messages_processed.load(Ordering::Relaxed)
    }

    /// Get total messages dropped.
    #[must_use]
    pub fn messages_dropped(&self) -> u64 {
        self.messages_dropped.load(Ordering::Relaxed)
    }

    /// Get the current mailbox level.
    #[must_use]
    pub fn current_level(&self) -> MailboxLevel {
        self.level_for_depth(self.current_depth())
    }

    /// Reset peak depth counter.
    pub fn reset_peak(&self) {
        self.peak_depth
            .store(self.current_depth(), Ordering::Relaxed);
    }

    /// Determine mailbox level for a given depth.
    fn level_for_depth(&self, depth: usize) -> MailboxLevel {
        if depth > self.actor_type.warning_threshold() {
            MailboxLevel::Critical
        } else if depth > self.actor_type.normal_threshold() {
            MailboxLevel::Warning
        } else {
            MailboxLevel::Normal
        }
    }
}

/// The live meeting and participant counts MC reports to the Global
/// Controller and admits against.
///
/// Shared between the actor system (whose counted entities hold the slots)
/// and the heartbeat task (which reads [`Self::snapshot`]). Build ONCE per
/// process in production: each count publishes its Prometheus gauge by delta.
#[derive(Debug)]
pub struct ControllerMetrics {
    /// One slot per meeting the controller holds (`ManagedMeeting`).
    meetings: Arc<LiveGauge>,
    /// One slot per participant on the roster of some meeting (`Participant`).
    participants: Arc<LiveGauge>,
}

/// Snapshot of controller metrics at a point in time.
#[derive(Debug, Clone, Copy)]
pub struct ControllerMetricsSnapshot {
    /// Current number of active meetings.
    pub meetings: u32,
    /// Current number of active participants.
    pub participants: u32,
}

/// A live count as the `u32` GC's proto carries; saturates (never wraps).
fn as_u32(count: u64) -> u32 {
    u32::try_from(count).unwrap_or(u32::MAX)
}

impl ControllerMetrics {
    /// Create the shared counts, publishing `mc_meetings_active` and
    /// `mc_participants_active` (both zero-initialised here).
    #[must_use]
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            meetings: LiveGauge::new(Some(prom::meetings_active_sink())),
            participants: LiveGauge::new(Some(prom::participants_active_sink())),
        })
    }

    /// Get the current meeting count.
    #[must_use]
    pub fn meetings(&self) -> u32 {
        as_u32(self.meetings.get())
    }

    /// Get the current participant count.
    #[must_use]
    pub fn participants(&self) -> u32 {
        as_u32(self.participants.get())
    }

    /// The slot a held meeting carries for as long as the controller holds it.
    #[must_use]
    pub fn meeting_slot(&self) -> LiveSlot {
        self.meetings.slot()
    }

    /// The slot a rostered participant carries for as long as it is on a
    /// meeting's roster.
    #[must_use]
    pub fn participant_slot(&self) -> LiveSlot {
        self.participants.slot()
    }

    /// The counts the GC heartbeats report: THE production read path.
    #[must_use]
    pub fn snapshot(&self) -> ControllerMetricsSnapshot {
        ControllerMetricsSnapshot {
            meetings: self.meetings(),
            participants: self.participants(),
        }
    }
}

/// Aggregated metrics for the actor system.
#[derive(Debug)]
pub struct ActorMetrics {
    /// One slot per live client connection a meeting holds
    /// (`ManagedConnection`); publishes `mc_connections_active`.
    connections: Arc<LiveGauge>,
    /// Total actor panics (indicates bugs).
    pub actor_panics: AtomicU64,
    /// Total messages processed across all actors.
    pub total_messages_processed: AtomicU64,
}

impl ActorMetrics {
    /// Create a new shared metrics instance. Build ONCE per process in
    /// production: the connection count publishes its gauge by delta.
    #[must_use]
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            connections: LiveGauge::new(Some(prom::connections_active_sink())),
            actor_panics: AtomicU64::new(0),
            total_messages_processed: AtomicU64::new(0),
        })
    }

    /// The slot a meeting's managed connection carries while it is held.
    #[must_use]
    pub fn connection_slot(&self) -> LiveSlot {
        self.connections.slot()
    }

    /// Record an actor panic.
    ///
    /// Increments internal counter and emits to Prometheus counter.
    pub fn record_panic(&self, actor_type: ActorType) {
        self.actor_panics.fetch_add(1, Ordering::Relaxed);

        // Emit to Prometheus
        prom::record_actor_panic(actor_type.as_str());

        tracing::error!(
            target: "mc.actor.panic",
            actor_type = actor_type.as_str(),
            total_panics = self.actor_panics.load(Ordering::Relaxed),
            "Actor panic detected - indicates bug, investigation required"
        );
    }

    /// Record a message being processed.
    pub fn record_message_processed(&self) {
        self.total_messages_processed
            .fetch_add(1, Ordering::Relaxed);
    }

    /// Get current connection count.
    #[must_use]
    pub fn connection_count(&self) -> usize {
        usize::try_from(self.connections.get()).unwrap_or(usize::MAX)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn test_actor_type_as_str() {
        assert_eq!(ActorType::Controller.as_str(), "controller");
        assert_eq!(ActorType::Meeting.as_str(), "meeting");
        assert_eq!(ActorType::Participant.as_str(), "participant");
    }

    #[test]
    fn test_actor_type_thresholds() {
        assert_eq!(ActorType::Meeting.normal_threshold(), 100);
        assert_eq!(ActorType::Meeting.warning_threshold(), 500);
        assert_eq!(ActorType::Participant.normal_threshold(), 50);
        assert_eq!(ActorType::Participant.warning_threshold(), 200);
    }

    #[test]
    fn test_mailbox_monitor_enqueue_dequeue() {
        let monitor = MailboxMonitor::new(ActorType::Meeting, "meeting-123");

        assert_eq!(monitor.current_depth(), 0);

        monitor.record_enqueue();
        assert_eq!(monitor.current_depth(), 1);
        assert_eq!(monitor.peak_depth(), 1);

        monitor.record_enqueue();
        monitor.record_enqueue();
        assert_eq!(monitor.current_depth(), 3);
        assert_eq!(monitor.peak_depth(), 3);

        monitor.record_dequeue();
        assert_eq!(monitor.current_depth(), 2);
        assert_eq!(monitor.peak_depth(), 3); // Peak stays at 3
        assert_eq!(monitor.messages_processed(), 1);
    }

    #[test]
    fn test_mailbox_monitor_levels() {
        let monitor = MailboxMonitor::new(ActorType::Meeting, "meeting-123");

        // Normal level (< 100)
        assert_eq!(monitor.current_level(), MailboxLevel::Normal);

        // Simulate high depth
        for _ in 0..150 {
            monitor.record_enqueue();
        }
        assert_eq!(monitor.current_level(), MailboxLevel::Warning);

        // Simulate critical depth (> 500)
        for _ in 0..400 {
            monitor.record_enqueue();
        }
        assert_eq!(monitor.current_level(), MailboxLevel::Critical);
    }

    #[test]
    fn test_mailbox_monitor_participant_thresholds() {
        let monitor = MailboxMonitor::new(ActorType::Participant, "part-456");

        // Normal (< 50)
        assert_eq!(monitor.current_level(), MailboxLevel::Normal);

        // Warning (50-200)
        for _ in 0..75 {
            monitor.record_enqueue();
        }
        assert_eq!(monitor.current_level(), MailboxLevel::Warning);

        // Critical (> 200)
        for _ in 0..150 {
            monitor.record_enqueue();
        }
        assert_eq!(monitor.current_level(), MailboxLevel::Critical);
    }

    #[test]
    fn test_mailbox_monitor_drop() {
        let monitor = MailboxMonitor::new(ActorType::Meeting, "meeting-123");

        monitor.record_drop();
        assert_eq!(monitor.messages_dropped(), 1);

        monitor.record_drop();
        assert_eq!(monitor.messages_dropped(), 2);
    }

    #[test]
    fn test_mailbox_monitor_reset_peak() {
        let monitor = MailboxMonitor::new(ActorType::Meeting, "meeting-123");

        for _ in 0..10 {
            monitor.record_enqueue();
        }
        assert_eq!(monitor.peak_depth(), 10);

        for _ in 0..5 {
            monitor.record_dequeue();
        }
        assert_eq!(monitor.peak_depth(), 10); // Still 10
        assert_eq!(monitor.current_depth(), 5);

        monitor.reset_peak();
        assert_eq!(monitor.peak_depth(), 5); // Reset to current
    }

    #[test]
    fn test_actor_metrics_connection_slots() {
        let metrics = ActorMetrics::new();
        assert_eq!(metrics.connection_count(), 0);

        let a = metrics.connection_slot();
        let b = metrics.connection_slot();
        let c = metrics.connection_slot();
        assert_eq!(metrics.connection_count(), 3);

        drop(b);
        assert_eq!(metrics.connection_count(), 2);
        drop((a, c));
        assert_eq!(metrics.connection_count(), 0);
    }

    #[test]
    fn test_actor_metrics_panics() {
        let metrics = ActorMetrics::new();

        metrics.record_panic(ActorType::Meeting);
        assert_eq!(metrics.actor_panics.load(Ordering::Relaxed), 1);

        metrics.record_panic(ActorType::Participant);
        assert_eq!(metrics.actor_panics.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn test_mailbox_level_equality() {
        assert_eq!(MailboxLevel::Normal, MailboxLevel::Normal);
        assert_ne!(MailboxLevel::Normal, MailboxLevel::Warning);
        assert_ne!(MailboxLevel::Warning, MailboxLevel::Critical);
    }

    #[test]
    fn test_controller_metrics_slots_feed_the_snapshot() {
        let metrics = ControllerMetrics::new();
        let snapshot = metrics.snapshot();
        assert_eq!((snapshot.meetings, snapshot.participants), (0, 0));

        let m1 = metrics.meeting_slot();
        let m2 = metrics.meeting_slot();
        let p: Vec<_> = (0..4).map(|_| metrics.participant_slot()).collect();
        let snapshot = metrics.snapshot();
        assert_eq!((snapshot.meetings, snapshot.participants), (2, 4));
        assert_eq!(metrics.meetings(), 2);
        assert_eq!(metrics.participants(), 4);

        drop(m1);
        drop(p);
        let snapshot = metrics.snapshot();
        assert_eq!((snapshot.meetings, snapshot.participants), (1, 0));
        drop(m2);
        assert_eq!(metrics.snapshot().meetings, 0);
    }

    #[test]
    fn test_controller_metrics_count_saturates_into_u32() {
        assert_eq!(as_u32(5), 5);
        assert_eq!(as_u32(u64::from(u32::MAX) + 1), u32::MAX);
    }
}
