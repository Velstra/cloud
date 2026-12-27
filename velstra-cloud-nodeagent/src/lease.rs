//! For how long this node may act on its guests.
//!
//! From the last heartbeat the cell has taken, for as long as the node's
//! `fenceAfterS`. After that the guests may be started elsewhere, as far as this
//! node can know. Shared by everything that starts one or ends one, because the
//! step that was begun in time and comes to its end too late is one of them.
//!
//! Counted by the clock nobody sets, from just before that heartbeat was sent. So
//! it is over at the same moment or earlier than for the cell, which counts from
//! the time of day in the heartbeat.

use std::sync::{
    Arc,
    atomic::{AtomicI64, AtomicU32, Ordering},
};

use velstra_cloud_model::ha;

use crate::clock::Moment;

#[derive(Clone, Debug, Default)]
pub struct Lease(Arc<Inner>);

#[derive(Debug, Default)]
struct Inner {
    last_heard: AtomicI64,
    fence_after_s: AtomicU32,
    /// Not over before this, for a deadline that was set just now. Until the next
    /// heartbeat.
    not_before: AtomicI64,
}

impl Lease {
    pub fn new(last_heard: Moment, fence_after_s: u32) -> Self {
        let lease = Self::default();
        lease.heard_at(last_heard);
        lease
            .0
            .fence_after_s
            .store(fence_after_s, Ordering::Relaxed);
        lease
    }

    /// When the last heartbeat was sent that the cell has taken from this node.
    pub fn last_heard(&self) -> Moment {
        Moment(self.0.last_heard.load(Ordering::Relaxed))
    }

    pub fn heard_at(&self, at: Moment) {
        self.0.last_heard.store(at.0, Ordering::Relaxed);
        self.0.not_before.store(i64::MIN, Ordering::Relaxed);
    }

    /// How long ago that was, in milliseconds.
    pub fn quiet_ms(&self, now: Moment) -> u64 {
        now.since(self.last_heard())
    }

    /// This node's deadline, as last read from its own object. The moment it
    /// matters is the moment nothing can be read. 0 is none.
    pub fn fence_after_s(&self) -> u32 {
        self.0.fence_after_s.load(Ordering::Relaxed)
    }

    /// Read `now` from this node's object. The heartbeats came as the earlier
    /// deadline asked for them, so by a shorter one the last can be too old
    /// already, on a node that nothing is wrong with. It gets the time to send
    /// the next.
    pub fn lasts(&self, fence_after_s: u32, now: Moment) {
        let earlier = self.fence_after_s();
        if fence_after_s > 0 && (earlier == 0 || fence_after_s < earlier) {
            let until = now.later_by(ha::START_GRACE_MS);
            self.0.not_before.store(until.0, Ordering::Relaxed);
        }
        self.0.fence_after_s.store(fence_after_s, Ordering::Relaxed);
    }

    fn not_before(&self) -> Moment {
        Moment(self.0.not_before.load(Ordering::Relaxed))
    }

    pub fn is_over(&self, now: Moment) -> bool {
        now >= self.not_before() && ha::should_self_fence(self.fence_after_s(), self.quiet_ms(now))
    }

    /// The milliseconds until it is over. `None` if it never is.
    pub fn left_ms(&self, now: Moment) -> Option<u64> {
        let length = u64::from(self.fence_after_s()) * 1000;
        let end = self.last_heard().later_by(length).max(self.not_before());
        (length > 0).then(|| end.since(now))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_lasts_from_the_last_heartbeat_for_the_deadline() {
        let lease = Lease::new(Moment(10_000), 30);
        assert_eq!(lease.left_ms(Moment(10_000)), Some(30_000));
        assert!(!lease.is_over(Moment(39_999)));
        assert!(lease.is_over(Moment(40_000)));
        assert_eq!(lease.left_ms(Moment(50_000)), Some(0));
        lease.clone().heard_at(Moment(50_000));
        assert!(!lease.is_over(Moment(50_000)));
    }

    #[test]
    fn a_shorter_deadline_leaves_time_for_the_next_heartbeat() {
        for earlier in [0, 120] {
            let lease = Lease::new(Moment(10_000), earlier);
            lease.lasts(30, Moment(50_000));
            assert!(!lease.is_over(Moment(64_999)));
            assert_eq!(lease.left_ms(Moment(50_000)), Some(15_000));
            // Read again without having been heard: no more time for that.
            lease.lasts(30, Moment(60_000));
            assert!(lease.is_over(Moment(65_000)));
            lease.heard_at(Moment(64_000));
            assert!(!lease.is_over(Moment(93_999)));
            assert!(lease.is_over(Moment(94_000)));
        }
        let lease = Lease::new(Moment(10_000), 30);
        lease.lasts(60, Moment(70_000));
        assert!(lease.is_over(Moment(70_000)), "a longer one needs none");
    }

    #[test]
    fn without_a_deadline_it_has_no_end() {
        let lease = Lease::default();
        assert!(!lease.is_over(Moment::now()));
        assert_eq!(lease.left_ms(Moment::now()), None);
    }
}
