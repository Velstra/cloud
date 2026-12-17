//! The API's housekeeping: reaping rows nobody will read again, compacting the
//! store's history, and backing the store up.
//!
//! Two tasks, not one. The sweeps and the compaction are what keep the store
//! able to take writes; the backup is a long stream to a file that can stall
//! on a connection that looks alive. They used to share a loop, so one stuck
//! backup stopped every sweep and every compaction after it, and a store that
//! is never compacted fills its quota and refuses writes. Now a backup can
//! stall, time out or fail without the other task noticing.

use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use tokio::{task::JoinHandle, time::MissedTickBehavior};
use velstra_cloud_model::meta::{Revision, Timestamp};
use velstra_cloud_store::snapshot::{DEADLINES, PARTIAL_SUFFIX, SNAPSHOT_SUFFIX};

use super::Api;

/// How often the background reaper deletes expired sessions.
///
/// An hour: a session lives eight (see
/// [`velstra_cloud_model::identity::SESSION_LIFETIME_MS`]), so this is well
/// inside the lifetime and an expired record lingers at most one interval past
/// the moment it stopped being accepted. Longer would let dead rows accumulate
/// between sweeps; shorter would list the collection more often to reclaim
/// almost nothing. The bound this protects against is slow growth, not a leak
/// that matters within the hour.
const SESSION_SWEEP_INTERVAL: Duration = Duration::from_secs(60 * 60);

/// How often the store is backed up: hourly, which with
/// [`KEEP_STORE_SNAPSHOTS`] is a day of history.
const STORE_BACKUP_INTERVAL: Duration = Duration::from_secs(60 * 60);

/// How many store snapshots stay. Hourly, so a day of history — enough to step
/// back over a bad afternoon, small enough that the directory never becomes
/// the thing that fills a disk.
const KEEP_STORE_SNAPSHOTS: usize = 24;

/// The longest one backup attempt may take, as this task sees it.
///
/// The store bounds its own snapshot ([`DEADLINES`]); this is the same bound
/// from the outside, for a backend whose snapshot has none, with a minute's
/// grace so that the store's own deadline fires first and says why.
const STORE_BACKUP_DEADLINE: Duration = Duration::from_secs(DEADLINES.overall.as_secs() + 60);

/// How old a `.partial` file must be before pruning removes it.
///
/// Every attempt in this process ends within [`STORE_BACKUP_DEADLINE`], and an
/// attempt that ends removes its own partial. One older than twice that has
/// no writer left: it is what a crash, a kill or a power cut left behind.
const STALE_PARTIAL_AFTER: Duration = Duration::from_secs(2 * STORE_BACKUP_DEADLINE.as_secs());

impl Api {
    /// Start the background housekeeping: a task that deletes expired sessions,
    /// spent console sessions and idempotency keys and compacts the store's
    /// history, and, when [`Api::with_store_backups`] named a place, a second
    /// task that snapshots the store there.
    ///
    /// The request path sweeps a session the moment it is presented past its
    /// expiry, but a token never presented again leaves a record nothing ever
    /// reads — so without this the store grows one row per such sign-in for ever.
    /// This is the periodic reaper for exactly those; see
    /// [`crate::sessions::IdentityStore::sweep_expired_sessions`] for why it is
    /// expiry-only.
    ///
    /// Spawned by the server process and not by [`Api::new`], for the same reason
    /// [`Api::serve_agents`] is: a test or a one-shot tool that builds an `Api`
    /// pays for none of it. The clock lives here, so the swept-against time is
    /// real in production and injectable in a test that calls
    /// `sweep_expired_sessions` directly.
    pub fn spawn_session_sweeper(&self) {
        self.spawn_maintenance(SESSION_SWEEP_INTERVAL);
        if let Some(dir) = self.inner.store_backup_dir.clone() {
            self.spawn_store_backup(dir, STORE_BACKUP_INTERVAL, STORE_BACKUP_DEADLINE);
        }
    }

