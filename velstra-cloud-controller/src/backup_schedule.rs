//! Making backups happen, and letting the expired ones go.
//!
//! A schedule is an intention — "there should be a copy of this volume on that
//! target, no older than N hours, and keep the last K" — and this is the loop
//! that turns it into objects. It decides nothing itself: [`backup::due`] and
//! [`backup::prune`] are pure functions over what exists, and this reads the
//! world, calls them, and performs what comes back.
//!
//! ## Nothing is ever "in progress"
//!
//! A copy that is still being made is an ordinary `Backup` object with
//! `taken == false`. `due` counts it, so a volume that takes an hour to copy
//! does not have a second copy asked for every few seconds — and a copy that is
//! *stuck* holds the schedule for one interval and no longer, after which
//! another is made. That is the whole recovery model: no state to resume, no
//! memory to lose, and a controller that dies mid-pass computes the same list
//! next time minus what already happened.
//!
//! ## What this does not do
//!
//! It does not copy anything. The pool holding the source reads the bytes and
//! writes them to the target, and reports what it did — the same division as
//! every other agent in this platform. This controller only ever creates and
//! deletes objects.

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};

use tracing::info;
use velstra_cloud_model::{
    access::Writer,
    backup::{
        self, BackupScheduleSpec, BackupScheduleStatus, BackupSpec, BackupStatus, BackupView,
    },
    meta::{Condition, ConditionStatus, Meta, ResourceName, Timestamp, set_condition},
    resources::{Backup, BackupSchedule, POOL_RELEASE_FINALIZER, Resource},
};
use velstra_cloud_store::TypedStore;

use crate::{
    Related, Result,
    expiry::{Copies, Sources, active, leaving},
    runner::Reconciler,
    status::StatusWriter,
};

const WHO: &str = "backup-schedule";

pub struct BackupScheduleController {
    sources: Arc<Mutex<BTreeMap<String, String>>>,
    status: StatusWriter<BackupScheduleSpec, BackupScheduleStatus>,
    backups: TypedStore<BackupSpec, BackupStatus>,
    /// Read to find which pool holds the source.
    ///
    /// Not optional, and not something the schedule carries. A backup whose
    /// `pool` is empty is assigned to nobody, and the access rule refuses
    /// every agent that tries to claim it — so it would sit there forever,
    /// unmade, with the schedule believing a copy was in flight. The rule
    /// caught that; this is the fix.
    volumes: TypedStore<
        velstra_cloud_model::resources::VolumeSpec,
        velstra_cloud_model::resources::VolumeStatus,
    >,
    /// Where "now" comes from.
    ///
    /// A field rather than a call to the clock, because a schedule is the one
    /// decision in this platform that genuinely depends on the time — and a
    /// check that had to wait twenty-four hours to prove retention works is a
    /// check nobody runs.
    ///
    /// A closure rather than a function pointer, so each caller can own its
    /// own clock. A pointer forces a shared static, and a shared static
    /// between checks that run on different threads at the same time is a
    /// flake waiting for a slow day.
    now: std::sync::Arc<dyn Fn() -> Timestamp + Send + Sync>,
}

impl BackupScheduleController {
    pub fn new(
        backups: TypedStore<BackupSpec, BackupStatus>,
        volumes: TypedStore<
            velstra_cloud_model::resources::VolumeSpec,
            velstra_cloud_model::resources::VolumeStatus,
        >,
        status: StatusWriter<BackupScheduleSpec, BackupScheduleStatus>,
    ) -> Self {
        Self {
            status,
            sources: Arc::new(Mutex::new(BTreeMap::new())),
            backups,
            volumes,
            now: std::sync::Arc::new(Timestamp::now),
        }
    }

