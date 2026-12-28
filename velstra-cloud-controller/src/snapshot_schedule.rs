//! Taking a snapshot every so often, and letting the old ones go.
//!
//! The cheap half of the pair. A snapshot lives in the volume's own pool: it
//! costs almost nothing, it is taken in a moment, and it is the right tool for
//! "let me be able to go back an hour". It is **not** a backup — lose the pool
//! and it goes with it — which is why [`crate::backup_schedule`] exists beside
//! this one and why they are two schedules rather than one with a flag.
//!
//! ## Why the arithmetic is borrowed rather than copied
//!
//! `backup::due` and `backup::prune` take an interval and a count, not a
//! backup. So this shares the three rules that were hard to get right —
//!
//! * a copy still being made holds the schedule, so a slow one is not asked
//!   for again every pass;
//! * only **finished** copies count toward `keep`, so a run of failures never
//!   expires the last one that worked;
//! * at least one always survives —
//!
//! rather than growing a second implementation of them that drifts. A rule
//! written twice is a rule that will eventually be two rules.
//!
//! ## Where snapshots live
//!
//! Under the volume: `projects/p1/volumes/data-1/snapshots/<id>`. The API
//! settles the pool from the volume, exactly as it does for one taken by hand.

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};

use tracing::info;
use velstra_cloud_model::{
    access::Writer,
    backup::{self, BackupView},
    meta::{Condition, ConditionStatus, Meta, ResourceName, Timestamp, set_condition},
    resources::{POOL_RELEASE_FINALIZER, Resource, Snapshot, SnapshotSpec, SnapshotStatus},
    storage::{SnapshotScheduleSpec, SnapshotScheduleStatus},
};
use velstra_cloud_store::TypedStore;

use crate::{
    Related, Result,
    expiry::{Copies, Sources, active, leaving},
    runner::Reconciler,
    status::StatusWriter,
};

const WHO: &str = "snapshot-schedule";

pub struct SnapshotScheduleController {
    sources: Arc<Mutex<BTreeMap<String, String>>>,
    status: StatusWriter<SnapshotScheduleSpec, SnapshotScheduleStatus>,
    snapshots: TypedStore<SnapshotSpec, SnapshotStatus>,
    volumes: TypedStore<
        velstra_cloud_model::resources::VolumeSpec,
        velstra_cloud_model::resources::VolumeStatus,
    >,
    now: std::sync::Arc<dyn Fn() -> Timestamp + Send + Sync>,
}

impl SnapshotScheduleController {
    pub fn new(
        snapshots: TypedStore<SnapshotSpec, SnapshotStatus>,
        volumes: TypedStore<
            velstra_cloud_model::resources::VolumeSpec,
            velstra_cloud_model::resources::VolumeStatus,
        >,
        status: StatusWriter<SnapshotScheduleSpec, SnapshotScheduleStatus>,
    ) -> Self {
        Self {
            status,
            sources: Arc::new(Mutex::new(BTreeMap::new())),
            snapshots,
            volumes,
            now: std::sync::Arc::new(Timestamp::now),
        }
    }

    // Ready acknowledges an active schedule, not completion of its copies.
    // Copies retain their own independently reported outcomes.
    async fn report(
        &self,
        schedule: &Resource<SnapshotScheduleSpec, SnapshotScheduleStatus>,
        ready: bool,
        reason: &str,
        message: &str,
    ) -> Result<()> {
        let mut next = schedule.clone();
        next.status.observed_generation = schedule.meta.generation;
        set_condition(
            &mut next.status.conditions,
            Condition::new(
                "Ready",
                if ready {
                    ConditionStatus::True
                } else {
                    ConditionStatus::False
                },
                reason,
                message,
                schedule.meta.generation,
            ),
        );
        self.status.write(schedule, &next).await?;
        Ok(())
    }

    pub fn with_clock(mut self, now: impl Fn() -> Timestamp + Send + Sync + 'static) -> Self {
        self.now = std::sync::Arc::new(now);
        self
    }
}