    /// The sweeps and the compaction, every `every`.
    fn spawn_maintenance(&self, every: Duration) -> JoinHandle<()> {
        let identity = self.inner.identity.clone();
        // A second thing to reap on the same timer, for the same reason: a
        // console session outlives the ticket it carried, and without this every
        // click on Console leaves a row behind for ever.
        let api = self.clone();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(every);
            // A round that ran long is followed by the next one on schedule,
            // not by a burst of catch-up rounds: back-to-back rounds would
            // compact to a revision only moments old, and the interval of
            // history below is what a reconnecting watcher relies on.
            ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
            // The store's history, on the same heartbeat. A store that keeps
            // every revision for ever fills up and stops taking writes — found
            // live: a two-day-old cell held 393 kB of objects under two
            // gigabytes of their history, hit etcd's quota, and answered
            // `database space exceeded` to a login. Nobody was compacting, so
            // nothing could recover without an operator and etcdctl.
            //
            // Compacted to where the revision stood a full interval ago, never
            // to now: a watcher that reconnects resumes from the revision its
            // list gave it, and a window of one interval is what makes an
            // ordinary reconnect land inside history that still exists. One
            // that sleeps longer gets the compaction error the watch path
            // already turns into a clean resync.
            //
            // The file does not shrink — freed pages are reused, which is what
            // stops the growth; `etcdctl defrag` is the operator's tool for
            // reclaiming disk after an incident.
            let mut behind: Option<Revision> = None;
            loop {
                ticker.tick().await;
                if let Err(e) = identity.sweep_expired_sessions(Timestamp::now()).await {
                    tracing::warn!(error = %e, "the session sweep could not run this round");
                }
                if let Err(e) = api.sweep_spent_consoles(Timestamp::now()).await {
                    tracing::warn!(error = %e, "the console sweep could not run this round");
                }
                if let Err(e) = api.sweep_spent_idempotency_keys(Timestamp::now()).await {
                    tracing::warn!(error = %e, "the idempotency sweep could not run this round");
                }
                match api.inner.store.revision().await {
                    Ok(now) => {
                        if let Some(keep) = behind.take()
                            && keep.0 > 1
                            && let Err(e) = api.inner.store.compact(keep).await
                        {
                            tracing::warn!(error = %e, "the store's history could not be compacted this round");
                        }
                        behind = Some(now);
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "could not read the store's revision, so nothing was compacted");
                    }
                }
            }
        })
    }

    /// Snapshot the store into `dir` every `every`, each attempt bounded by
    /// `deadline`, and keep the newest few.
    ///
    /// One task awaiting one attempt at a time, so attempts never overlap: a
    /// tick that falls due while one is still running is skipped, not queued.
    fn spawn_store_backup(
        &self,
        dir: PathBuf,
        every: Duration,
        deadline: Duration,
    ) -> JoinHandle<()> {
        let store = self.inner.store.clone();
        tokio::spawn(async move {
            // What a previous process left behind is found at start, not only
            // after the first attempt here has finished or timed out.
            prune_snapshots(
                &dir,
                KEEP_STORE_SNAPSHOTS,
                Timestamp::now(),
                STALE_PARTIAL_AFTER,
            )
            .await;
            let mut ticker = tokio::time::interval(every);
            ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
            loop {
                ticker.tick().await;
                match tokio::time::timeout(deadline, store.snapshot(&dir)).await {
                    Ok(Ok(Some(wrote))) => {
                        tracing::info!(snapshot = %wrote.display(), "the store was snapshotted");
                    }
                    Ok(Ok(None)) => { /* a backend with nothing durable to copy */ }
                    Ok(Err(e)) => {
                        tracing::warn!(error = %e, "the store could not be snapshotted this round");
                    }
                    Err(_) => {
                        tracing::warn!(
                            deadline_s = deadline.as_secs(),
                            "the store's snapshot did not finish in time and was abandoned this round"
                        );
                    }
                }
                prune_snapshots(
                    &dir,
                    KEEP_STORE_SNAPSHOTS,
                    Timestamp::now(),
                    STALE_PARTIAL_AFTER,
                )
                .await;
            }
        })
    }
}

/// Keep the newest `keep` snapshots in `dir`, and remove partial snapshots
/// older than `stale_after`, quietly.
///
/// Quietly, because this runs on a timer with nobody watching: a prune that
/// cannot read the directory logs and moves on, and the next round tries
/// again. The names sort by time by construction (`etcd-<ms>.snap`).
///
/// A partial's age is read from its name, which is the moment its writer
/// started, and not from its modification time, which a live writer keeps
/// moving. A writer cannot outlive its deadline, so a partial whose name is
/// older than `stale_after` has none and is safe to remove, while a younger
/// one may still be being written and is left alone. Names this did not write
/// are never touched.
async fn prune_snapshots(dir: &Path, keep: usize, now: Timestamp, stale_after: Duration) {
    let Ok(mut entries) = tokio::fs::read_dir(dir).await else {
        return;
    };
    let stale_after_ms = u64::try_from(stale_after.as_millis()).unwrap_or(u64::MAX);
    let mut snaps: Vec<PathBuf> = Vec::new();
    let mut stale: Vec<PathBuf> = Vec::new();
    while let Ok(Some(entry)) = entries.next_entry().await {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if name.ends_with(SNAPSHOT_SUFFIX) {
            snaps.push(path);
        } else if let Some(started) = partial_started(name)
            && now.0.saturating_sub(started) > stale_after_ms
        {
            stale.push(path);
        }
    }
    for old in &stale {
        if let Err(e) = tokio::fs::remove_file(old).await {
            tracing::warn!(partial = %old.display(), error = %e, "an abandoned partial snapshot would not go");
        }
    }
    snaps.sort();
    if snaps.len() <= keep {
        return;
    }
    let excess = snaps.len() - keep;
    for old in &snaps[..excess] {
        if let Err(e) = tokio::fs::remove_file(old).await {
            tracing::warn!(snapshot = %old.display(), error = %e, "an old snapshot would not go");
        }
    }
}

