//! RAII live counts: [`LiveGauge`] and [`LiveSlot`].
//!
//! A live count ("meetings held", "connections open") kept by paired
//! increment/decrement CALLS drifts as soon as one exit path forgets its
//! decrement: a bulk drain, a cancellation, an unwind. A count that only rises
//! turns an admission ceiling into a lifetime total (the MC `AtCapacity` bug
//! this type was introduced for).
//!
//! Here the counted entity HOLDS its [`LiveSlot`]. Taking the slot increments
//! the count; dropping it decrements it, exactly once. "Counted" therefore
//! means "exists": every way the holder can go away (removed from a map, a map
//! drained, an actor dropped, a task cancelled or unwound) releases the count
//! by construction, and the count cannot underflow because a slot only ever
//! undoes its own increment.
//!
//! # Publication
//!
//! A gauge may carry a DELTA hook: called with `+1` when a slot is taken,
//! `-1` when one is dropped, and `0` once at construction. A service hook is
//! one line, `move |d| gauge.increment(f64::from(d))`: the construction-time
//! `+0` registers the series at 0, so it exists from startup, not from the
//! first event. Deltas
//! commute, so concurrent slots on different tasks can never leave the
//! published value stale, which a "set the gauge to the current count" hook
//! could (two racing sets landing out of order).
//!
//! The published series is a second accumulator. It equals [`LiveGauge::get`]
//! only while ONE `LiveGauge` publishes to it: build each publishing gauge
//! once, at boot.
//!
//! The hook is a closure the service builds from its own pre-resolved metric
//! handle; this module names no metric and depends on nothing but `std`.
//!
//! The hook MUST NOT panic: it runs inside `Drop`, and a panic in `Drop`
//! during an unwind aborts the process. The count itself is updated before
//! the hook runs on both paths, so even a panicking hook cannot corrupt it.

use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

/// A delta-shaped publish hook: `+1`, `-1`, or `0` (registration at
/// construction). See the module docs.
pub type DeltaHook = Box<dyn Fn(i32) + Send + Sync>;

/// A live count whose units are [`LiveSlot`]s held by the counted entities.
pub struct LiveGauge {
    count: AtomicU64,
    on_change: Option<DeltaHook>,
}

impl LiveGauge {
    /// A gauge, publishing through `on_change` when given. The hook is called
    /// once with `0` here so the published series exists from construction.
    #[must_use]
    pub fn new(on_change: Option<DeltaHook>) -> Arc<Self> {
        if let Some(hook) = &on_change {
            hook(0);
        }
        Arc::new(Self {
            count: AtomicU64::new(0),
            on_change,
        })
    }

    /// The current count: the number of live slots. Lock-free.
    #[must_use]
    pub fn get(&self) -> u64 {
        self.count.load(Ordering::SeqCst)
    }

    /// Take one slot: the count rises by one until the slot is dropped.
    ///
    /// The slot is constructed BEFORE the `+1` hook runs, so a panicking hook
    /// unwinds through the slot's `Drop` and the count returns to its prior
    /// value instead of leaking `+1`.
    #[must_use = "dropping the slot immediately releases it; hold it for as long as the entity is live"]
    pub fn slot(self: &Arc<Self>) -> LiveSlot {
        self.count.fetch_add(1, Ordering::SeqCst);
        let slot = LiveSlot {
            gauge: Arc::clone(self),
        };
        self.publish(1);
        slot
    }

    fn publish(&self, delta: i32) {
        if let Some(hook) = &self.on_change {
            hook(delta);
        }
    }
}

impl fmt::Debug for LiveGauge {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LiveGauge")
            .field("count", &self.get())
            .field("publishes", &self.on_change.is_some())
            .finish()
    }
}

/// One unit of a [`LiveGauge`]. Only [`LiveGauge::slot`] makes one; it is
/// not `Clone`; dropping it decrements the count exactly once.
pub struct LiveSlot {
    gauge: Arc<LiveGauge>,
}

impl fmt::Debug for LiveSlot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LiveSlot").finish_non_exhaustive()
    }
}

impl Drop for LiveSlot {
    fn drop(&mut self) {
        // The count first, then the hook: the count is right whatever the
        // hook does. No lock, no unwrap: nothing here can panic but the hook.
        self.gauge.count.fetch_sub(1, Ordering::SeqCst);
        self.gauge.publish(-1);
    }
}

#[cfg(test)]
#[expect(clippy::panic, reason = "test assertions")]
mod tests {
    use super::*;
    use std::panic::{catch_unwind, AssertUnwindSafe};
    use std::sync::atomic::AtomicBool;
    use std::sync::Mutex;