    // Ready acknowledges an active schedule, not completion of its copies.
    // Copies retain their own independently reported outcomes.
    async fn report(
        &self,
        schedule: &Resource<BackupScheduleSpec, BackupScheduleStatus>,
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

    /// Drive this controller from a clock the caller owns.
    pub fn with_clock(mut self, now: impl Fn() -> Timestamp + Send + Sync + 'static) -> Self {
        self.now = std::sync::Arc::new(now);
        self
    }

    /// One backup, seen the way the schedule logic sees it.
    ///
    /// Only the uid says that a schedule made it. A name can be used again.
    fn view(b: &Backup) -> BackupView {
        BackupView {
            name: b.meta.name.to_string(),
            schedule: b.spec.schedule_uid.clone(),
            taken: b.status.taken,
            created_at: b.meta.created_at,
            taken_at: b.status.taken_at,
            deleting: b.meta.is_deleting(),
        }
    }
}

/// The name for the copy a schedule is asking for now.
///
/// Derived from the schedule and the moment, so that two controllers racing on
/// the same pass ask for the *same* object — and the second one's create is
/// refused as a duplicate instead of producing a second copy of the same
/// volume at the same second.
///
/// Seconds rather than milliseconds: a name is read by people, and a schedule
/// cannot be due twice within one second.
fn backup_name(schedule: &ResourceName, at: Timestamp) -> String {
    format!("{}-{}", schedule.id(), at.0 / 1000)
}

impl Reconciler for BackupScheduleController {
    type Spec = BackupScheduleSpec;
    type Status = BackupScheduleStatus;

    fn name(&self) -> &'static str {
        "backup-schedule"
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

    async fn reconcile(&self, name: &str, object: Option<&BackupSchedule>) -> Result<()> {
        let Some(schedule) = object else {
            self.sources.lock().unwrap().remove(name);
            return Ok(());
        };
        // A schedule on its way out asks for nothing more. Its copies stay:
        // deleting the intention is not deleting the data, and an operator who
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
        let now = (self.now)();
        // Listed once and kept: the views drive the decision, and the objects
        // carry the revisions a delete needs. Two lists would be two pictures
        // of a world that moved in between.
        //
        // Of this project and of this volume only: another one's copy is not this
        // schedule's to count, and never its to expire.
        let mut objects = self.backups.list().await?;
        objects.retain(|backup| {
            backup.meta.name.is_beside(&schedule.meta.name)
                && backup.spec.volume == schedule.spec.volume
        });
        let all: Vec<BackupView> = objects.iter().map(Self::view).collect();
        let older = without_a_uid(&objects, name);
        let writer = Writer::controller(WHO);

        // An older copy counts here and nowhere else, or every schedule there is
        // would make one with the first pass of a new version.
        let as_its_own = |b: &&Backup| BackupView {
            schedule: Some(owner.clone()),
            ..Self::view(b)
        };
        let counted: Vec<BackupView> = all
            .iter()
            .cloned()
            .chain(older.iter().map(as_its_own))
            .collect();
        if backup::due(schedule.spec.every_hours, owner, &counted, now) {
            let pool = volume.spec.pool.clone();
            let id = backup_name(&schedule.meta.name, now);
            // A sibling of the schedule: same project, different collection.
            // A schedule with no parent is not a shape this platform makes, so
            // there is nothing sensible to do with one but leave it alone.
            let Some(project) = schedule.meta.name.parent() else {
                return Ok(());
            };
            let full = format!("{project}/backups/{id}");
            let Ok(asked_name) = ResourceName::parse(&full) else {
                // Unreachable in practice: both halves came from names the
                // store already accepted. Refusing quietly beats a panic in a
                // loop that runs forever.
                return Ok(());
            };
            let asked = Resource::new(
                Meta::new(asked_name, schedule.meta.placement.clone()),
                BackupSpec {
                    volume: schedule.spec.volume.clone(),
                    target: schedule.spec.target.clone(),
                    pool,
                    schedule: Some(name.to_string()),
                    schedule_uid: Some(owner.clone()),
                },
                BackupStatus::default(),
            );
            match self.backups.create(&asked, &writer).await {
                Ok(_) => info!(schedule = %name, backup = %full, "asked for a backup"),
                // Somebody else got there first on the same second, which is
                // what the derived name is for. Not an error: the copy this
                // pass wanted exists.
                Err(e) if is_taken(&e) => {}
                Err(e) => return Err(e.into()),
            }
        }

        let expired = backup::prune(schedule.spec.keep, owner, &all);
        let mut kept = 0;
        if !expired.is_empty() {
            let sources = Sources::read(&self.volumes, Copies::Backups).await?;
            for object in &objects {
                let backup = object.meta.name.to_string();
                if !expired.contains(&backup) {
                    continue;
                }
                if sources.may_have(&object.meta.name) {
                    kept += 1;
                    continue;
                }
                info!(schedule = %name, %backup, "expiring a backup");
                // Marked, and not taken away: the pool releases the bytes first, and
                // until it has, the object says that they are there.
                //
                // At the revision this pass read. A copy that changed underneath —
                // one that has just finished, say — is left for the next pass to
                // look at again rather than deleted on a stale picture.
                let next = leaving(object, POOL_RELEASE_FINALIZER);
                if let Err(e) = self.backups.update(&next, &writer).await
                    && !is_gone(&e)
                {
                    return Err(e.into());
                }
            }
        }
        let active = active(kept);
        let said = match older.len() {
            0 => active,
            n => format!(
                "{active} {n} older copies of this volume do not say which schedule \
                 made them. The youngest counts for when the next copy is due, and all of them \
                 stay until somebody deletes them."
            ),
        };
        self.report(schedule, true, "Ready", &said).await
    }
}

/// The copies that have the name of this schedule and not its uid, because they were
/// made before the uid was written down.
fn without_a_uid<'a>(copies: &'a [Backup], schedule: &str) -> Vec<&'a Backup> {
    let is_one = |b: &&Backup| {
        !b.meta.is_deleting()
            && b.spec.schedule_uid.is_none()
            && b.spec.schedule.as_deref() == Some(schedule)
    };
    copies.iter().filter(is_one).collect()
}