/// When the partial snapshot `name` was started, if it is one: the
/// milliseconds in `etcd-<ms>.partial`.
fn partial_started(name: &str) -> Option<u64> {
    name.strip_prefix("etcd-")?
        .strip_suffix(PARTIAL_SUFFIX)?
        .parse()
        .ok()
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    use async_trait::async_trait;
    use velstra_cloud_store::{Entry, Event, Expect, MemoryStore, Page, Store, StoreError};

    use super::*;
    use crate::auth::{StaticTokenVerifier, TokenVerifier};

    /// A store whose snapshot starts and then never finishes, counting what
    /// the housekeeping asks of it.
    #[derive(Default)]
    struct StuckSnapshot {
        inner: MemoryStore,
        compactions: AtomicUsize,
        snapshots_started: AtomicUsize,
        in_flight: Arc<AtomicUsize>,
        most_in_flight: AtomicUsize,
    }

    /// Counts one snapshot as running until it is dropped, which is how an
    /// abandoned attempt ends.
    struct Running(Arc<AtomicUsize>);

    impl Drop for Running {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::SeqCst);
        }
    }

    #[async_trait]
    impl Store for StuckSnapshot {
        async fn get(&self, key: &str) -> Result<Option<Entry>, StoreError> {
            self.inner.get(key).await
        }
        async fn list(&self, prefix: &str) -> Result<Vec<Entry>, StoreError> {
            self.inner.list(prefix).await
        }
        async fn list_at(&self, prefix: &str) -> Result<(Vec<Entry>, Revision), StoreError> {
            self.inner.list_at(prefix).await
        }
        async fn list_page(
            &self,
            prefix: &str,
            after: Option<&str>,
            limit: usize,
        ) -> Result<Page, StoreError> {
            self.inner.list_page(prefix, after, limit).await
        }
        async fn put(
            &self,
            key: &str,
            value: Vec<u8>,
            expect: Expect,
        ) -> Result<Revision, StoreError> {
            self.inner.put(key, value, expect).await
        }
        async fn delete(&self, key: &str, expect: Expect) -> Result<Revision, StoreError> {
            self.inner.delete(key, expect).await
        }
        fn watch(
            &self,
            prefix: &str,
            from: Option<Revision>,
        ) -> tokio::sync::mpsc::Receiver<Event> {
            self.inner.watch(prefix, from)
        }
        async fn revision(&self) -> Result<Revision, StoreError> {
            self.inner.revision().await
        }
        async fn compact(&self, keep: Revision) -> Result<(), StoreError> {
            self.compactions.fetch_add(1, Ordering::SeqCst);
            self.inner.compact(keep).await
        }
        async fn snapshot(&self, _dir: &Path) -> Result<Option<PathBuf>, StoreError> {
            self.snapshots_started.fetch_add(1, Ordering::SeqCst);
            let now = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            self.most_in_flight.fetch_max(now, Ordering::SeqCst);
            let _running = Running(self.in_flight.clone());
            std::future::pending().await
        }
    }

    /// An API over a [`StuckSnapshot`] whose revision is past 1, so that
    /// compaction has something to do.
    async fn stuck_api() -> (Arc<StuckSnapshot>, Api) {
        let store = Arc::new(StuckSnapshot::default());
        for n in 0..3 {
            store
                .put(&format!("test/{n}"), b"{}".to_vec(), Expect::Any)
                .await
                .expect("the memory store takes a write");
        }
        let verifier: Arc<dyn TokenVerifier> = Arc::new(StaticTokenVerifier::single("t"));
        let shared: Arc<dyn Store> = store.clone();
        let api = Api::new(shared, "eu-central", "cell-1", verifier);
        (store, api)
    }

    fn scratch(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "velstra-api-backup-{name}-{}-{}",
            std::process::id(),
            Timestamp::now().0
        ))
    }

    /// #97: a backup that never finishes stops neither the sweeps nor the
    /// compaction, and is not stacked up by further ticks while it hangs.
    #[tokio::test]
    async fn a_stuck_backup_holds_up_neither_the_sweeps_nor_compaction() {
        let (store, api) = stuck_api().await;
        let dir = scratch("stuck");
        let tick = Duration::from_millis(50);
        let maintenance = api.spawn_maintenance(tick);
        let backup = api.spawn_store_backup(dir.clone(), tick, Duration::from_secs(600));

        tokio::time::sleep(Duration::from_secs(1)).await;
        maintenance.abort();
        backup.abort();

        // Compaction runs from the second round on, so several of them mean
        // the loop kept turning while the backup hung.
        assert!(
            store.compactions.load(Ordering::SeqCst) >= 3,
            "compaction stopped behind a stuck backup: {} rounds",
            store.compactions.load(Ordering::SeqCst)
        );
        assert_eq!(
            store.snapshots_started.load(Ordering::SeqCst),
            1,
            "ticks during a running backup started more backups"
        );
        assert_eq!(store.most_in_flight.load(Ordering::SeqCst), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An attempt that outlives its deadline is abandoned and the next tick
    /// tries again, never two at once.
    #[tokio::test]
    async fn a_backup_past_its_deadline_is_abandoned_and_retried_one_at_a_time() {
        let (store, api) = stuck_api().await;
        let dir = scratch("deadline");
        let backup = api.spawn_store_backup(
            dir.clone(),
            Duration::from_millis(50),
            Duration::from_millis(100),
        );

        tokio::time::sleep(Duration::from_secs(1)).await;
        backup.abort();

        assert!(
            store.snapshots_started.load(Ordering::SeqCst) >= 3,
            "an abandoned backup was not retried: {} attempts",
            store.snapshots_started.load(Ordering::SeqCst)
        );
        assert_eq!(
            store.most_in_flight.load(Ordering::SeqCst),
            1,
            "two backups ran at once"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// #98: pruning removes partials no writer can still own and leaves
    /// everything else — finished snapshots inside retention, a partial
    /// young enough to be in progress, and files it did not write.
    #[tokio::test]
    async fn pruning_removes_only_partials_no_writer_can_still_own() {
        let dir = scratch("prune");
        std::fs::create_dir_all(&dir).unwrap();
        let now = Timestamp::now();
        let stale_after = Duration::from_secs(60 * 60);
        let ago = |d: Duration| now.0 - u64::try_from(d.as_millis()).unwrap();

        let stale = format!("etcd-{:013}.partial", ago(Duration::from_secs(3 * 60 * 60)));
        let fresh = format!("etcd-{:013}.partial", ago(Duration::from_secs(60)));
        let snaps: Vec<String> = (1..=3)
            .map(|h| format!("etcd-{:013}.snap", ago(Duration::from_secs(h * 60 * 60))))
            .collect();
        let foreign = ["notes.txt", "etcd-unknown.partial"];
        for name in [&stale, &fresh]
            .into_iter()
            .chain(snaps.iter())
            .map(String::as_str)
            .chain(foreign)
        {
            std::fs::write(dir.join(name), b"x").unwrap();
        }

        prune_snapshots(&dir, 24, now, stale_after).await;

        let mut left: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        let mut want: Vec<String> = snaps
            .iter()
            .cloned()
            .chain([fresh.clone()])
            .chain(foreign.map(String::from))
            .collect();
        want.sort();
        assert_eq!(left, want, "only the stale partial should have gone");

        // Retention still counts finished snapshots only.
        prune_snapshots(&dir, 1, now, stale_after).await;
        let snaps_left = std::fs::read_dir(&dir)
            .unwrap()
            .filter(|e| {
                e.as_ref()
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .ends_with(".snap")
            })
            .count();
        assert_eq!(snaps_left, 1);
        assert!(dir.join(&fresh).exists(), "a live partial was removed");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_partial_is_aged_by_the_name_its_writer_gave_it() {
        assert_eq!(
            partial_started("etcd-0001765000000000.partial"),
            Some(1_765_000_000_000)
        );
        assert_eq!(partial_started("etcd-1765000000000.snap"), None);
        assert_eq!(partial_started("etcd-.partial"), None);
        assert_eq!(partial_started("other-1765000000000.partial"), None);
    }
}
