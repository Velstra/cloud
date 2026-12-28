//! Which controller process is allowed to act.
//!
//! Every controller here is level-triggered and idempotent, so two of them
//! reconciling the same object mostly write the same thing twice. "Mostly" is
//! not a guarantee anybody should build on: two schedulers can place the same
//! instance on two different nodes in the same instant, and two operation
//! pruners can both decide a record is old enough to delete. So exactly one
//! process acts, the others stand ready, and a failure of the acting one is a
//! pause rather than an outage.
//!
//! **Built on compare-and-swap, not on a lease the store grants.** The
//! [`Store`] trait deliberately exposes no leases — it is the intersection of
//! what etcd and FoundationDB both do well, and a lease is neither. What it does
//! expose is a conditional write, and that is enough: the lease is an ordinary
//! record, and every acquisition, renewal and takeover is a write conditional on
//! the revision the writer read. Two challengers racing therefore cannot both
//! win; one of the two writes is refused by the store.
//!
//! ## The clock, which is where this usually goes wrong
//!
//! The tempting design is to write "this lease expires at T" and let a
//! challenger compare T against its own clock. That makes correctness depend on
//! two machines agreeing about the time. They do not: a challenger whose clock
//! runs ahead takes over a lease that is still held, and there are two leaders.
//!
//! So no clock is ever compared with another clock here. A challenger measures
//! **how long the record has failed to change, on its own clock**: it remembers
//! the revision it last saw and when it saw it, and only when *that* has stood
//! still for a whole lease duration does it conclude the holder is gone. Every
//! process only ever measures elapsed time locally, which is the one thing a
//! clock is reliable for.
//!
//! `renewed_at` is written into the record for a person reading it with a
//! debugger. **Nothing reads it back.** It is there so a renewal is a genuinely
//! different value on a store that might otherwise collapse an identical write,
//! and the moment a decision starts depending on it this becomes the design in
//! the paragraph above.
//!
//! ## A deadline, not a hope
//!
//! The same reasoning, turned around, says when a leader must stop believing
//! it leads. A challenger starts its stopwatch no earlier than the moment a
//! renewal *reached* the store, and that is no earlier than the moment the
//! leader *sent* it. So a leader times its lease from when it sent the last
//! renewal that succeeded, not from when the answer came back — a slow answer
//! is time the challenger was already counting — and stops a margin short of
//! the full lease, for clock rates that are not quite equal and a scheduler
//! that is not quite punctual.
//!
//! That instant is a hard deadline. The campaign races every store call, and
//! the wait between renewals, against it: a get that takes eight seconds
//! followed by a put that never returns stands the leader down on time,
//! instead of whenever the store gets round to answering. A renewal that
//! succeeds only after the deadline does not count either — the lease it
//! renewed may already have been taken and handed on in between.
//!
//! [`ElectionConfig::validate`] keeps the timing honest: a lease too short
//! for the margin, or renewals too sparse to fit three into one lease, is
//! refused at startup rather than discovered as a leader that flaps.
//!
//! ## What this does not give you
//!
//! It bounds how many processes *believe* they lead. It does not fence a write
//! from a process that believed it led a moment ago — a leader can be paused
//! between reading an object and writing it, lose the lease meanwhile, and wake
//! up to complete the write. Real fencing needs a token the store itself checks
//! against, which no trait built on "get, put-if, delete, watch" can express.
//!
//! What bounds the damage instead is the rest of the design: every write is a
//! compare-and-swap on the object's own revision, so a stale leader's write
//! lands only if nothing has touched that object since it read it — and a new
//! leader that has already acted on it makes the stale write fail. The exposure
//! is one object, in the window between one leader's read and its write, and
//! only when the new leader has not yet reached the same object. Stated plainly
//! because the alternative is to imply a guarantee that is not here.

use std::{sync::Arc, time::Duration};

use serde::{Deserialize, Serialize};
// Tokio's clock rather than the standard one: identical in production, and the
// one a test can pause and advance, which is what lets the deadline tests below
// run an eight-second store stall in no time at all.
use tokio::{sync::watch, time::Instant};
use tracing::{debug, info, warn};
use velstra_cloud_model::meta::Timestamp;
use velstra_cloud_store::{Expect, Store, key_for};

/// How long a lease stands without renewal before a challenger may take it, and
/// how often the holder renews.
#[derive(Clone, Copy, Debug)]
pub struct ElectionConfig {
    /// How long an unchanged lease record is tolerated before takeover.
    ///
    /// This is the outage a leader's death costs: nothing is reconciled between
    /// its last renewal and a challenger noticing. Everything here is
    /// level-triggered, so the cost is latency and never lost work.
    pub lease: Duration,
    /// How often the holder renews, measured from when one renewal is sent to
    /// when the next is. At most a third of `lease`, because the rest is the
    /// budget for a slow store, a scheduling hiccup and a retry — spend it all
    /// and a healthy leader loses its own lease.
    pub renew: Duration,
    /// How often a follower looks again. Below `lease`, or a takeover is late by
    /// up to a whole poll.
    pub poll: Duration,
}

