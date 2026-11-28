//! When a video publisher starts a group: the pure state machine behind
//! [`GroupStartSource`]. No I/O; time is a `tokio::time::Instant` the caller
//! passes, so paused-time tests drive it exactly.

use std::time::Duration;
use tokio::time::Instant;

/// What may start a new group after the first (see the module docs of
/// [`super`] for the agreed semantics of each value).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GroupStartSource {
    /// Groups start only at stream start. Also the never-keying source.
    #[default]
    None,
    /// A new group every interval on tokio time. **Fixture-only — never a
    /// production keyframe interval** (ADR-0036 as amended has none).
    Periodic(Duration),
}

/// Why a group started.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GroupStartCause {
    /// The first group of the stream.
    StreamStart,
    /// The fixture-only periodic cadence.
    Periodic,
    /// The first frame after a compliant publisher is re-directed: a resume is
    /// a new group (story 3: the counter increments on every keyframe,
    /// including the one that starts a resume).
    Resume,
}

/// One entry of the ordered publisher log. In-memory only (R-30): never
/// logged, and its `Debug` prints variant and cause only — never a counter —
/// so a failing `assert_eq!` on the log does not leak one.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum PublisherEvent {
    /// A group started (decided; its first frame goes out on the next send).
    GroupStart {
        /// The new group's counter.
        gop_counter: u32,
        /// Why.
        cause: GroupStartCause,
    },
    /// A group start was due at `u32::MAX`: the stream stopped, never wrapped.
    Exhausted,
    /// MH stopped the group stream (STOP_SENDING): the stream is dropped and
    /// frames are withheld until the next decided group start.
    StreamStoppedByPeer,
}

impl std::fmt::Debug for PublisherEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::GroupStart { cause, .. } => f
                .debug_struct("GroupStart")
                .field("cause", cause)
                .finish_non_exhaustive(),
            Self::Exhausted => f.write_str("Exhausted"),
            Self::StreamStoppedByPeer => f.write_str("StreamStoppedByPeer"),
        }
    }
}

/// A scheduler decision the publisher must act on. `Debug` omits the counter.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    /// Start a new group carrying this counter.
    GroupStart {
        /// The new group's counter.
        gop_counter: u32,
        /// Why.
        cause: GroupStartCause,
    },
    /// The counter is exhausted: stop the stream.
    Exhausted,
}

impl std::fmt::Debug for Decision {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::GroupStart { cause, .. } => f
                .debug_struct("GroupStart")
                .field("cause", cause)
                .finish_non_exhaustive(),
            Self::Exhausted => f.write_str("Exhausted"),
        }
    }
}

/// The group-start state machine for ONE stream. `Debug` prints only the
/// source and whether it is exhausted (its counters are stream identity).
pub struct GroupScheduler {
    source: GroupStartSource,
    current: Option<u32>,
    next_periodic: Option<Instant>,
    exhausted: bool,
    events: Vec<PublisherEvent>,
}

impl std::fmt::Debug for GroupScheduler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GroupScheduler")
            .field("exhausted", &self.exhausted)
            .finish_non_exhaustive()
    }
}

impl GroupScheduler {
    /// A scheduler that has not started its first group.
    #[must_use]
    pub fn new(source: GroupStartSource) -> Self {
        Self {
            source,
            current: None,
            next_periodic: None,
            exhausted: false,
            events: Vec::new(),
        }
    }

    /// Test-only: a scheduler whose current group already carries `current`
    /// (started at `now`), so the counter ceiling is reachable without four
    /// billion group starts.
    #[cfg(test)]
    pub(crate) fn started_at(source: GroupStartSource, current: u32, now: Instant) -> Self {
        let mut s = Self::new(source);
        s.current = Some(current);
        if let GroupStartSource::Periodic(interval) = source {
            s.next_periodic = Some(now + interval);
        }
        s
    }

    /// The current group's counter (`None` before the first group).
    #[must_use]
    pub fn current(&self) -> Option<u32> {
        self.current
    }

    /// Whether the stream stopped at the counter ceiling.
    #[must_use]
    pub fn is_exhausted(&self) -> bool {
        self.exhausted
    }

    /// The ordered event log.
    #[must_use]
    pub fn events(&self) -> &[PublisherEvent] {
        &self.events
    }

    /// Start the first group. Idempotent: once started it returns `None`.
    pub fn start(&mut self, now: Instant) -> Option<Decision> {
        if self.current.is_some() || self.exhausted {
            return None;
        }
        Some(self.begin_group(GroupStartCause::StreamStart, now))
    }

    /// Start the group a resume begins (after a withdrawal). `None` before the
    /// first group or once exhausted.
    pub fn resume(&mut self, now: Instant) -> Option<Decision> {
        if self.current.is_none() || self.exhausted {
            return None;
        }
        Some(self.begin_group(GroupStartCause::Resume, now))
    }

    /// Record that MH stopped the group stream.
    pub fn record_stopped_by_peer(&mut self) {
        self.events.push(PublisherEvent::StreamStoppedByPeer);
    }

