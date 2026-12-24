//! Ending the guests this node may have lost, by its deadline.
//!
//! In a thread of its own. Whatever cuts a node off can hold up its passes too:
//! storage that hangs takes the pass that looks at a file with it, and an ending
//! that asks first takes up to a minute and a half. So nothing here waits for
//! storage, the cell, systemd or a guest. What is to be ended is known from
//! memory and from the kernel, and it is killed and not asked.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use velstra_cloud_model::{ha, meta::Timestamp};

use super::returned::Returned;
use crate::{host::Vmm, lease::Lease};

/// A process that was killed and is still there after this long waits for its
/// storage.
const STUCK_AFTER: Duration = Duration::from_secs(10);

pub struct Deadline {
    node: String,
    lease: Lease,
    pub(super) returned: Arc<Returned>,
    /// The guests that were killed here and have not been seen to end.
    killed: Mutex<BTreeMap<String, Killed>>,
    /// Those that have ended, and nobody has cleaned up after them yet.
    ended: Mutex<BTreeSet<String>>,
}

struct Killed {
    at: Instant,
    said_stuck: bool,
}

/// What is over at one moment.
pub(super) struct Due<'a> {
    pub unheard: bool,
    returned: &'a Returned,
    fence_after_s: u32,
    now: Timestamp,
}

impl Due<'_> {
    /// Whether this guest is to be ended now. Only one that can run on another
    /// node: the rest are alone however long nobody hears this one.
    ///
    /// One that is still on its way here is, whatever is known about it. The
    /// source may reach this node where the cell does not, and the guest would
    /// start to run here after everybody has been told that nothing does. Ended
    /// before it has arrived, it goes on running where it is.
    pub fn includes(&self, guest: &str, is_arriving: bool) -> bool {
        let over = self.unheard
            || self
                .returned
                .is_overdue(guest, self.fence_after_s, self.now);
        over && (is_arriving || self.returned.can_run_elsewhere(guest))
    }
}

impl Deadline {
    /// From what an earlier agent of this node has left in `file`.
    pub fn open(file: Option<PathBuf>, cell: &str, node: &str) -> Self {
        let returned = Arc::new(Returned::new(file, cell, node));
        Self {
            node: node.to_string(),
            lease: Lease::new(returned.last_heard(), returned.remembered().fence_after_s),
            returned,
            killed: Mutex::default(),
            ended: Mutex::default(),
        }
    }

    pub fn lease(&self) -> Lease {
        self.lease.clone()
    }

    pub(super) fn due(&self, now: Timestamp) -> Due<'_> {
        let fence_after_s = self.lease.fence_after_s();
        Due {
            unheard: self.lease.is_over(now) && !self.may_try_again(now),
            returned: &self.returned,
            fence_after_s,
            now,
        }
    }

    /// Whether the deadline is over and this agent has only just begun.
    pub(super) fn may_try_again(&self, now: Timestamp) -> bool {
        let lease = &self.lease;
        lease.is_over(now)
            && self
                .returned
                .may_try_again(lease.fence_after_s(), lease.last_heard(), now)
    }

    /// Kill every guest here whose time is over.
    pub fn enforce(&self, vmm: &dyn Vmm) {
        let now = Timestamp::now();
        self.lease.not_later_than(now);
        self.see_who_has_ended(vmm);
        let due = self.due(now);
        if !due.unheard && !self.returned.is_in_doubt() {
            return;
        }
        let arriving = self.returned.arriving();
        let mut ended = Vec::new();
        for guest in vmm.guests_alive() {
            let is_arriving = arriving.contains(&guest);
            if due.includes(&guest, is_arriving) {
                let outcome = vmm.pull_the_plug(&guest);
                ended.push((guest, is_arriving, outcome));
            }
        }
        // Said and written down only now: that can take its time.
        for (guest, is_arriving, outcome) in ended {
            if !due.unheard && !is_arriving {
                self.returned.was_stopped(&guest);
            }
            self.say(guest, &due, outcome);
        }
    }

    fn say(&self, guest: String, due: &Due<'_>, outcome: crate::host::Result<()>) {
        let mut killed = self.killed.lock().expect("the map is never poisoned");
        let earlier = killed.get_mut(&guest);
        if let Some(earlier) = earlier {
            if earlier.at.elapsed() >= STUCK_AFTER && !earlier.said_stuck {
                earlier.said_stuck = true;
                tracing::error!(node = %self.node, instance = %guest,
                    "this guest was killed and its process is still there; it ends once its \
                     storage answers, and what it had begun to write may still arrive then");
            }
            return;
        }
        // Said loudly for every one. This is the agent taking somebody's guests
        // down, and this line is the record of why they went.
        let quiet_ms = due.now.0.saturating_sub(self.lease.last_heard().0);
        tracing::error!(
            node = %self.node,
            instance = %guest,
            quiet_s = quiet_ms / 1000,
            fence_after_s = due.fence_after_s,
            unheard = due.unheard,
            "this node has not been heard from for its fencing deadline, or could not read for as \
             long whose its guests are after it was away; the guest is killed so that it cannot \
             run twice"
        );
        if let Err(e) = outcome {
            tracing::error!(instance = %guest, error = %e, "could not kill a guest while fencing");
        }
        killed.insert(
            guest,
            Killed {
                at: Instant::now(),
                said_stuck: false,
            },
        );
    }

    /// Looked at each time and not only by the next pass: the same guest may have
    /// a new process by then.
    fn see_who_has_ended(&self, vmm: &dyn Vmm) {
        let mut killed = self.killed.lock().expect("the map is never poisoned");
        if killed.is_empty() {
            return;
        }
        let alive = vmm.guests_alive();
        let mut ended = self.ended.lock().expect("the set is never poisoned");
        killed.retain(|guest, _| {
            let is_there = alive.contains(guest);
            if !is_there {
                ended.insert(guest.clone());
            }
            is_there
        });
    }

    /// The guests that were killed here and have ended, without those that run
    /// again. Each is named once.
    pub(super) fn take_ended(&self, vmm: &dyn Vmm) -> BTreeSet<String> {
        self.see_who_has_ended(vmm);
        let mut ended = std::mem::take(&mut *self.ended.lock().expect("the set is never poisoned"));
        if !ended.is_empty() {
            let alive = vmm.guests_alive();
            ended.retain(|guest| !alive.contains(guest));
        }
        ended
    }

    /// Look now, and from then on for as long as this process lives.
    ///
    /// To be called before anything else that can hang or fail: an agent that is
    /// restarted because it finds no store ends its guests all the same.
    pub fn watch(self: &Arc<Self>, vmm: Arc<dyn Vmm>) -> std::io::Result<()> {
        self.enforce(&*vmm);
        let this = self.clone();
        std::thread::Builder::new()
            .name("deadline".into())
            .spawn(move || {
                let looks = std::panic::AssertUnwindSafe(|| {
                    loop {
                        std::thread::sleep(this.until_next_look());
                        this.enforce(&*vmm);
                    }
                });
                // Without it the agent would keep guests it has to give up.
                // Started again, it has it again.
                if std::panic::catch_unwind(looks).is_err() {
                    std::process::abort();
                }
            })?;
        Ok(())
    }

    /// Never past the deadline, so that it is not missed by the rest of a wait.
    fn until_next_look(&self) -> Duration {
        let every = ha::DEADLINE_CHECK_MS;
        let ms = match self.lease.left_ms(Timestamp::now()) {
            None | Some(0) => every,
            Some(left) => left.min(every),
        };
        Duration::from_millis(ms)
    }
}