/// The shortest lease [`ElectionConfig::validate`] accepts. Below this the
/// margin a leader keeps for itself eats most of the lease, and an ordinary
/// slow store call is enough to make a healthy leader stand down.
pub const MIN_LEASE: Duration = Duration::from_secs(3);

/// The longest lease [`ElectionConfig::validate`] accepts. A lease is also how
/// long a dead leader pauses the cell, so anything longer is a typo — and an
/// absurd one would overflow the deadline arithmetic.
pub const MAX_LEASE: Duration = Duration::from_secs(3600);

/// The least a leader keeps back from its lease. See [`margin`].
const MIN_MARGIN: Duration = Duration::from_millis(500);

/// How far short of the full lease a leader stops believing it leads: a tenth
/// of the lease, and never less than [`MIN_MARGIN`].
///
/// This covers what "measured on two clocks" cannot promise — that a second on
/// the leader's clock is a second on the challenger's, and that a task wakes
/// when its timer says. It is deliberately not configurable: it is part of
/// the safety argument, not a tuning knob.
fn margin(lease: Duration) -> Duration {
    (lease / 10).max(MIN_MARGIN)
}

/// How long after *sending* a renewal that succeeded this process may go on
/// believing it leads. Zero for a lease too short to keep any margin, which
/// [`ElectionConfig::validate`] refuses — and which, unvalidated, fails safe:
/// a process that can never hold the lease long enough never leads.
fn budget(lease: Duration) -> Duration {
    lease.saturating_sub(margin(lease))
}

/// Why an [`ElectionConfig`] was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum InvalidElectionConfig {
    #[error("a lease of {lease:?} is outside {min:?}..={max:?}", min = MIN_LEASE, max = MAX_LEASE)]
    Lease { lease: Duration },
    #[error("renewing every {renew:?} does not fit three renewals into a {lease:?} lease")]
    Renew { renew: Duration, lease: Duration },
    #[error("polling every {poll:?} is not more often than the {lease:?} lease")]
    Poll { poll: Duration, lease: Duration },
}

impl ElectionConfig {
    /// The configuration for a lease of `lease`: renew at a third of it, poll
    /// at the default. What the controller binary's `--lease-seconds` means.
    pub fn for_lease(lease: Duration) -> Self {
        Self {
            lease,
            // Three attempts fit inside one lease, so two may fail outright and
            // a healthy leader still keeps it.
            renew: lease / 3,
            ..Self::default()
        }
    }

    /// Refuse a timing under which a healthy leader would flap, or a dead one
    /// would never be replaced.
    ///
    /// - `lease` within [`MIN_LEASE`]..=[`MAX_LEASE`];
    /// - `renew` non-zero and at most a third of `lease`;
    /// - `poll` non-zero and below `lease`.
    pub fn validate(&self) -> Result<(), InvalidElectionConfig> {
        let Self { lease, renew, poll } = *self;
        if !(MIN_LEASE..=MAX_LEASE).contains(&lease) {
            return Err(InvalidElectionConfig::Lease { lease });
        }
        if renew.is_zero() || renew.checked_mul(3).is_none_or(|three| three > lease) {
            return Err(InvalidElectionConfig::Renew { renew, lease });
        }
        if poll.is_zero() || poll >= lease {
            return Err(InvalidElectionConfig::Poll { poll, lease });
        }
        Ok(())
    }
}

impl Default for ElectionConfig {
    fn default() -> Self {
        Self {
            // 15/5 is three renewal attempts inside one lease: two may fail
            // outright and the leader still keeps it.
            lease: Duration::from_secs(15),
            renew: Duration::from_secs(5),
            poll: Duration::from_secs(2),
        }
    }
}

/// The stored record. Small on purpose — everything a decision needs is the
/// holder and the revision the store attaches.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Lease {
    holder: String,
    /// Diagnostic only. See the module note: reading this back would reintroduce
    /// the cross-machine clock comparison the design exists to avoid.
    renewed_at: Timestamp,
}

fn lease_key(cell: &str) -> String {
    // One lease for the process, not one per controller. They share a store and
    // partition their work by resource kind, so a split where one process leads
    // the scheduler and another leads the volumes buys nothing and doubles the
    // number of ways to be half-elected.
    key_for(cell, "leases", "controller")
}

/// Campaign for leadership until `shutdown`, publishing whether this process
/// currently leads.
///
/// `name` is for whoever reads the record. The holder is that and something random, so
/// two processes that are called the same are still two, and a process that is started
/// again is another one than before: it waits until the lease of one that did not give
/// it back has run out.
///
/// The receiver starts `false`: a process that cannot reach the store has not
/// won, and starting optimistically is how a partitioned process acts for as
/// long as it takes to find out otherwise.
pub fn elect(
    store: Arc<dyn Store>,
    cell: &str,
    name: &str,
    config: ElectionConfig,
    shutdown: watch::Receiver<bool>,
) -> (watch::Receiver<bool>, tokio::task::JoinHandle<()>) {
    let (tx, rx) = watch::channel(false);
    let key = lease_key(cell);
    let me = format!("{name}/{}", uuid::Uuid::new_v4());
    let handle = tokio::spawn(async move {
        campaign(store, key, me, config, tx, shutdown).await;
    });
    (rx, handle)
}