/// This schedule's snapshots, seen the way the shared arithmetic sees a copy.
///
/// Only an explicit schedule UID grants ownership. In particular, legacy names
/// are never adopted: even an exact old spelling may have been made by hand.
/// Spec belongs to the controller; the pool's independently written status is
/// unchanged by recording who requested the snapshot.
fn view(s: &Snapshot) -> BackupView {
    BackupView {
        schedule: s.spec.schedule_uid.clone(),
        name: s.meta.name.to_string(),
        taken: s.status.taken,
        created_at: s.meta.created_at,
        // A snapshot records no moment of its own; the object's creation is
        // when it was asked for, and a pool takes one in an instant.
        taken_at: None,
        deleting: s.meta.is_deleting(),
    }
}

impl Reconciler for SnapshotScheduleController {
    type Spec = SnapshotScheduleSpec;
    type Status = SnapshotScheduleStatus;

    fn name(&self) -> &'static str {
        "snapshot-schedule"
    }

    /// It says on the schedule what is wrong with its source.
    fn asks_what_it_names(&self) -> bool {
        true
    }

    fn related(&self) -> Vec<Related> {
        let sources = self.sources.clone();
        vec![Related::named(self.volumes.prefix(), move |volume| {
            sources
                .lock()
                .unwrap()
                .iter()
                .filter(|(_, source)| source.as_str() == volume)
                .map(|(schedule, _)| schedule.clone())
                .collect()
        })]
    }

    async fn reconcile(
        &self,
        name: &str,
        object: Option<&Resource<Self::Spec, Self::Status>>,
    ) -> Result<()> {
        let Some(schedule) = object else {
            self.sources.lock().unwrap().remove(name);
            return Ok(());
        };
        // Deleting the intention is not deleting the data, and an operator who
        // meant both can say so about each.
        if schedule.meta.is_deleting() {
            self.sources.lock().unwrap().remove(name);
            return Ok(());
        }
        self.sources
            .lock()
            .unwrap()
            .insert(name.to_string(), schedule.spec.volume.clone());
        let Ok(volume_name) = ResourceName::parse(&schedule.spec.volume) else {
            return self
                .report(
                    schedule,
                    false,
                    "InvalidSource",
                    "Select a volume in this project.",
                )
                .await;
        };
        // Stored objects may predate admission checks. Refuse before either
        // creating snapshots or pruning another project's existing copies.
        if volume_name.collection() != "volumes"
            || volume_name.project() != schedule.meta.name.project()
        {
            tracing::warn!(schedule = %name, "refusing a schedule outside its volume's project");
            return self
                .report(
                    schedule,
                    false,
                    "InvalidSource",
                    "Select a volume in this project.",
                )
                .await;
        }
        let Some(volume) = self.volumes.get(&schedule.spec.volume).await? else {
            return self
                .report(
                    schedule,
                    false,
                    "SourceMissing",
                    "The source volume no longer exists.",
                )
                .await;
        };
        if volume.meta.is_deleting() || volume.spec.pool.is_empty() {
            return self
                .report(
                    schedule,
                    false,
                    "SourceUnavailable",
                    "The source volume is being deleted or has no storage pool.",
                )
                .await;
        }

        let id = schedule.meta.name.id().to_string();
        let owner = &schedule.meta.uid;
        if owner.is_empty() {
            return self
                .report(
                    schedule,
                    false,
                    "OwnerMissing",
                    "Schedule identity is missing.",
                )
                .await;
        }

        let objects = self.snapshots.list().await?;
        // This volume's, and this schedule's. A snapshot under another volume
        // is not something this schedule made or should expire.
        let mine: Vec<&Snapshot> = objects
            .iter()
            .filter(|s| s.meta.name.parent().as_ref() == Some(&volume_name))
            .collect();
        let seen: Vec<BackupView> = mine.iter().map(|s| view(s)).collect();
        let now = (self.now)();

        if backup::due(schedule.spec.every_hours, owner, &seen, now) {
            // Derived from the schedule and the second, so two controllers on
            // one pass ask for the same object and the loser's create is
            // refused as a duplicate rather than making a second snapshot of
            // the same moment.
            let taken_id = format!("{id}-{owner}-{}", now.0 / 1000);
            let full = format!("{volume_name}/snapshots/{taken_id}");
            let Ok(snapshot_name) = ResourceName::parse(&full) else {
                return Ok(());
            };
            let asked: Snapshot = Resource::new(
                Meta::new(snapshot_name, schedule.meta.placement.clone()),
                SnapshotSpec {
                    pool: volume.spec.pool.clone(),
                    schedule_uid: Some(owner.clone()),
                },
                SnapshotStatus::default(),
            );
            match self
                .snapshots
                .create(&asked, &Writer::controller(WHO))
                .await
            {
                Ok(_) => info!(schedule = %name, snapshot = %full, "asked for a snapshot"),
                Err(e) if is_taken(&e) => {}
                Err(e) => return Err(e.into()),
            }
        }

        let expired = backup::prune(schedule.spec.keep, owner, &seen);
        let mut kept = 0;
        if !expired.is_empty() {
            let sources = Sources::read(&self.volumes, Copies::Snapshots).await?;
            for object in mine {
                let snapshot = object.meta.name.to_string();
                if !expired.contains(&snapshot) {
                    continue;
                }
                if sources.may_have(&object.meta.name) {
                    kept += 1;
                    continue;
                }
                info!(schedule = %name, %snapshot, "expiring a snapshot");
                let next = leaving(object, POOL_RELEASE_FINALIZER);
                let done = self.snapshots.update(&next, &Writer::controller(WHO)).await;
                if let Err(e) = done
                    && !is_gone(&e)
                {
                    return Err(e.into());
                }
            }
        }
        self.report(schedule, true, "Ready", &active(kept)).await
    }
}