    /// A gauge whose hook records every delta.
    fn recording() -> (Arc<LiveGauge>, Arc<Mutex<Vec<i32>>>) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&seen);
        let gauge = LiveGauge::new(Some(Box::new(move |d| sink.lock().unwrap().push(d))));
        (gauge, seen)
    }

    #[test]
    fn construction_publishes_zero_once() {
        let (gauge, seen) = recording();
        assert_eq!(gauge.get(), 0);
        assert_eq!(*seen.lock().unwrap(), vec![0]);
    }

    #[test]
    fn slot_increments_and_drop_decrements() {
        let (gauge, seen) = recording();
        let a = gauge.slot();
        let b = gauge.slot();
        assert_eq!(gauge.get(), 2);
        drop(a);
        assert_eq!(gauge.get(), 1);
        drop(b);
        assert_eq!(gauge.get(), 0);
        assert_eq!(*seen.lock().unwrap(), vec![0, 1, 1, -1, -1]);
    }

    #[test]
    fn out_of_order_drops_return_to_zero_and_deltas_sum_to_count() {
        let (gauge, seen) = recording();
        let mut slots: Vec<LiveSlot> = (0..7).map(|_| gauge.slot()).collect();
        // Drop in a scrambled order, checking the published sum each time.
        for idx in [3usize, 0, 4, 1, 2, 1, 0] {
            drop(slots.remove(idx));
            let sum: i32 = seen.lock().unwrap().iter().sum();
            assert_eq!(u64::try_from(sum).unwrap(), gauge.get());
        }
        assert!(slots.is_empty());
        assert_eq!(gauge.get(), 0);
    }

    #[test]
    fn concurrent_slots_on_threads_return_to_zero() {
        let (gauge, seen) = recording();
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let g = Arc::clone(&gauge);
                std::thread::spawn(move || {
                    for _ in 0..500 {
                        let s = g.slot();
                        drop(s);
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(gauge.get(), 0);
        assert_eq!(seen.lock().unwrap().iter().sum::<i32>(), 0);
    }

    #[test]
    fn slot_dropped_during_unwind_is_released() {
        let (gauge, seen) = recording();
        let g = Arc::clone(&gauge);
        let result = catch_unwind(AssertUnwindSafe(move || {
            let _held = g.slot();
            panic!("holder unwinds");
        }));
        assert!(result.is_err());
        assert_eq!(gauge.get(), 0);
        assert_eq!(seen.lock().unwrap().iter().sum::<i32>(), 0);
    }

    /// A hook that panics on the first call with `delta` (after construction).
    fn panicking_once_on(delta: i32) -> (Arc<LiveGauge>, Arc<Mutex<Vec<i32>>>) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&seen);
        let fired = AtomicBool::new(false);
        let gauge = LiveGauge::new(Some(Box::new(move |d| {
            let first = d == delta && !fired.swap(true, Ordering::SeqCst);
            assert!(!first, "hook panics once");
            sink.lock().unwrap().push(d);
        })));
        (gauge, seen)
    }

    #[test]
    fn panicking_increment_hook_does_not_leak_the_count() {
        let (gauge, _seen) = panicking_once_on(1);
        let before = gauge.get();
        let g = Arc::clone(&gauge);
        let result = catch_unwind(AssertUnwindSafe(move || {
            let _slot = g.slot();
        }));
        assert!(result.is_err(), "the hook panicked");
        assert_eq!(gauge.get(), before, "the unwound slot restored the count");

        // Later slots keep counting and publishing.
        let s = gauge.slot();
        assert_eq!(gauge.get(), before + 1);
        drop(s);
        assert_eq!(gauge.get(), before);
    }

    #[test]
    fn panicking_decrement_hook_still_decrements() {
        let (gauge, seen) = panicking_once_on(-1);
        let s = gauge.slot();
        let result = catch_unwind(AssertUnwindSafe(move || drop(s)));
        assert!(result.is_err(), "the hook panicked");
        assert_eq!(
            gauge.get(),
            0,
            "the count was decremented before the hook ran"
        );

        let s = gauge.slot();
        assert_eq!(gauge.get(), 1);
        drop(s);
        assert_eq!(gauge.get(), 0);
        assert_eq!(*seen.lock().unwrap().last().unwrap(), -1);
    }

    #[test]
    fn unpublished_gauge_counts() {
        let gauge = LiveGauge::new(None);
        let s = gauge.slot();
        assert_eq!(gauge.get(), 1);
        drop(s);
        assert_eq!(gauge.get(), 0);
    }
}