async fn campaign(
    store: Arc<dyn Store>,
    key: String,
    me: String,
    config: ElectionConfig,
    leading: watch::Sender<bool>,
    mut shutdown: watch::Receiver<bool>,
) {
    // What this process last observed about somebody else's lease: the revision,
    // and when it first saw that revision — on this machine's clock, never
    // anybody else's.
    let mut seen: Option<(velstra_cloud_model::meta::Revision, Instant)> = None;
    // While leading: the instant this process stops believing it does, unless
    // a renewal sent before then succeeds first. Timed from when the last
    // successful renewal was *sent*, and acted on by a timer of its own rather
    // than whenever a store call happens to return — see the module note.
    let mut held_until: Option<Instant> = None;

    loop {
        if *shutdown.borrow() {
            break;
        }
        let am_leader = *leading.borrow();
        let sent_at = Instant::now();
        // `held_until` is only set while leading, so a follower's step is not
        // raced against anything: it has no lease to lose.
        let outcome = tokio::select! {
            biased;
            () = expiry(held_until) => None,
            outcome = step(&store, &key, &me, config, am_leader, &mut seen) => Some(outcome),
        };
        let wake = match outcome {
            None => {
                // The step is dropped here, mid-call. Whatever it was doing may
                // still land in the store; the next pass reads what did.
                warn!("the lease ran out while renewing it; standing down");
                stand_down(&leading, &mut held_until);
                Instant::now() + config.poll
            }
            Some(Outcome::Leading) => {
                let until = sent_at + budget(config.lease);
                if Instant::now() >= until {
                    // The store said yes, but only after the lease this renewal
                    // was meant to extend could already have been taken over
                    // and renewed by somebody else. Believing it would be the
                    // second leader; ask again instead.
                    warn!("the lease was renewed too late to rely on; not acting on it");
                    stand_down(&leading, &mut held_until);
                    Instant::now() + config.poll
                } else {
                    held_until = Some(until);
                    if !am_leader {
                        info!(holder = %me, "elected: this process now acts for the cell");
                        let _ = leading.send(true);
                    }
                    // From when this renewal was sent, so a slow store eats into
                    // the wait and not into the lease.
                    sent_at + config.renew
                }
            }
            Some(Outcome::Following { holder }) => {
                held_until = None;
                if am_leader {
                    info!(%holder, "lost the lease; standing down");
                    let _ = leading.send(false);
                }
                Instant::now() + config.poll
            }
            Some(Outcome::Unreachable(error)) => {
                warn!(%error, "cannot reach the store to renew the lease");
                // A leader that has not renewed in time must assume a
                // challenger has taken over, whether or not it can see that
                // happen. Standing down is what keeps a partition from
                // producing two leaders. If there is time left, the deadline
                // below still stands it down when it runs out.
                if am_leader && held_until.is_none_or(|until| Instant::now() >= until) {
                    warn!("could not renew within the lease; standing down");
                    stand_down(&leading, &mut held_until);
                }
                Instant::now() + config.poll
            }
        };

        tokio::select! {
            biased;
            () = expiry(held_until) => {
                warn!("could not renew within the lease; standing down");
                stand_down(&leading, &mut held_until);
            }
            _ = tokio::time::sleep_until(wake) => {}
            _ = shutdown.changed() => {}
        }
    }

    // Release on the way out, so a planned restart is a pause of one poll rather
    // than of a whole lease. Best effort: if this fails the lease simply expires,
    // which is the path an unplanned death takes anyway.
    if *leading.borrow() {
        let _ = leading.send(false);
        if let Ok(Some(entry)) = store.get(&key).await
            && let Ok(lease) = serde_json::from_slice::<Lease>(&entry.value)
            && lease.holder == me
        {
            let _ = store.delete(&key, Expect::Revision(entry.revision)).await;
            info!(holder = %me, "released the lease on the way out");
        }
    }
}