#[cfg(test)]
mod tests {
    use velstra_cloud_model::handover::ReceiverPhase;

    use super::*;
    use crate::{
        FakeVmm,
        host::{HostState, Receiver},
    };

    const HERE: &str = "projects/p/instances/here";
    const LEFT: &str = "projects/p/instances/left";

    /// What an agent left behind that was heard `ago_s` seconds ago and has said
    /// that recovery may start the first guest and not the second.
    fn deadline(ago_s: u64) -> Deadline {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("guests.json");
        let record = serde_json::json!({
            "cell": "c", "node": "n",
            "heartbeat": Timestamp::now().0 - ago_s * 1000,
            "fence_after_s": 30,
            "guests": { HERE: true, LEFT: false },
        });
        std::fs::write(&file, record.to_string()).unwrap();
        Deadline::open(Some(file), "c", "n")
    }

    fn running() -> FakeVmm {
        let vmm = FakeVmm::new();
        for guest in [HERE, LEFT] {
            vmm.start_detached(guest);
        }
        vmm
    }

    #[test]
    fn a_guest_that_is_still_arriving_is_ended_whatever_is_known_about_it() {
        let deadline = deadline(600);
        let mut host = HostState::default();
        let receiver = Receiver {
            url: String::new(),
            phase: ReceiverPhase::Receiving,
            received_mib: 0,
        };
        host.receivers.insert(LEFT.into(), receiver);
        let vmm = running();
        deadline.enforce(&vmm);
        assert!(!vmm.is_running(HERE) && vmm.is_running(LEFT));
        deadline.returned.begin(&host, Timestamp::now());
        deadline.enforce(&vmm);
        assert!(!vmm.is_running(LEFT));
    }

    /// The node is heard, and could not read for its deadline whose they are.
    #[test]
    fn a_guest_in_doubt_is_ended_by_the_same_deadline_and_says_so() {
        for (doubted_for_s, ends) in [(20, false), (31, true)] {
            let deadline = deadline(1);
            let vmm = running();
            deadline.enforce(&vmm);
            assert!(vmm.is_running(HERE));
            let (now, returned) = (Timestamp::now(), &deadline.returned);
            returned.judge(None, now, now);
            returned.judge_unread(30, Timestamp(now.0 - 3_600_000), now);
            returned.pretend_doubted_for(Duration::from_secs(doubted_for_s));
            deadline.enforce(&vmm);
            assert_eq!(vmm.is_running(HERE), !ends);
            assert_eq!(deadline.returned.why_stopped(HERE).is_some(), ends);
            assert!(vmm.is_running(LEFT));
        }
    }

    #[test]
    fn a_guest_that_runs_again_is_neither_cleaned_up_after_nor_taken_for_the_old_one() {
        let deadline = deadline(600);
        let vmm = running();
        deadline.enforce(&vmm);
        // The thread looks once more, and the guest is started before any pass.
        deadline.enforce(&vmm);
        vmm.start_detached(HERE);
        assert!(deadline.take_ended(&vmm).is_empty());
        assert!(deadline.killed.lock().unwrap().is_empty());

        deadline.enforce(&vmm);
        assert!(!vmm.is_running(HERE));
        assert_eq!(deadline.take_ended(&vmm), [HERE.to_string()].into());
        assert!(deadline.take_ended(&vmm).is_empty());
    }
}