/// Whether a create failed because the name is already taken.
fn is_taken(e: &velstra_cloud_store::typed::TypedError) -> bool {
    matches!(
        e,
        velstra_cloud_store::typed::TypedError::Store(
            velstra_cloud_store::StoreError::Exists { .. }
        )
    )
}

/// Whether a delete failed because there was nothing there.
///
/// Not an error: two passes agreeing that a copy has expired is the ordinary
/// outcome of a level-triggered loop, and the second one finding it already
/// gone is the system working.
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
        meta::{Meta, Placement, ResourceName},
        resources::Resource,
    };
    use velstra_cloud_store::{MemoryStore, Store};

    use super::*;

    const SCHEDULE: &str = "projects/p1/backup-schedules/nightly";
    const HOUR: u64 = 3_600_000;

    struct Fixture {
        schedules: TypedStore<BackupScheduleSpec, BackupScheduleStatus>,
        backups: TypedStore<BackupSpec, BackupStatus>,
        controller: BackupScheduleController,
        /// This check's own clock. One per fixture, so checks that run at the
        /// same time on different threads cannot move each other's time.
        now: Arc<AtomicU64>,
        /// Where that clock starts.
        ///
        /// Real wall-clock time, deliberately. `due` compares against
        /// `meta.created_at`, which the **store** stamps with its own clock —
        /// so a fake clock starting at hour zero puts every object a
        /// half-century in the future and nothing is ever due. The controller's
        /// clock and the store's have to be the same kind of number.
        base: u64,
    }

    async fn fixture(keep: u32) -> Fixture {
        let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let schedules: TypedStore<BackupScheduleSpec, BackupScheduleStatus> =
            TypedStore::new(store.clone(), "cell-1", "backup-schedules");
        let backups: TypedStore<BackupSpec, BackupStatus> =
            TypedStore::new(store.clone(), "cell-1", "backups");
        let volumes: TypedStore<
            velstra_cloud_model::resources::VolumeSpec,
            velstra_cloud_model::resources::VolumeStatus,
        > = TypedStore::new(store.clone(), "cell-1", "volumes");

        let v: velstra_cloud_model::resources::Volume = Resource::new(
            Meta::new(
                ResourceName::parse("projects/p1/volumes/data-1").unwrap(),
                Placement::new("eu", "cell-1"),
            ),
            velstra_cloud_model::resources::VolumeSpec {
                source_backup: None,
                size_gib: 40,
                pool: "pools/fast".into(),
                encryption_key: None,
                source_image: None,
                source_snapshot: None,
                limits: Default::default(),
            },
            velstra_cloud_model::resources::VolumeStatus::default(),
        );
        volumes
            .create(&v, &Writer::controller("test"))
            .await
            .unwrap();

        let s: BackupSchedule = Resource::new(
            Meta::new(
                ResourceName::parse(SCHEDULE).unwrap(),
                Placement::new("eu", "cell-1"),
            ),
            BackupScheduleSpec {
                volume: "projects/p1/volumes/data-1".into(),
                target: "backup-targets/nightly".into(),
                every_hours: 24,
                keep,
            },
            BackupScheduleStatus::default(),
        );
        schedules
            .create(&s, &Writer::controller("test"))
            .await
            .unwrap();

        let base = Timestamp::now().0;
        let now = Arc::new(AtomicU64::new(base));
        let reading = now.clone();
        let controller = BackupScheduleController::new(
            backups.clone(),
            volumes,
            StatusWriter::new(store, "cell-1", "backup-schedules", WHO),
        )
        .with_clock(move || Timestamp(reading.load(Ordering::Relaxed)));
        Fixture {
            schedules,
            backups,
            controller,
            now,
            base,
        }
    }

    impl Fixture {
        async fn pass(&self) {
            let s = self.schedules.get(SCHEDULE).await.unwrap().unwrap();
            self.controller.reconcile(SCHEDULE, Some(&s)).await.unwrap();
        }

        async fn names(&self) -> Vec<String> {
            let mut out: Vec<String> = self
                .backups
                .list()
                .await
                .unwrap()
                .into_iter()
                .filter(|b| !b.meta.is_deleting())
                .map(|b| b.meta.name.id().to_string())
                .collect();
            out.sort();
            out
        }

        /// Move this check's clock to `hours` after the fixture was built.
        fn after(&self, hours: u64) {
            self.now.store(self.base + hours * HOUR, Ordering::Relaxed);
        }

        /// That moment, as the copy names are derived from it.
        fn stamp(&self, hours: u64) -> u64 {
            (self.base + hours * HOUR) / 1000
        }

        /// Mark a copy finished, as the pool agent would.
        ///
        /// Written as the *pool*, not as a controller. The access rule refuses
        /// a controller writing somebody else's status, which is the rule
        /// working: only the party that did the thing may report it.
        async fn finish(&self, id: &str, at: u64) {
            let full = format!("projects/p1/backups/{id}");
            let mut b = self.backups.get(&full).await.unwrap().unwrap();
            b.status.taken = true;
            b.status.taken_at = Some(Timestamp(at));
            b.status.agent = Some("pools/fast".into());
            b.status.observed_generation = b.meta.generation;
            self.backups
                .update(&b, &Writer::agent("pools/fast"))
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn a_stored_cross_project_schedule_neither_copies_nor_prunes() {
        let f = fixture(1).await;
        let foreign = "projects/p2/backup-schedules/nightly";
        for day in [0, 1] {
            f.after(day * 24);
            f.pass().await;
            let id = format!("nightly-{}", f.stamp(day * 24));
            f.finish(&id, f.base + day * 24 * HOUR).await;
            let mut copy = f
                .backups
                .get(&format!("projects/p1/backups/{id}"))
                .await
                .unwrap()
                .unwrap();
            copy.meta.name = ResourceName::parse(&format!("projects/p2/backups/{id}")).unwrap();
            copy.spec.schedule = Some(foreign.into());
            f.backups
                .create(&copy, &Writer::controller("test"))
                .await
                .unwrap();
        }
        let before = f.backups.list().await.unwrap();
        let mut legacy = f.schedules.get(SCHEDULE).await.unwrap().unwrap();
        legacy.meta.name = ResourceName::parse(foreign).unwrap();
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
        f.after(100);
        f.controller
            .reconcile(foreign, Some(&legacy))
            .await
            .unwrap();
        let after = f.backups.list().await.unwrap();
        assert_eq!(
            serde_json::to_value(after).unwrap(),
            serde_json::to_value(before).unwrap(),
            "a legacy schedule copied or pruned data across projects"
        );
    }

    impl Fixture {
        /// A finished copy that says it is of the schedule, as it may be stored.
        async fn stored(&self, name: &str, volume: &str, uid: Option<&str>, hours: u64) {
            let copy: Backup = Resource::new(
                Meta::new(
                    ResourceName::parse(name).unwrap(),
                    Placement::new("eu", "cell-1"),
                ),
                BackupSpec {
                    volume: volume.into(),
                    target: "backup-targets/nightly".into(),
                    pool: "pools/fast".into(),
                    schedule: Some(SCHEDULE.into()),
                    schedule_uid: uid.map(str::to_string),
                },
                BackupStatus {
                    taken: true,
                    taken_at: Some(Timestamp(self.base + hours * HOUR)),
                    ..Default::default()
                },
            );
            self.backups
                .create(&copy, &Writer::controller("test"))
                .await
                .unwrap();
        }

        async fn uid(&self) -> String {
            self.schedules
                .get(SCHEDULE)
                .await
                .unwrap()
                .unwrap()
                .meta
                .uid
        }

        async fn message(&self) -> String {
            let s = self.schedules.get(SCHEDULE).await.unwrap().unwrap();
            let ready = velstra_cloud_model::meta::condition(&s.status.conditions, "Ready");
            ready.unwrap().message.clone()
        }
    }

    const VOLUME: &str = "projects/p1/volumes/data-1";

    /// The pool has its bytes until it says otherwise, so it is stored until then. And one
    /// that a volume is made from stays altogether.
    #[tokio::test]
    async fn an_expired_backup_is_released_and_not_forgotten() {
        for is_a_source in [false, true] {
            let f = fixture(1).await;
            let uid = f.uid().await;
            let [old, young] = ["old", "young"].map(|id| format!("projects/p1/backups/{id}"));
            f.stored(&old, VOLUME, Some(&uid), 0).await;
            f.stored(&young, VOLUME, Some(&uid), 1).await;
            if is_a_source {
                let volumes: TypedStore<
                    velstra_cloud_model::resources::VolumeSpec,
                    velstra_cloud_model::resources::VolumeStatus,
                > = f.backups.sibling("volumes");
                let mut volume = volumes.get(VOLUME).await.unwrap().unwrap();
                volume.meta = Meta::new(
                    ResourceName::parse("projects/p1/volumes/restored").unwrap(),
                    Placement::new("eu", "cell-1"),
                );
                volume.spec.source_backup = Some(old.clone());
                let test = Writer::controller("test");
                volumes.create(&volume, &test).await.unwrap();
            }
            f.pass().await;
            f.pass().await;
            let expired = f.backups.get(&old).await.unwrap().expect("it is stored");
            assert_eq!(expired.meta.is_deleting(), !is_a_source);
            let is_held = expired.meta.has_finalizer(POOL_RELEASE_FINALIZER);
            assert_eq!(is_held, !is_a_source);
            let kept = f.backups.get(&young).await.unwrap().unwrap();
            assert!(!kept.meta.is_deleting());
            let said = f.message().await;
            assert_eq!(said.contains("1 expired copy stays"), is_a_source, "{said}");
        }
    }

    /// A copy of another volume, or of a schedule that had the name before, neither
    /// stands in for the next copy nor takes the place of one that is kept.
    #[tokio::test]
    async fn only_its_own_copies_count_and_expire() {
        let f = fixture(1).await;
        f.pass().await;
        let first = format!("nightly-{}", f.stamp(0));
        f.finish(&first, f.base).await;
        let made = format!("projects/p1/backups/{first}");
        let made = f.backups.get(&made).await.unwrap().unwrap();
        assert_eq!(made.spec.schedule_uid, Some(f.uid().await));

        let (uid, other) = (f.uid().await, "projects/p1/volumes/other");
        f.stored("projects/p1/backups/a", other, Some(&uid), 24)
            .await;
        f.stored("projects/p1/backups/b", VOLUME, Some("another"), 24)
            .await;
        f.stored("projects/p1/backups/c", other, None, 24).await;
        f.after(24);
        f.pass().await;
        let second = format!("nightly-{}", f.stamp(24));
        let all = ["a", "b", "c", first.as_str(), second.as_str()];
        assert_eq!(f.names().await, all, "the next copy, and the old one kept");
        assert_eq!(f.message().await, "Schedule active.");

        // With its own second one finished, its own first one goes and nothing else.
        f.finish(&second, f.base + 24 * HOUR).await;
        f.pass().await;
        assert_eq!(f.names().await, ["a", "b", "c", second.as_str()]);
    }

    /// Copies from before the uid was written down say when the next one is due, so
    /// that not every schedule makes one with the first pass of a new version. They
    /// are never expired, and the schedule says how many there are.
    #[tokio::test]
    async fn a_copy_without_a_uid_counts_for_the_next_one_and_is_never_expired() {
        let f = fixture(1).await;
        f.stored("projects/p1/backups/a", VOLUME, None, 0).await;
        f.stored("projects/p1/backups/b", VOLUME, None, 1).await;
        // Somebody's own, and younger.
        f.stored("projects/p1/backups/c", VOLUME, None, 20).await;
        let mut by_hand = f
            .backups
            .get("projects/p1/backups/c")
            .await
            .unwrap()
            .unwrap();
        by_hand.spec.schedule = None;
        by_hand.meta.generation += 1;
        let writer = Writer::controller("test");
        f.backups.update(&by_hand, &writer).await.unwrap();
        f.after(24);
        f.pass().await;
        assert_eq!(f.names().await, ["a", "b", "c"], "due at 25");
        assert!(f.message().await.contains("2 older copies"));

        let mut own = Vec::new();
        for hours in [25, 49] {
            f.after(hours);
            f.pass().await;
            let id = format!("nightly-{}", f.stamp(hours));
            f.finish(&id, f.base + hours * HOUR).await;
            own.push(id);
        }
        f.pass().await;
        assert_eq!(f.names().await, ["a", "b", "c", own[1].as_str()]);
        assert!(f.message().await.contains("2 older copies"));
    }

    /// Nothing yet: one copy is asked for, and asking again changes nothing.
    ///
    /// The second half is the one that matters. A level-triggered loop runs
    /// again in a second, and a controller that asked for a copy every pass
    /// would fill a target with copies of the same moment.
    #[tokio::test]
    async fn a_schedule_asks_for_one_copy_and_a_second_pass_asks_for_nothing() {
        let f = fixture(3).await;
        f.after(0);

        f.pass().await;
        let after_one = f.names().await;
        assert_eq!(after_one.len(), 1, "{after_one:?}");

        f.pass().await;
        assert_eq!(
            f.names().await,
            after_one,
            "a second pass asked for another copy of the same moment"
        );
    }

    /// A copy still being made holds the schedule; time moving on releases it.
    #[tokio::test]
    async fn a_copy_in_flight_holds_the_schedule_and_a_day_later_another_is_asked_for() {
        let f = fixture(3).await;
        f.after(0);
        f.pass().await;
        assert_eq!(f.names().await.len(), 1);

        // Twelve hours on, with the first still unfinished: nothing new.
        f.after(12);
        f.pass().await;
        assert_eq!(
            f.names().await.len(),
            1,
            "a copy was asked for while one was still being made"
        );

        // A day past the first: the schedule is due again even though the
        // first never finished, which is what stops a stuck copy from
        // stopping backups forever.
        f.after(25);
        f.pass().await;
        assert_eq!(
            f.names().await.len(),
            2,
            "a stuck copy blocked the schedule"
        );
    }

    /// Retention expires the oldest finished copies and never the newest.
    #[tokio::test]
    async fn retention_expires_the_oldest_and_leaves_what_was_asked_for() {
        let f = fixture(2).await;

        // Four days, one copy each, each finished as the pool would.
        for day in 0..4u64 {
            f.after(day * 24);
            f.pass().await;
            let id = format!("nightly-{}", f.stamp(day * 24));
            f.finish(&id, f.base + day * 24 * HOUR).await;
        }

        // One more pass, and this is not a detail. Expiry happens on the pass
        // *after* a copy finishes: the pass that asked for it saw it as
        // unfinished, and an unfinished copy does not count toward `keep`. So
        // the newest copy always earns its place before anything is expired
        // for it — which is the safe order, and the reason a run of failures
        // never deletes the last copy that worked.
        f.pass().await;

        let left = f.names().await;
        assert_eq!(left.len(), 2, "keep 2 left {left:?}");
        // The two newest, by the moment they were taken.
        assert!(left.iter().all(|n| n.starts_with("nightly-")), "{left:?}");
        let newest = format!("nightly-{}", f.stamp(3 * 24));
        assert!(
            left.contains(&newest),
            "the newest copy was expired: {left:?}"
        );
    }

    /// A run of failures does not expire the last copy that worked.
    ///
    /// The trap: count attempts instead of copies, and a week of failures
    /// deletes the only thing anybody can restore from — in exactly the week
    /// somebody needs it.
    #[tokio::test]
    async fn failures_do_not_expire_the_last_copy_that_worked() {
        let f = fixture(1).await;

        f.after(0);
        f.pass().await;
        f.finish(&format!("nightly-{}", f.stamp(0)), f.base).await;

        // Three days of attempts that never finish.
        for day in 1..4u64 {
            f.after(day * 24);
            f.pass().await;
        }

        let left = f.names().await;
        assert!(
            left.contains(&format!("nightly-{}", f.stamp(0))),
            "the only finished copy was expired by failed attempts: {left:?}"
        );
    }

    /// A schedule on its way out asks for nothing, and takes nothing with it.
    #[tokio::test]
    async fn a_deleted_schedule_stops_asking_and_leaves_its_copies_alone() {
        let f = fixture(1).await;
        f.after(0);
        f.pass().await;
        f.finish(&format!("nightly-{}", f.stamp(0)), f.base).await;
        let before = f.names().await;

        let mut s = f.schedules.get(SCHEDULE).await.unwrap().unwrap();
        s.meta.deleted_at = Some(Timestamp(f.base + HOUR));
        f.schedules
            .update(&s, &Writer::controller("test"))
            .await
            .unwrap();

        f.after(100);
        f.controller.reconcile(SCHEDULE, Some(&s)).await.unwrap();

        assert_eq!(
            f.names().await,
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
        assert!(f.backups.list().await.unwrap().is_empty());
        f.controller
            .volumes
            .create(&volume, &Writer::controller("test"))
            .await
            .unwrap();
        f.pass().await;
        let recovered = f.schedules.get(SCHEDULE).await.unwrap().unwrap();
        assert_eq!(recovered.status.conditions[0].status, ConditionStatus::True);
        assert_eq!(f.backups.list().await.unwrap().len(), 1);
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
        assert!(f.backups.list().await.unwrap().is_empty());
    }
}