/// Resolves at `deadline`, and never if there is none.
async fn expiry(deadline: Option<Instant>) {
    match deadline {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

/// Stop believing this process leads, and say so if it did.
fn stand_down(leading: &watch::Sender<bool>, held_until: &mut Option<Instant>) {
    *held_until = None;
    if *leading.borrow() {
        let _ = leading.send(false);
    }
}

enum Outcome {
    Leading,
    Following { holder: String },
    Unreachable(velstra_cloud_store::StoreError),
}

/// One pass of the campaign.
async fn step(
    store: &Arc<dyn Store>,
    key: &str,
    me: &str,
    config: ElectionConfig,
    am_leader: bool,
    seen: &mut Option<(velstra_cloud_model::meta::Revision, Instant)>,
) -> Outcome {
    let current = match store.get(key).await {
        Ok(v) => v,
        Err(e) => return Outcome::Unreachable(e),
    };
    let record = Lease {
        holder: me.to_string(),
        renewed_at: Timestamp::now(),
    };
    let bytes = serde_json::to_vec(&record).expect("a lease always serialises");

    let Some(entry) = current else {
        // Nobody holds it. `Absent` is what makes a race between two empty-store
        // starters have exactly one winner.
        return match store.put(key, bytes, Expect::Absent).await {
            Ok(_) => {
                *seen = None;
                Outcome::Leading
            }
            Err(velstra_cloud_store::StoreError::Exists { .. }) => {
                debug!("another process created the lease first");
                Outcome::Following {
                    holder: "another process".into(),
                }
            }
            Err(e) => Outcome::Unreachable(e),
        };
    };

    let held_by = serde_json::from_slice::<Lease>(&entry.value)
        .map(|l| l.holder)
        // A record this version cannot read is not a reason to seize the lease:
        // it is far more likely a newer peer wrote it than that it is corrupt.
        .unwrap_or_else(|_| "an unreadable holder".into());

    if held_by == me {
        // Renew, conditional on the revision just read: if somebody took the
        // lease between the read and this write, the store refuses and this
        // process learns it is no longer the leader instead of asserting it.
        return match store
            .put(key, bytes, Expect::Revision(entry.revision))
            .await
        {
            Ok(_) => Outcome::Leading,
            Err(velstra_cloud_store::StoreError::Conflict { .. }) => Outcome::Following {
                holder: "another process".into(),
            },
            Err(e) => Outcome::Unreachable(e),
        };
    }

    // Somebody else holds it. Time how long *this* record has stood still, on
    // this machine's clock — never comparing against the holder's.
    let now = Instant::now();
    match seen {
        Some((revision, first_seen)) if *revision == entry.revision => {
            if now.duration_since(*first_seen) < config.lease {
                return Outcome::Following { holder: held_by };
            }
            // Unchanged for a whole lease: presume the holder is gone and
            // challenge, conditional on that same revision so a second
            // challenger cannot also win.
            match store
                .put(key, bytes, Expect::Revision(entry.revision))
                .await
            {
                Ok(_) => {
                    *seen = None;
                    info!(previous = %held_by, "took over a lease that stopped being renewed");
                    Outcome::Leading
                }
                Err(velstra_cloud_store::StoreError::Conflict { .. }) => {
                    // Somebody renewed or took it first; start timing again.
                    *seen = Some((entry.revision, now));
                    Outcome::Following { holder: held_by }
                }
                Err(e) => Outcome::Unreachable(e),
            }
        }
        _ => {
            // First sight, or it changed: the holder is alive as of now.
            if am_leader {
                debug!(%held_by, "another process holds the lease");
            }
            *seen = Some((entry.revision, now));
            Outcome::Following { holder: held_by }
        }
    }
}

#[cfg(test)]
mod tests {
    use velstra_cloud_store::MemoryStore;

    use super::*;

    const CELL: &str = "cell-1";

    fn fast() -> ElectionConfig {
        // The shortest lease `validate` accepts, in the ratio the real config
        // uses. Every test that waits runs on tokio's paused clock, so a lease
        // of seconds costs no real time and the timing is exact.
        ElectionConfig {
            lease: Duration::from_secs(3),
            renew: Duration::from_secs(1),
            poll: Duration::from_millis(400),
        }
    }

    /// Whether `rx` reads `want` before `deadline`, on the (paused) tokio clock.
    async fn reads_by(rx: &mut watch::Receiver<bool>, want: bool, deadline: Instant) -> bool {
        // `is_ok_and` consumes the borrow `wait_for` hands back. Holding it
        // would hold the channel's lock, and the campaign's next `send` would
        // then wait for this test forever.
        tokio::time::timeout_at(deadline, rx.wait_for(|leads| *leads == want))
            .await
            .is_ok_and(|read| read.is_ok())
    }

    async fn leader_of(store: &Arc<dyn Store>) -> Option<String> {
        let entry = store.get(&lease_key(CELL)).await.unwrap()?;
        serde_json::from_slice::<Lease>(&entry.value)
            .ok()
            .map(|l| l.holder)
    }

    /// The name a person reads in a holder.
    fn name_in(holder: &str) -> &str {
        holder.split('/').next().unwrap()
    }

    /// A store that lets somebody else win the race between this candidate's
    /// read and its write.
    ///
    /// The interleaving that matters cannot be produced by running two
    /// candidates and hoping: `join!` polls them on one task and the memory
    /// store's operations do not yield, so the first `step` finishes before the
    /// second begins and there is no race to observe. This forces it — the
    /// lease is empty when the candidate looks, and taken by the time it writes,
    /// which is exactly the window `Expect::Absent` exists to close.
    struct RaceLost {
        inner: Arc<MemoryStore>,
        key: String,
    }

    #[async_trait::async_trait]
    impl Store for RaceLost {
        async fn get(
            &self,
            key: &str,
        ) -> std::result::Result<Option<velstra_cloud_store::Entry>, velstra_cloud_store::StoreError>
        {
            let out = self.inner.get(key).await?;
            if out.is_none() && key == self.key {
                // Another process takes the lease, after this caller has already
                // seen an empty one.
                let record = serde_json::to_vec(&Lease {
                    holder: "somebody-else".into(),
                    renewed_at: Timestamp::now(),
                })
                .unwrap();
                self.inner.put(key, record, Expect::Absent).await?;
            }
            Ok(out)
        }
        async fn list(
            &self,
            prefix: &str,
        ) -> std::result::Result<Vec<velstra_cloud_store::Entry>, velstra_cloud_store::StoreError>
        {
            self.inner.list(prefix).await
        }
        async fn list_at(
            &self,
            prefix: &str,
        ) -> std::result::Result<
            (
                Vec<velstra_cloud_store::Entry>,
                velstra_cloud_model::meta::Revision,
            ),
            velstra_cloud_store::StoreError,
        > {
            self.inner.list_at(prefix).await
        }
        async fn list_page(
            &self,
            prefix: &str,
            after: Option<&str>,
            limit: usize,
        ) -> std::result::Result<velstra_cloud_store::Page, velstra_cloud_store::StoreError>
        {
            self.inner.list_page(prefix, after, limit).await
        }
        async fn put(
            &self,
            key: &str,
            value: Vec<u8>,
            expect: Expect,
        ) -> std::result::Result<velstra_cloud_model::meta::Revision, velstra_cloud_store::StoreError>
        {
            self.inner.put(key, value, expect).await
        }
        async fn delete(
            &self,
            key: &str,
            expect: Expect,
        ) -> std::result::Result<velstra_cloud_model::meta::Revision, velstra_cloud_store::StoreError>
        {
            self.inner.delete(key, expect).await
        }
        fn watch(
            &self,
            prefix: &str,
            from: Option<velstra_cloud_model::meta::Revision>,
        ) -> tokio::sync::mpsc::Receiver<velstra_cloud_store::Event> {
            self.inner.watch(prefix, from)
        }
        async fn revision(
            &self,
        ) -> std::result::Result<velstra_cloud_model::meta::Revision, velstra_cloud_store::StoreError>
        {
            self.inner.revision().await
        }
    }

    /// A candidate that loses the race between reading an empty lease and
    /// claiming it does not end up believing it leads.
    ///
    /// This is the acquisition half of the invariant, and it is the half a
    /// convergence test cannot see: with an unconditional write both starters
    /// take the lease, then the next pass settles on whichever name survived and
    /// the loser stands down — so sampling afterwards reports one leader either
    /// way. Verified by mutation: replacing `Expect::Absent` with `Expect::Any`
    /// leaves every other test in this module passing and fails this one.
    #[tokio::test]
    async fn a_candidate_that_loses_the_acquisition_race_does_not_lead() {
        let key = lease_key(CELL);
        let store: Arc<dyn Store> = Arc::new(RaceLost {
            inner: Arc::new(MemoryStore::new()),
            key: key.clone(),
        });
        let mut seen = None;

        let outcome = step(&store, &key, "a", fast(), false, &mut seen).await;

        assert!(
            matches!(outcome, Outcome::Following { .. }),
            "a candidate that lost the race still believes it leads"
        );
        assert_eq!(
            leader_of(&store).await.as_deref(),
            Some("somebody-else"),
            "the loser overwrote the winner's lease"
        );
    }

    /// Two candidates against one store: exactly one leads, and the other says
    /// so rather than assuming.
    #[tokio::test(start_paused = true)]
    async fn only_one_of_two_candidates_leads() {
        let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let (_stop, shutdown) = watch::channel(false);

        let (a, _ha) = elect(store.clone(), CELL, "a", fast(), shutdown.clone());
        let (b, _hb) = elect(store.clone(), CELL, "b", fast(), shutdown.clone());

        // Long enough for both to have tried several times, and for the leader
        // to have renewed across more than one lease.
        tokio::time::sleep(fast().lease * 2).await;

        let (leads_a, leads_b) = (*a.borrow(), *b.borrow());
        assert!(
            leads_a ^ leads_b,
            "expected exactly one leader, got a={leads_a} b={leads_b}"
        );
        // And the store agrees with whichever one thinks it leads.
        let holder = leader_of(&store).await.expect("a lease was written");
        assert_eq!(
            name_in(&holder) == "a",
            leads_a,
            "the record names a different process"
        );
    }

    /// Two machines may have the same host name.
    #[tokio::test(start_paused = true)]
    async fn only_one_of_two_candidates_with_the_same_name_leads() {
        let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let (_stop, shutdown) = watch::channel(false);
        let (one, _h1) = elect(store.clone(), CELL, "host", fast(), shutdown.clone());
        let (two, _h2) = elect(store.clone(), CELL, "host", fast(), shutdown.clone());

        for _ in 0..8 {
            tokio::time::sleep(fast().renew).await;
            let (one, two) = (*one.borrow(), *two.borrow());
            assert!(one ^ two, "one={one} two={two}");
        }
        let holder = leader_of(&store).await.expect("a lease was written");
        assert_eq!(name_in(&holder), "host", "{holder}");
    }

    /// A leader that stops renewing is replaced, and not before the lease is up.
    ///
    /// The two halves are one test on purpose: a takeover that is merely *fast*
    /// is the bug, not the feature — it means a healthy leader can be displaced.
    #[tokio::test(start_paused = true)]
    async fn a_silent_leader_is_replaced_only_after_the_lease_stands_still() {
        let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let config = fast();

        // "a" wins, then stops campaigning entirely — a process that died
        // without releasing anything.
        let (stop_a, shutdown_a) = watch::channel(false);
        let (a, ha) = elect(store.clone(), CELL, "a", config, shutdown_a);
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert!(
            *a.borrow(),
            "the first candidate did not take an empty lease"
        );
        // Abort rather than shut down: shutting down releases the lease, which
        // is the graceful path. This is the ungraceful one.
        drop(stop_a);
        ha.abort();
        let died_at = Instant::now();

        let (_stop_b, shutdown_b) = watch::channel(false);
        let (mut b, _hb) = elect(store.clone(), CELL, "b", config, shutdown_b);

        // Before the lease has stood still long enough, "b" must NOT have taken
        // it: a lease that can be seized early is not a lease.
        tokio::time::sleep(config.lease / 2).await;
        assert!(
            !*b.borrow(),
            "a challenger seized the lease after {:?}, less than the {:?} lease",
            died_at.elapsed(),
            config.lease
        );

        // And after it has, "b" takes over without anybody intervening.
        assert!(
            reads_by(&mut b, true, died_at + config.lease * 2).await,
            "the lease was never taken over"
        );
        assert!(
            died_at.elapsed() >= config.lease,
            "the takeover happened before the lease could have expired"
        );
        let holder = leader_of(&store).await.expect("a lease was written");
        assert_eq!(name_in(&holder), "b");
    }

    /// A leader that shuts down gracefully hands the lease back, so a restart
    /// costs one poll instead of a whole lease.
    #[tokio::test(start_paused = true)]
    async fn a_graceful_shutdown_releases_the_lease() {
        let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let (stop, shutdown) = watch::channel(false);
        let (a, handle) = elect(store.clone(), CELL, "a", fast(), shutdown);
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert!(*a.borrow());

        stop.send(true).unwrap();
        handle.await.unwrap();

        assert_eq!(
            leader_of(&store).await,
            None,
            "a process that stopped on purpose left its lease behind"
        );
    }

    /// Losing the lease to somebody else stands this process down rather than
    /// letting it go on believing it leads.
    #[tokio::test(start_paused = true)]
    async fn a_leader_whose_lease_was_taken_stands_down() {
        let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let config = fast();
        let (_stop, shutdown) = watch::channel(false);
        let (mut a, _h) = elect(store.clone(), CELL, "a", config, shutdown);
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert!(*a.borrow());

        // Somebody else writes the record — the shape a takeover has.
        let entry = store.get(&lease_key(CELL)).await.unwrap().unwrap();
        let usurper = serde_json::to_vec(&Lease {
            holder: "b".into(),
            renewed_at: Timestamp::now(),
        })
        .unwrap();
        store
            .put(&lease_key(CELL), usurper, Expect::Revision(entry.revision))
            .await
            .unwrap();

        // It finds out at its next renewal.
        assert!(
            reads_by(&mut a, false, Instant::now() + config.renew * 2).await,
            "the old leader still believes it leads after its lease was taken"
        );
    }

    /// What a [`Slow`] store does to a call before passing it on.
    #[derive(Clone, Copy, Debug)]
    enum Delay {
        /// Straight through.
        None,
        /// Pass it on after this long.
        For(Duration),
        /// Never answer: a call stuck on a connection nobody is reading.
        Forever,
        /// Answer at once, with an error.
        Fail,
    }

    impl Delay {
        async fn apply(self) -> velstra_cloud_store::Result<()> {
            match self {
                Delay::None => Ok(()),
                Delay::For(delay) => {
                    tokio::time::sleep(delay).await;
                    Ok(())
                }
                Delay::Forever => std::future::pending::<velstra_cloud_store::Result<()>>().await,
                Delay::Fail => Err(velstra_cloud_store::StoreError::Backend(
                    "injected store failure".into(),
                )),
            }
        }
    }

    /// A store whose gets and puts can each be slowed, stalled or failed,
    /// independently, while a campaign is running against it.
    ///
    /// The delay is read when a call starts, so changing it affects the next
    /// call and not one already in flight. The delay happens *before* the call
    /// reaches the real store: a put dropped while it waits never lands, and a
    /// put that waits and then proceeds lands late — the acknowledgement and
    /// the write arrive together, which is the worst case for the leader.
    struct Slow {
        inner: Arc<MemoryStore>,
        get: std::sync::Mutex<Delay>,
        put: std::sync::Mutex<Delay>,
    }

    impl Slow {
        fn new(inner: Arc<MemoryStore>) -> Arc<Self> {
            Arc::new(Self {
                inner,
                get: std::sync::Mutex::new(Delay::None),
                put: std::sync::Mutex::new(Delay::None),
            })
        }

        fn set(&self, get: Delay, put: Delay) {
            *self.get.lock().unwrap() = get;
            *self.put.lock().unwrap() = put;
        }
    }

    #[async_trait::async_trait]
    impl Store for Slow {
        async fn get(
            &self,
            key: &str,
        ) -> velstra_cloud_store::Result<Option<velstra_cloud_store::Entry>> {
            let delay = *self.get.lock().unwrap();
            delay.apply().await?;
            self.inner.get(key).await
        }
        async fn list(
            &self,
            prefix: &str,
        ) -> velstra_cloud_store::Result<Vec<velstra_cloud_store::Entry>> {
            self.inner.list(prefix).await
        }
        async fn list_at(
            &self,
            prefix: &str,
        ) -> velstra_cloud_store::Result<(
            Vec<velstra_cloud_store::Entry>,
            velstra_cloud_model::meta::Revision,
        )> {
            self.inner.list_at(prefix).await
        }
        async fn list_page(
            &self,
            prefix: &str,
            after: Option<&str>,
            limit: usize,
        ) -> velstra_cloud_store::Result<velstra_cloud_store::Page> {
            self.inner.list_page(prefix, after, limit).await
        }
        async fn put(
            &self,
            key: &str,
            value: Vec<u8>,
            expect: Expect,
        ) -> velstra_cloud_store::Result<velstra_cloud_model::meta::Revision> {
            let delay = *self.put.lock().unwrap();
            delay.apply().await?;
            self.inner.put(key, value, expect).await
        }
        async fn delete(
            &self,
            key: &str,
            expect: Expect,
        ) -> velstra_cloud_store::Result<velstra_cloud_model::meta::Revision> {
            self.inner.delete(key, expect).await
        }
        fn watch(
            &self,
            prefix: &str,
            from: Option<velstra_cloud_model::meta::Revision>,
        ) -> tokio::sync::mpsc::Receiver<velstra_cloud_store::Event> {
            self.inner.watch(prefix, from)
        }
        async fn revision(
            &self,
        ) -> velstra_cloud_store::Result<velstra_cloud_model::meta::Revision> {
            self.inner.revision().await
        }
    }

    /// The scenario of the hard-deadline finding, at production timing: a
    /// renewal whose get takes eight seconds and whose put then never returns.
    /// The leader stands down by its deadline — before a challenger, timing
    /// the unchanged record on its own clock, can take the lease over.
    ///
    /// Without the deadline, the leader noticed nothing until a store call
    /// returned, and a stalled put never does: it went on believing it led
    /// after "b" had taken over. Fails then on the first assertion.
    #[tokio::test(start_paused = true)]
    async fn a_leader_whose_renewal_stalls_stands_down_before_a_takeover() {
        let config = ElectionConfig::default();
        let inner = Arc::new(MemoryStore::new());
        let plain: Arc<dyn Store> = inner.clone();
        let slow = Slow::new(inner);
        let (_stop, shutdown) = watch::channel(false);

        let t0 = Instant::now();
        let (mut a, _ha) = elect(slow.clone(), CELL, "a", config, shutdown.clone());
        assert!(
            reads_by(&mut a, true, t0 + config.renew).await,
            "the first candidate did not take an empty lease"
        );
        // Every call from here on: a slow get, then a put that never returns.
        slow.set(Delay::For(Duration::from_secs(8)), Delay::Forever);

        // A challenger on the same store, starting its stopwatch on the record
        // "a" has just written.
        let (mut b, _hb) = elect(plain.clone(), CELL, "b", config, shutdown.clone());

        // "a" last renewed successfully with a write sent no earlier than t0,
        // so nobody can take over before t0 + lease — and "a" must be gone by
        // then.
        assert!(
            reads_by(&mut a, false, t0 + config.lease).await,
            "the leader still believed it led when its lease could be taken over"
        );
        assert!(
            reads_by(&mut b, true, t0 + config.lease * 2).await,
            "the challenger never took over the stalled leader's lease"
        );
        assert!(!*a.borrow(), "two processes believe they lead");
        let holder = leader_of(&plain).await.expect("a lease was written");
        assert_eq!(name_in(&holder), "b");
    }

    /// A leader whose every store call fails stands down with its margin to
    /// spare, not at the very instant a challenger may take over.
    ///
    /// Without the deadline this happened at the first failed poll at or past
    /// a whole lease after the last renewal *completed* — in the same instant
    /// the challenger's stopwatch runs out, or later.
    #[tokio::test(start_paused = true)]
    async fn a_leader_whose_store_fails_stands_down_inside_the_lease() {
        let config = ElectionConfig::default();
        let slow = Slow::new(Arc::new(MemoryStore::new()));
        let (_stop, shutdown) = watch::channel(false);

        let t0 = Instant::now();
        let (mut a, _ha) = elect(slow.clone(), CELL, "a", config, shutdown);
        assert!(reads_by(&mut a, true, t0 + config.renew).await);
        slow.set(Delay::Fail, Delay::Fail);

        assert!(
            reads_by(&mut a, false, t0 + config.lease - MIN_MARGIN).await,
            "a leader that could not renew kept believing it led into its margin"
        );
    }

    /// A lease the store acknowledges only after its deadline is not believed.
    ///
    /// Here every write lands — the record does name "a" — but each only after
    /// the lease it was meant to extend could have been taken over in between.
    /// A process that believed those acknowledgements would lead on the
    /// strength of a lease that may already belong to somebody else.
    #[tokio::test(start_paused = true)]
    async fn a_lease_acknowledged_after_its_deadline_is_not_believed() {
        let config = ElectionConfig::default();
        let inner = Arc::new(MemoryStore::new());
        let plain: Arc<dyn Store> = inner.clone();
        let slow = Slow::new(inner);
        slow.set(
            Delay::None,
            Delay::For(config.lease + Duration::from_secs(1)),
        );
        let (_stop, shutdown) = watch::channel(false);

        let (mut a, _ha) = elect(slow.clone(), CELL, "a", config, shutdown);

        assert!(
            !reads_by(&mut a, true, Instant::now() + config.lease * 4).await,
            "a process led on a lease acknowledged after its deadline"
        );
        assert_eq!(
            leader_of(&plain).await.as_deref().map(name_in),
            Some("a"),
            "the late writes never landed, so this proved nothing"
        );

        // And it is not wedged: once the store answers in time, it leads.
        slow.set(Delay::None, Delay::None);
        assert!(
            reads_by(&mut a, true, Instant::now() + config.lease * 2).await,
            "a process whose store recovered never led"
        );
    }

    /// The other side of the deadline: a store that is slow but answers keeps
    /// a healthy leader in office. Two seconds per call is far slower than a
    /// healthy etcd, and five minutes is sixty renewals.
    #[tokio::test(start_paused = true)]
    async fn a_slow_but_answering_store_does_not_unseat_a_healthy_leader() {
        let config = ElectionConfig::default();
        let slow = Slow::new(Arc::new(MemoryStore::new()));
        slow.set(
            Delay::For(Duration::from_secs(2)),
            Delay::For(Duration::from_secs(2)),
        );
        let (_stop, shutdown) = watch::channel(false);

        let (mut a, _ha) = elect(slow.clone(), CELL, "a", config, shutdown);
        assert!(reads_by(&mut a, true, Instant::now() + config.lease).await);

        assert!(
            !reads_by(&mut a, false, Instant::now() + Duration::from_secs(300)).await,
            "a healthy leader on a slow store stood down"
        );
    }

    /// A timing under which a healthy leader would flap, or a dead one would
    /// never be replaced, is refused — and every `--lease-seconds` the binary
    /// accepts produces one that is not.
    #[test]
    fn validate_refuses_a_timing_that_would_flap_or_never_hand_over() {
        assert_eq!(ElectionConfig::default().validate(), Ok(()));
        assert_eq!(fast().validate(), Ok(()));
        for seconds in MIN_LEASE.as_secs()..=MAX_LEASE.as_secs() {
            let config = ElectionConfig::for_lease(Duration::from_secs(seconds));
            assert_eq!(config.validate(), Ok(()), "--lease-seconds {seconds}");
            assert!(
                budget(config.lease) > config.renew,
                "--lease-seconds {seconds} leaves no room for a renewal"
            );
        }

        for seconds in [0, 1, 2, MAX_LEASE.as_secs() + 1] {
            assert!(
                matches!(
                    ElectionConfig::for_lease(Duration::from_secs(seconds)).validate(),
                    Err(InvalidElectionConfig::Lease { .. })
                ),
                "a lease of {seconds}s was accepted"
            );
        }
        for renew in [Duration::ZERO, Duration::from_secs(6)] {
            let config = ElectionConfig {
                renew,
                ..ElectionConfig::default()
            };
            assert!(
                matches!(config.validate(), Err(InvalidElectionConfig::Renew { .. })),
                "renewing every {renew:?} in a 15 s lease was accepted"
            );
        }
        for poll in [Duration::ZERO, Duration::from_secs(15)] {
            let config = ElectionConfig {
                poll,
                ..ElectionConfig::default()
            };
            assert!(
                matches!(config.validate(), Err(InvalidElectionConfig::Poll { .. })),
                "polling every {poll:?} in a 15 s lease was accepted"
            );
        }
    }
}