fn is_taken(e: &velstra_cloud_store::typed::TypedError) -> bool {
    matches!(
        e,
        velstra_cloud_store::typed::TypedError::Store(
            velstra_cloud_store::StoreError::Exists { .. }
        )
    )
}

fn is_gone(e: &velstra_cloud_store::typed::TypedError) -> bool {
    matches!(
        e,
        velstra_cloud_store::typed::TypedError::Store(
            velstra_cloud_store::StoreError::Missing { .. }
        )
    )
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    };

    use velstra_cloud_model::{
        meta::Placement,
        resources::{Volume, VolumeSpec, VolumeStatus},
    };
    use velstra_cloud_store::{MemoryStore, Store};

    use super::*;

    const SCHEDULE: &str = "projects/p1/snapshot-schedules/hourly";
    const VOLUME: &str = "projects/p1/volumes/data-1";
    const HOUR: u64 = 3_600_000;

    struct Fixture {
        store: Arc<dyn Store>,
        schedules: TypedStore<SnapshotScheduleSpec, SnapshotScheduleStatus>,
        snapshots: TypedStore<SnapshotSpec, SnapshotStatus>,
        controller: SnapshotScheduleController,
        now: Arc<AtomicU64>,
        base: u64,
    }

    async fn fixture(keep: u32) -> Fixture {
        let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let schedules: TypedStore<SnapshotScheduleSpec, SnapshotScheduleStatus> =
            TypedStore::new(store.clone(), "cell-1", "snapshot-schedules");
        let snapshots: TypedStore<SnapshotSpec, SnapshotStatus> =
            TypedStore::new(store.clone(), "cell-1", "snapshots");
        let volumes: TypedStore<VolumeSpec, VolumeStatus> =
            TypedStore::new(store.clone(), "cell-1", "volumes");

        let v: Volume = Resource::new(
            Meta::new(
                ResourceName::parse(VOLUME).unwrap(),
                Placement::new("eu", "cell-1"),
            ),
            VolumeSpec {
                source_backup: None,
                size_gib: 40,
                pool: "pools/fast".into(),
                encryption_key: None,
                source_image: None,
                source_snapshot: None,
                limits: Default::default(),
            },
            VolumeStatus::default(),
        );
        volumes
            .create(&v, &Writer::controller("test"))
            .await
            .unwrap();

        let s: Resource<SnapshotScheduleSpec, SnapshotScheduleStatus> = Resource::new(
            Meta::new(
                ResourceName::parse(SCHEDULE).unwrap(),
                Placement::new("eu", "cell-1"),
            ),
            SnapshotScheduleSpec {
                volume: VOLUME.into(),
                every_hours: 1,
                keep,
            },
            SnapshotScheduleStatus::default(),
        );
        schedules
            .create(&s, &Writer::controller("test"))
            .await
            .unwrap();

        // Anchored to real time: `due` compares against `meta.created_at`,
        // which the store stamps with its own clock, and the two have to be
        // the same kind of number.
        let base = Timestamp::now().0;
        let now = Arc::new(AtomicU64::new(base));
        let reading = now.clone();
        let controller = SnapshotScheduleController::new(
            snapshots.clone(),
            volumes,
            StatusWriter::new(store.clone(), "cell-1", "snapshot-schedules", WHO),
        )
        .with_clock(move || Timestamp(reading.load(Ordering::Relaxed)));

        Fixture {
            store,
            schedules,
            snapshots,
            controller,
            now,
            base,
        }
    }

    impl Fixture {
        fn after(&self, hours: u64) {
            self.now.store(self.base + hours * HOUR, Ordering::Relaxed);
        }

        async fn pass(&self) {
            self.pass_named(SCHEDULE).await;
        }

        async fn pass_named(&self, name: &str) {
            let s = self.schedules.get(name).await.unwrap().unwrap();
            self.controller.reconcile(name, Some(&s)).await.unwrap();
        }

        async fn ids(&self) -> Vec<String> {
            let mut out: Vec<String> = self
                .snapshots
                .list()
                .await
                .unwrap()
                .into_iter()
                .filter(|s| !s.meta.is_deleting())
                .map(|s| s.meta.name.id().to_string())
                .collect();
            out.sort();
            out
        }

        /// Mark one taken, as the pool agent would.
        async fn finish(&self, id: &str) {
            let full = format!("{VOLUME}/snapshots/{id}");
            let mut s = self.snapshots.get(&full).await.unwrap().unwrap();
            s.status.taken = true;
            s.status.pool = Some("pools/fast".into());
            s.status.observed_generation = s.meta.generation;
            self.snapshots
                .update(&s, &Writer::agent("pools/fast"))
                .await
                .unwrap();
        }
    }

    /// Three taken by the schedule. The oldest first.
    async fn three_taken(f: &Fixture) -> Vec<String> {
        for hour in 0..3 {
            f.after(2 * hour);
            f.pass().await;
            let id = f.ids().await.into_iter().max().unwrap();
            f.finish(&id).await;
        }
        let all = f.snapshots.list().await.unwrap();
        let mut names: Vec<_> = all.iter().map(|s| s.meta.name.to_string()).collect();
        names.sort();
        names
    }

    async fn is_going(f: &Fixture, name: &str) -> bool {
        let stored = f.snapshots.get(name).await.unwrap();
        stored.expect(name).meta.is_deleting()
    }

    async fn ready(f: &Fixture) -> String {
        let schedule = f.schedules.get(SCHEDULE).await.unwrap().unwrap();
        let ready = velstra_cloud_model::meta::condition(&schedule.status.conditions, "Ready");
        ready.unwrap().message.clone()
    }

    /// The pool has its bytes until it says otherwise, and until then it is stored.
    #[tokio::test]
    async fn an_expired_snapshot_goes_once_its_pool_has_released_it() {
        let f = fixture(3).await;
        let names = three_taken(&f).await;
        let mut schedule = f.schedules.get(SCHEDULE).await.unwrap().unwrap();
        schedule.spec.keep = 2;
        schedule.meta.generation += 1;
        let test = Writer::controller("test");
        f.schedules.update(&schedule, &test).await.unwrap();
        let its = crate::snapshot::SnapshotController::new(f.snapshots.clone());
        let passes = async || {
            for _ in 0..3 {
                f.pass().await;
                for name in &names {
                    let stored = f.snapshots.get(name).await.unwrap();
                    its.reconcile(name, stored.as_ref()).await.unwrap();
                }
            }
        };
        passes().await;
        assert!(is_going(&f, &names[0]).await);
        for kept in &names[1..] {
            assert!(!is_going(&f, kept).await, "{kept}");
        }
        assert_eq!(ready(&f).await, "Schedule active.");

        let mut released = f.snapshots.get(&names[0]).await.unwrap().unwrap();
        let generation = released.meta.generation;
        set_condition(
            &mut released.status.conditions,
            Condition::new(
                "Released",
                ConditionStatus::True,
                "Released",
                "",
                generation,
            ),
        );
        let pool = Writer::agent("pools/fast");
        f.snapshots.update(&released, &pool).await.unwrap();
        passes().await;
        assert!(f.snapshots.get(&names[0]).await.unwrap().is_none());
        assert_eq!(f.ids().await.len(), 2);
    }

    /// A volume that is made from it needs it, and so may one that cannot be read. One of
    /// another project cannot.
    #[tokio::test]
    async fn an_expired_snapshot_stays_while_a_volume_is_made_from_it() {
        for (project, is_readable, stays) in [
            ("p1", true, true),
            ("p1", false, true),
            ("p2", true, false),
            ("p2", false, false),
        ] {
            let f = fixture(3).await;
            let names = three_taken(&f).await;
            let volumes: TypedStore<VolumeSpec, VolumeStatus> = f.snapshots.sibling("volumes");
            let mut volume = volumes.get(VOLUME).await.unwrap().unwrap();
            let restored = format!("projects/{project}/volumes/restored");
            volume.meta = Meta::new(
                ResourceName::parse(&restored).unwrap(),
                Placement::new("eu", "cell-1"),
            );
            let test = Writer::controller("test");
            volume.spec.source_snapshot = (project == "p1").then(|| names[0].clone());
            volumes.create(&volume, &test).await.unwrap();
            if !is_readable {
                let key = velstra_cloud_store::key_for("cell-1", "volumes", &restored);
                let any = velstra_cloud_store::Expect::Any;
                let unreadable = br#"{"spec":{"size_gib":"many"}}"#.to_vec();
                f.store.put(&key, unreadable, any).await.unwrap();
            }
            let mut schedule = f.schedules.get(SCHEDULE).await.unwrap().unwrap();
            schedule.spec.keep = 1;
            schedule.meta.generation += 1;
            f.schedules.update(&schedule, &test).await.unwrap();
            f.pass().await;
            let what = format!("{project}, {is_readable}");
            assert_eq!(!is_going(&f, &names[0]).await, stays, "{what}");
            // One that names its source keeps that one, and any other may go.
            let second_stays = stays && !is_readable;
            assert_eq!(!is_going(&f, &names[1]).await, second_stays, "{what}");
            assert!(!is_going(&f, &names[2]).await, "{what}");
            let said = ready(&f).await;
            assert_eq!(said.contains("while a volume is made"), stays, "{said}");

            // Once that volume is gone, nothing keeps it.
            let key = velstra_cloud_store::key_for("cell-1", "volumes", &restored);
            let any = velstra_cloud_store::Expect::Any;
            f.store.delete(&key, any).await.unwrap();
            f.pass().await;
            assert!(is_going(&f, &names[0]).await, "{what}");
            assert_eq!(ready(&f).await, "Schedule active.");
        }
    }

    #[tokio::test]
    async fn overlapping_names_have_independent_cadence_and_retention() {
        let f = fixture(1).await;
        let other_name = "projects/p1/snapshot-schedules/hourly-extra";
        let mut other = f.schedules.get(SCHEDULE).await.unwrap().unwrap();
        other.meta = Meta::new(
            ResourceName::parse(other_name).unwrap(),
            other.meta.placement.clone(),
        );
        other.spec.keep = 2;
        f.schedules
            .create(&other, &Writer::controller("test"))
            .await
            .unwrap();
        let original = f.schedules.get(SCHEDULE).await.unwrap().unwrap();

        // A legacy/manual snapshot looks exactly like an old generated name.
        let manual: Snapshot = Resource::new(
            Meta::new(
                ResourceName::parse(&format!("{VOLUME}/snapshots/hourly-extra-123")).unwrap(),
                other.meta.placement.clone(),
            ),
            SnapshotSpec {
                pool: "pools/fast".into(),
                schedule_uid: None,
            },
            SnapshotStatus::default(),
        );
        f.snapshots
            .create(&manual, &Writer::controller("test"))
            .await
            .unwrap();
        f.finish(manual.meta.name.id()).await;
        for hour in [0, 2, 4] {
            f.after(hour);
            // The longer prefix runs first and must not suppress the shorter.
            f.pass_named(other_name).await;
            f.pass().await;
            for snapshot in f.snapshots.list().await.unwrap() {
                if !snapshot.meta.is_deleting() && !snapshot.status.taken {
                    f.finish(snapshot.meta.name.id()).await;
                }
            }
            // Prune after the just-created snapshots have completed.
            f.pass_named(other_name).await;
            f.pass().await;
        }
        let snapshots = f.snapshots.list().await.unwrap();
        let owned = |uid: &str| {
            snapshots
                .iter()
                .filter(|s| !s.meta.is_deleting() && s.spec.schedule_uid.as_deref() == Some(uid))
                .count()
        };
        assert_eq!(owned(&original.meta.uid), 1);
        assert_eq!(owned(&other.meta.uid), 2);
        let still_manual = f
            .snapshots
            .get(&manual.meta.name.to_string())
            .await
            .unwrap()
            .unwrap();
        assert!(!still_manual.meta.is_deleting());
        assert_eq!(still_manual.spec.schedule_uid, None);
    }

    #[tokio::test]
    async fn recreating_a_schedule_does_not_adopt_its_predecessors_snapshots() {
        let f = fixture(1).await;
        f.pass().await;
        let first = f.ids().await[0].clone();
        f.finish(&first).await;
        let old = f.schedules.get(SCHEDULE).await.unwrap().unwrap();
        f.schedules
            .delete(SCHEDULE, old.meta.revision, &Writer::controller("test"))
            .await
            .unwrap();
        let mut replacement = old.clone();
        replacement.meta = Meta::new(old.meta.name.clone(), old.meta.placement.clone());
        replacement.status = SnapshotScheduleStatus::default();
        f.schedules
            .create(&replacement, &Writer::controller("test"))
            .await
            .unwrap();
        // Even in the same second this is a new owner and a different name.
        f.pass().await;
        assert_eq!(f.ids().await.len(), 2);
        for hour in [2, 4] {
            f.after(hour);
            f.pass().await;
            for snapshot in f.snapshots.list().await.unwrap() {
                if !snapshot.meta.is_deleting() && !snapshot.status.taken {
                    f.finish(snapshot.meta.name.id()).await;
                }
            }
            f.pass().await;
        }
        let retained = f
            .snapshots
            .get(&format!("{VOLUME}/snapshots/{first}"))
            .await
            .unwrap()
            .unwrap();
        assert!(!retained.meta.is_deleting());
        assert_eq!(
            retained.spec.schedule_uid.as_deref(),
            Some(old.meta.uid.as_str())
        );
    }

    #[tokio::test]
    async fn a_legacy_schedule_without_identity_neither_adopts_nor_creates() {
        let f = fixture(1).await;
        let mut schedule = f.schedules.get(SCHEDULE).await.unwrap().unwrap();
        f.schedules
            .delete(
                SCHEDULE,
                schedule.meta.revision,
                &Writer::controller("test"),
            )
            .await
            .unwrap();
        schedule.meta.uid.clear();
        f.schedules
            .create(&schedule, &Writer::controller("legacy-fixture"))
            .await
            .unwrap();
        f.pass().await;
        assert!(f.snapshots.list().await.unwrap().is_empty());
        let reported = f.schedules.get(SCHEDULE).await.unwrap().unwrap();
        assert_eq!(reported.status.conditions[0].reason, "OwnerMissing");
        assert_eq!(reported.status.conditions[0].status, ConditionStatus::False);
    }

    #[tokio::test]
    async fn a_stored_cross_project_schedule_neither_copies_nor_prunes() {
        let f = fixture(1).await;
        for hour in [0, 2] {
            f.after(hour);
            f.pass().await;
            let id = f.ids().await.last().unwrap().clone();
            f.finish(&id).await;
        }
        let before = f.snapshots.list().await.unwrap();
        assert_eq!(before.len(), 2);
        let mut legacy = f.schedules.get(SCHEDULE).await.unwrap().unwrap();
        legacy.meta.name = ResourceName::parse("projects/p2/snapshot-schedules/hourly").unwrap();
        f.schedules
            .create(&legacy, &Writer::controller("test"))
            .await
            .unwrap();
        let legacy = f
            .schedules
            .get(&legacy.meta.name.to_string())
            .await
            .unwrap()
            .unwrap();
        f.after(48);
        f.controller
            .reconcile(&legacy.meta.name.to_string(), Some(&legacy))
            .await
            .unwrap();
        let after = f.snapshots.list().await.unwrap();
        assert_eq!(
            serde_json::to_value(after).unwrap(),
            serde_json::to_value(before).unwrap(),
            "a legacy schedule created copies or expired another project's snapshots"
        );
    }

    /// One per interval, and a second pass in the same hour asks for nothing.
    #[tokio::test]
    async fn a_schedule_takes_one_snapshot_an_hour() {
        let f = fixture(24).await;

        f.pass().await;
        assert_eq!(f.ids().await.len(), 1);
        f.pass().await;
        assert_eq!(
            f.ids().await.len(),
            1,
            "a second pass in the same hour took another snapshot"
        );

        f.after(2);
        f.pass().await;
        assert_eq!(f.ids().await.len(), 2);
    }

    /// The pool's own rules are borrowed, not re-implemented: a snapshot that
    /// never completed does not count toward `keep`.
    #[tokio::test]
    async fn unfinished_snapshots_do_not_expire_the_ones_that_worked() {
        let f = fixture(1).await;

        f.pass().await;
        let first = f.ids().await[0].clone();
        f.finish(&first).await;

        // Two more hours of attempts that never complete.
        for hour in 2..4 {
            f.after(hour);
            f.pass().await;
        }

        assert!(
            f.ids().await.contains(&first),
            "the only finished snapshot was expired by attempts that were not"
        );
    }

    /// Snapshots under another volume are none of this schedule's business.
    #[tokio::test]
    async fn a_schedule_does_not_touch_another_volumes_snapshots() {
        let f = fixture(1).await;
        let other: Snapshot = Resource::new(
            Meta::new(
                ResourceName::parse("projects/p1/volumes/other/snapshots/hourly-1").unwrap(),
                Placement::new("eu", "cell-1"),
            ),
            SnapshotSpec {
                pool: "pools/fast".into(),
                schedule_uid: None,
            },
            SnapshotStatus {
                taken: true,
                ..Default::default()
            },
        );
        f.snapshots
            .create(&other, &Writer::controller("test"))
            .await
            .unwrap();

        f.pass().await;
        assert!(
            f.ids().await.contains(&"hourly-1".to_string()),
            "a snapshot under another volume was expired"
        );
    }

    /// A deleted schedule stops asking and takes nothing with it.
    #[tokio::test]
    async fn a_deleted_schedule_leaves_its_snapshots_alone() {
        let f = fixture(1).await;
        f.pass().await;
        let before = f.ids().await;

        let mut s = f.schedules.get(SCHEDULE).await.unwrap().unwrap();
        s.meta.deleted_at = Some(Timestamp(f.base + HOUR));
        f.schedules
            .update(&s, &Writer::controller("test"))
            .await
            .unwrap();

        f.after(48);
        f.controller.reconcile(SCHEDULE, Some(&s)).await.unwrap();

        assert_eq!(
            f.ids().await,
            before,
            "deleting the intention deleted the data, or asked for more of it"
        );
    }
    #[tokio::test]
    async fn source_changes_wake_only_the_affected_schedule() {
        let f = fixture(2).await;
        f.pass().await;
        let schedule = f.schedules.get(SCHEDULE).await.unwrap().unwrap();
        let related = f.controller.related();
        let changed = |name| crate::runner::Changed { name, value: None };
        assert_eq!(
            (related[0].wake)(changed(&schedule.spec.volume)),
            crate::runner::Wake::These(vec![SCHEDULE.to_string()])
        );
        assert_eq!(
            (related[0].wake)(changed("projects/p1/volumes/unrelated")),
            crate::runner::Wake::These(vec![])
        );
        f.controller.reconcile(SCHEDULE, None).await.unwrap();
        assert_eq!(
            (related[0].wake)(changed(&schedule.spec.volume)),
            crate::runner::Wake::These(vec![])
        );
    }

    #[tokio::test]
    async fn an_active_schedule_reports_once_and_repeated_passes_do_not_write() {
        let f = fixture(2).await;
        f.pass().await;
        let ready = f.schedules.get(SCHEDULE).await.unwrap().unwrap();
        assert_eq!(ready.status.observed_generation, ready.meta.generation);
        let condition = &ready.status.conditions[0];
        assert_eq!(condition.status, ConditionStatus::True);
        assert_eq!(condition.reason, "Ready");
        f.pass().await;
        let same = f.schedules.get(SCHEDULE).await.unwrap().unwrap();
        assert_eq!(
            same.meta.revision, ready.meta.revision,
            "a settled schedule caused a write loop"
        );
    }

    #[tokio::test]
    async fn a_missing_source_reports_failure_then_recovers_without_recreating_the_schedule() {
        let f = fixture(2).await;
        let schedule = f.schedules.get(SCHEDULE).await.unwrap().unwrap();
        let volume = f
            .controller
            .volumes
            .get(&schedule.spec.volume)
            .await
            .unwrap()
            .unwrap();
        f.controller
            .volumes
            .delete(
                &schedule.spec.volume,
                volume.meta.revision,
                &Writer::controller("test"),
            )
            .await
            .unwrap();
        f.pass().await;
        let failed = f.schedules.get(SCHEDULE).await.unwrap().unwrap();
        assert_eq!(failed.status.conditions[0].reason, "SourceMissing");
        assert_eq!(failed.status.conditions[0].status, ConditionStatus::False);
        assert_eq!(failed.status.observed_generation, failed.meta.generation);
        assert!(f.snapshots.list().await.unwrap().is_empty());
        f.controller
            .volumes
            .create(&volume, &Writer::controller("test"))
            .await
            .unwrap();
        f.pass().await;
        let recovered = f.schedules.get(SCHEDULE).await.unwrap().unwrap();
        assert_eq!(recovered.status.conditions[0].status, ConditionStatus::True);
        assert_eq!(f.snapshots.list().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_deleting_source_is_not_copied_or_reported_ready() {
        let f = fixture(2).await;
        let schedule = f.schedules.get(SCHEDULE).await.unwrap().unwrap();
        let mut volume = f
            .controller
            .volumes
            .get(&schedule.spec.volume)
            .await
            .unwrap()
            .unwrap();
        volume.meta.deleted_at = Some(Timestamp::now());
        f.controller
            .volumes
            .update(&volume, &Writer::controller("test"))
            .await
            .unwrap();
        f.pass().await;
        let failed = f.schedules.get(SCHEDULE).await.unwrap().unwrap();
        assert_eq!(failed.status.conditions[0].reason, "SourceUnavailable");
        assert!(f.snapshots.list().await.unwrap().is_empty());
    }
}
