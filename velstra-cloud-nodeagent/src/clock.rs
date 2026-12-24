//! The two clocks of a node.
//!
//! What is written into the cell is the time of day, because others compare it
//! with theirs. It can be put forward or back at any moment, as by the first
//! synchronisation after a start. Whoever waits for something on this machine
//! alone must not count by it: a deadline would be over at once, or not for
//! hours. That is counted by the time since the machine was started. Nobody sets
//! that one, and it goes on while the machine is suspended.

use rustix::time::{ClockId, clock_gettime};
use serde::{Deserialize, Serialize};
use velstra_cloud_model::meta::Timestamp;

/// Milliseconds since this machine was started.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Moment(pub i64);

impl Moment {
    pub fn now() -> Self {
        let now = clock_gettime(ClockId::Boottime);
        Self(now.tv_sec * 1000 + now.tv_nsec / 1_000_000)
    }

    pub fn earlier_by(self, ms: u64) -> Self {
        Self(self.0.saturating_sub_unsigned(ms))
    }

    pub fn later_by(self, ms: u64) -> Self {
        Self(self.0.saturating_add_unsigned(ms))
    }

    /// The milliseconds since `then`, and 0 if that is yet to come.
    pub fn since(self, then: Moment) -> u64 {
        u64::try_from(self.0.saturating_sub(then.0)).unwrap_or(0)
    }

    /// When the time of day was `at`, as far as that clock is right now. Only
    /// for what this machine has not noted by this one. Never yet to come.
    pub fn when(at: Timestamp) -> Self {
        Self::now().earlier_by(time_of_day().0.saturating_sub(at.0))
    }

    /// The other way round, for somebody who reads it.
    pub fn as_time_of_day(self) -> Timestamp {
        let ago = Self::now().since(self);
        Timestamp(time_of_day().0.saturating_sub(ago))
    }
}

/// Which start of the machine the moments belong to. Empty if the kernel does
/// not say, and that is the same as none.
pub fn this_start() -> String {
    std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
        .map(|id| id.trim().to_string())
        .unwrap_or_default()
}

thread_local! {
    static AHEAD_MS: std::cell::Cell<i64> = const { std::cell::Cell::new(0) };
}

/// The time of day, as this machine has it.
pub fn time_of_day() -> Timestamp {
    let ahead = AHEAD_MS.with(std::cell::Cell::get);
    Timestamp(Timestamp::now().0.saturating_add_signed(ahead))
}

/// Pretend somebody put the time of day forward or back, for this thread. For
/// tests.
#[doc(hidden)]
pub fn pretend_time_of_day_is_ahead(by_ms: i64) {
    AHEAD_MS.with(|ahead| ahead.set(by_ms));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_moment_is_not_moved_by_the_time_of_day() {
        let before = Moment::now();
        let noon = time_of_day();
        for ahead in [3_600_000, -3_600_000] {
            pretend_time_of_day_is_ahead(ahead);
            assert!(Moment::now().since(before) < 10_000);
        }
        pretend_time_of_day_is_ahead(0);
        assert!(Moment::now().since(Moment::when(noon)) < 10_000);
        let then = Timestamp(noon.0 - 60_000);
        assert!((60_000..70_000).contains(&Moment::now().since(Moment::when(then))));
        assert!(Moment::when(Timestamp(noon.0 + 60_000)) <= Moment::now());
        assert!(!this_start().is_empty());
    }
}
