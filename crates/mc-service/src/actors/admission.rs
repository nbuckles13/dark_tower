//! Meeting admission: THE decision whether the meeting controller takes one
//! more meeting (ADR-0023 §5b, "MC can reject meeting").
//!
//! Decided inside the controller actor's one creation body, against the
//! controller's own live meeting map, so check and insert happen in one actor
//! turn: concurrent assignments near the ceiling admit exactly as many as fit.
//! Before this, the gRPC handler compared a lifetime counter it only ever
//! incremented, so a pod refused everything after `MC_MAX_MEETINGS` meetings
//! EVER (docs/TODO.md, closed by this module).

use crate::errors::{CapacityLimit, CapacityRefusal, McError};

/// Estimated number of participants per meeting for capacity planning.
///
/// When checking if MC can accept a new meeting, we estimate the participant
/// load based on this constant. This provides headroom to avoid accepting
/// meetings that would immediately hit participant limits.
///
/// Based on typical meeting sizes in video conferencing (median ~8 participants).
/// Conservative estimate ensures we don't overcommit.
pub const ESTIMATED_PARTICIPANTS_PER_MEETING: u32 = 10;

/// The admission ceilings the meeting controller enforces.
///
/// Production builds this ONLY through `Config::admission_limits()` (the
/// required, bounded `MC_MAX_MEETINGS` / `MC_MAX_PARTICIPANTS`); the same value
/// is published as `mc_meetings_limit` / `mc_participants_limit`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdmissionLimits {
    /// Maximum concurrent meetings (`MC_MAX_MEETINGS`).
    pub max_meetings: u32,
    /// Maximum participants across all meetings (`MC_MAX_PARTICIPANTS`).
    pub max_participants: u32,
}

impl AdmissionLimits {
    /// No effective ceiling (`u32::MAX` for both). **Test builds only**: an
    /// unbounded admission limit in production is the denial of service the
    /// limits exist to prevent, so this is compiled out of release builds
    /// (the `test-seams` feature is `compile_error!`'d there).
    #[cfg(any(test, feature = "test-seams"))]
    #[must_use]
    pub const fn unbounded() -> Self {
        Self {
            max_meetings: u32::MAX,
            max_participants: u32::MAX,
        }
    }
}

/// Admit one more meeting, or refuse with the ceiling that tripped.
///
/// - Meetings: EXACT. `live_meetings` is the controller's own map, read in the
///   same actor turn that inserts.
/// - Participants: an ESTIMATE by design. `live_participants` is the count
///   other meeting actors maintain (read lock-free, may move concurrently), and
///   the new meeting is assumed to bring [`ESTIMATED_PARTICIPANTS_PER_MEETING`].
///
/// # Errors
///
/// [`McError::McCapacityExceeded`] naming the limit and the values compared.
pub fn admission(
    live_meetings: u32,
    live_participants: u32,
    limits: AdmissionLimits,
) -> Result<(), McError> {
    if live_meetings >= limits.max_meetings {
        return Err(McError::McCapacityExceeded(CapacityRefusal {
            limit: CapacityLimit::Meetings,
            live: live_meetings,
            max: limits.max_meetings,
        }));
    }
    if live_participants.saturating_add(ESTIMATED_PARTICIPANTS_PER_MEETING)
        > limits.max_participants
    {
        return Err(McError::McCapacityExceeded(CapacityRefusal {
            limit: CapacityLimit::Participants,
            live: live_participants,
            max: limits.max_participants,
        }));
    }
    Ok(())
}

#[cfg(test)]
#[expect(clippy::panic, reason = "test assertions")]
mod tests {
    use super::*;

    fn limits(max_meetings: u32, max_participants: u32) -> AdmissionLimits {
        AdmissionLimits {
            max_meetings,
            max_participants,
        }
    }

    fn refusal(r: Result<(), McError>) -> CapacityRefusal {
        match r {
            Err(McError::McCapacityExceeded(refusal)) => refusal,
            other => panic!("expected McCapacityExceeded, got {other:?}"),
        }
    }

    #[test]
    fn below_both_ceilings_admits() {
        assert!(admission(0, 0, limits(100, 1000)).is_ok());
        assert!(admission(999, 0, limits(1000, 10_000)).is_ok());
    }

    #[test]
    fn at_or_over_meeting_ceiling_refuses_with_meetings() {
        for live in [10, 11] {
            assert_eq!(
                refusal(admission(live, 0, limits(10, 1000))),
                CapacityRefusal {
                    limit: CapacityLimit::Meetings,
                    live,
                    max: 10
                }
            );
        }
        assert!(admission(9, 0, limits(10, 1000)).is_ok());
    }

    #[test]
    fn participant_headroom_uses_the_estimate() {
        // 90 + 10 == 100: exactly at the cap is admitted.
        assert!(admission(0, 90, limits(100, 100)).is_ok());
        // 91 + 10 > 100: refused on participants.
        assert_eq!(
            refusal(admission(0, 91, limits(100, 100))),
            CapacityRefusal {
                limit: CapacityLimit::Participants,
                live: 91,
                max: 100
            }
        );
    }

    #[test]
    fn meeting_ceiling_is_checked_first() {
        assert_eq!(
            refusal(admission(5, 1000, limits(5, 10))).limit,
            CapacityLimit::Meetings
        );
    }

    #[test]
    fn participant_estimate_saturates() {
        assert_eq!(
            refusal(admission(0, u32::MAX, limits(10, 100))).limit,
            CapacityLimit::Participants
        );
    }

    #[test]
    fn unbounded_admits_anything_countable() {
        assert!(admission(u32::MAX - 1, u32::MAX - 10, AdmissionLimits::unbounded()).is_ok());
    }
}