    /// The next instant [`Self::poll`] may decide something, if any.
    #[must_use]
    pub fn next_deadline(&self) -> Option<Instant> {
        if self.exhausted {
            return None;
        }
        self.next_periodic
    }

    /// Fire whatever is due at `now`: the periodic cadence.
    pub fn poll(&mut self, now: Instant) -> Option<Decision> {
        if self.exhausted {
            return None;
        }
        if self.next_periodic.is_some_and(|at| now >= at) {
            return Some(self.begin_group(GroupStartCause::Periodic, now));
        }
        None
    }

    fn begin_group(&mut self, cause: GroupStartCause, now: Instant) -> Decision {
        let next = match self.current {
            None => Some(0),
            Some(c) => c.checked_add(1),
        };
        let Some(gop_counter) = next else {
            self.exhausted = true;
            self.next_periodic = None;
            self.events.push(PublisherEvent::Exhausted);
            return Decision::Exhausted;
        };
        self.current = Some(gop_counter);
        if let GroupStartSource::Periodic(interval) = self.source {
            self.next_periodic = Some(now + interval);
        }
        self.events
            .push(PublisherEvent::GroupStart { gop_counter, cause });
        Decision::GroupStart { gop_counter, cause }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn starts(events: &[PublisherEvent]) -> Vec<(u32, GroupStartCause)> {
        events
            .iter()
            .filter_map(|e| match e {
                PublisherEvent::GroupStart { gop_counter, cause } => Some((*gop_counter, *cause)),
                _ => None,
            })
            .collect()
    }

    #[tokio::test(start_paused = true)]
    async fn a_resume_is_a_new_group_and_never_precedes_the_first() {
        let mut s = GroupScheduler::new(GroupStartSource::None);
        assert_eq!(s.resume(Instant::now()), None, "no group yet: nothing");
        s.start(Instant::now());
        assert_eq!(
            s.resume(Instant::now()),
            Some(Decision::GroupStart {
                gop_counter: 1,
                cause: GroupStartCause::Resume
            })
        );
    }

    #[test]
    fn debug_never_prints_a_counter() {
        let gs = PublisherEvent::GroupStart {
            gop_counter: 0x0007_7777,
            cause: GroupStartCause::Resume,
        };
        let d = Decision::GroupStart {
            gop_counter: 0x0007_7777,
            cause: GroupStartCause::Periodic,
        };
        for text in [format!("{gs:?}"), format!("{d:?}")] {
            assert!(!text.contains(&0x0007_7777_u32.to_string()), "{text}");
            assert!(!text.to_lowercase().contains("77777"), "{text}");
            assert!(!text.contains("gop"), "{text}");
        }
        assert!(format!("{gs:?}").contains("Resume"));
    }

    #[tokio::test(start_paused = true)]
    async fn periodic_starts_a_group_every_interval_and_none_between() {
        let every = Duration::from_millis(100);
        let mut s = GroupScheduler::new(GroupStartSource::Periodic(every));
        let t0 = Instant::now();
        s.start(t0);
        for k in 1..=5_u32 {
            tokio::time::advance(every - Duration::from_millis(1)).await;
            assert_eq!(
                s.poll(Instant::now()),
                None,
                "nothing at k*interval - 1ms (k={k})"
            );
            tokio::time::advance(Duration::from_millis(1)).await;
            assert_eq!(
                s.poll(Instant::now()),
                Some(Decision::GroupStart {
                    gop_counter: k,
                    cause: GroupStartCause::Periodic
                }),
                "a group start at exactly k*interval (k={k})"
            );
            assert_eq!(s.poll(Instant::now()), None, "exactly one per tick");
        }
        assert_eq!(starts(s.events()).len(), 6);
    }

    #[tokio::test(start_paused = true)]
    async fn none_never_starts_a_group_after_the_first() {
        let mut s = GroupScheduler::new(GroupStartSource::None);
        s.start(Instant::now());
        assert_eq!(s.next_deadline(), None);
        for _ in 0..100 {
            tokio::time::advance(Duration::from_secs(60)).await;
            assert_eq!(s.poll(Instant::now()), None);
        }
        assert_eq!(starts(s.events()), vec![(0, GroupStartCause::StreamStart)]);
    }

    #[tokio::test(start_paused = true)]
    async fn the_counter_stops_at_u32_max_and_never_wraps() {
        let now = Instant::now();
        let every = Duration::from_millis(10);
        let mut p =
            GroupScheduler::started_at(GroupStartSource::Periodic(every), u32::MAX - 1, now);
        assert!(matches!(
            p.poll(now + every),
            Some(Decision::GroupStart {
                gop_counter: u32::MAX,
                ..
            })
        ));
        assert_eq!(p.poll(now + every * 2), Some(Decision::Exhausted));
        assert!(p.is_exhausted());
        assert_eq!(p.current(), Some(u32::MAX), "never wrapped to 0");
        assert_eq!(p.poll(now + every * 3), None);
        assert_eq!(p.next_deadline(), None);
        assert_eq!(p.resume(now), None);
        assert!(p.events().contains(&PublisherEvent::Exhausted));
    }
}
