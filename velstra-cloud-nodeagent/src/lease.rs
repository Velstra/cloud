//! For how long this node may act on its guests.
//!
//! From the last heartbeat the cell has taken, for as long as the node's
//! `fenceAfterS`. After that the guests may be started elsewhere, as far as this
//! node can know. Shared by everything that starts one or ends one, because the
//! step that was begun in time and comes to its end too late is one of them.

use std::sync::{
    Arc,
    atomic::{AtomicU32, AtomicU64, Ordering},
};

use velstra_cloud_model::{ha, meta::Timestamp};

#[derive(Clone, Debug, Default)]
pub struct Lease(Arc<Inner>);

#[derive(Debug, Default)]
struct Inner {
    last_heard: AtomicU64,
    fence_after_s: AtomicU32,
    /// Not over before this, for a deadline that was set just now. Until the next
    /// heartbeat.
    not_before: AtomicU64,
}

impl Lease {
    pub fn new(last_heard: Timestamp, fence_after_s: u32) -> Self {
        let lease = Self::default();
        lease.heard_at(last_heard);
        lease
            .0
            .fence_after_s
            .store(fence_after_s, Ordering::Relaxed);
        lease
    }

    /// The last heartbeat the cell has taken from this node.
    pub fn last_heard(&self) -> Timestamp {
        Timestamp(self.0.last_heard.load(Ordering::Relaxed))
    }

    pub fn heard_at(&self, at: Timestamp) {
        self.0.last_heard.store(at.0, Ordering::Relaxed);
        self.0.not_before.store(0, Ordering::Relaxed);
    }

    /// The clock was put back. Counted from the future, the deadline would be
    /// that much longer.
    pub fn not_later_than(&self, now: Timestamp) {
        self.0.last_heard.fetch_min(now.0, Ordering::Relaxed);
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
    pub fn lasts(&self, fence_after_s: u32, now: Timestamp) {
        let earlier = self.fence_after_s();
        if fence_after_s > 0 && (earlier == 0 || fence_after_s < earlier) {
            let until = now.0 + ha::START_GRACE_MS;
            self.0.not_before.store(until, Ordering::Relaxed);
        }
        self.0.fence_after_s.store(fence_after_s, Ordering::Relaxed);
    }

    fn not_before(&self) -> u64 {
        self.0.not_before.load(Ordering::Relaxed)
    }

    pub fn is_over(&self, now: Timestamp) -> bool {
        now.0 >= self.not_before()
            && ha::should_self_fence(self.fence_after_s(), self.last_heard(), now)
    }

    /// The milliseconds until it is over. `None` if it never is.
    pub fn left_ms(&self, now: Timestamp) -> Option<u64> {
        let length = u64::from(self.fence_after_s()) * 1000;
        let end = (self.last_heard().0 + length).max(self.not_before());
        (length > 0).then(|| end.saturating_sub(now.0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_lasts_from_the_last_heartbeat_for_the_deadline() {
        let lease = Lease::new(Timestamp(10_000), 30);
        assert_eq!(lease.left_ms(Timestamp(10_000)), Some(30_000));
        assert!(!lease.is_over(Timestamp(39_999)));
        assert!(lease.is_over(Timestamp(40_000)));
        assert_eq!(lease.left_ms(Timestamp(50_000)), Some(0));
        lease.clone().heard_at(Timestamp(50_000));
        assert!(!lease.is_over(Timestamp(50_000)));
        lease.not_later_than(Timestamp(20_000));
        assert!(lease.is_over(Timestamp(50_000)));
    }

    #[test]
    fn a_shorter_deadline_leaves_time_for_the_next_heartbeat() {
        for earlier in [0, 120] {
            let lease = Lease::new(Timestamp(10_000), earlier);
            lease.lasts(30, Timestamp(50_000));
            assert!(!lease.is_over(Timestamp(64_999)));
            assert_eq!(lease.left_ms(Timestamp(50_000)), Some(15_000));
            // Read again without having been heard: no more time for that.
            lease.lasts(30, Timestamp(60_000));
            assert!(lease.is_over(Timestamp(65_000)));
            lease.heard_at(Timestamp(64_000));
            assert!(!lease.is_over(Timestamp(93_999)));
            assert!(lease.is_over(Timestamp(94_000)));
        }
        let lease = Lease::new(Timestamp(10_000), 30);
        lease.lasts(60, Timestamp(70_000));
        assert!(lease.is_over(Timestamp(70_000)), "a longer one needs none");
    }

    #[test]
    fn without_a_deadline_it_has_no_end() {
        let lease = Lease::default();
        assert!(!lease.is_over(Timestamp::now()));
        assert_eq!(lease.left_ms(Timestamp::now()), None);
    }
}
