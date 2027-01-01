//! Bringing guests back from a node that stopped answering.
//!
//! This controller does exactly one thing: it clears `spec.node` on a guest
//! whose node has exceeded its quiet deadline and is confirmed to be off.
//! The scheduler then does what it always does with an unplaced guest, and the
//! destination's agent starts it.
//!
//! That indirection is the design rather than an accident. The scheduler never
//! re-places anything — `needs_placement` asks whether `spec.node` is empty —
//! and this does not break that rule, it uses it. One deliberate act, by one
//! controller, that turns into ordinary placement.
//!
//! ## What makes it safe
//!
//! Silence alone does not authorize recovery. The node's deadline and margin
//! must have elapsed and an operator must have confirmed, for this exact last
//! heartbeat, that the machine is off. The agent's own process may be dead while
//! its guests continue running, so that it ends them by itself proves nothing.
//!
//! ## Where the reasons are, and why they are not here
//!
//! Most passes do nothing, and the refusals are the interesting part: "wait",
//! "the policy is leave", "this node does not fence", and "it holds hardware"
//! are four different afternoons for whoever is looking.
//!
//! They are **not** written onto the instance. The agent on the node owns that
//! status — `InstanceStatus::owner()` is `status.node` — and the access rule
//! refuses a controller writing it. That refusal is the rule working, and
//! arguing with it would mean two parties writing one object, which is the
//! thing this platform is built to prevent.
//!
//! So the answer is computed on demand instead: `:explainRecovery` on the API
//! runs the same function against the same objects and says what this
//! controller would say. It costs nothing when nobody asks, it cannot go stale,
//! and it is the shape `:explainPlacement` and `:explainMigration` already use
//! for exactly this kind of question.
//!
//! What that leaves here is a loop that either unplaces a guest or does
//! nothing at all — no writes on the ordinary pass, which is every pass in
//! every cell where nothing is broken.

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use tracing::{info, warn};
use velstra_cloud_model::{
    access::Writer,
    ha::{self, NotRecoverable, OnNodeLoss},
    handover::HANDED_OVER_LABEL,
    meta::Timestamp,
    migration::{MigrationSpec, MigrationStatus},
    recovery::{self, Migrations},
    resources::{Instance, InstanceSpec, InstanceStatus, Node, NodeSpec, NodeStatus},
};
use velstra_cloud_store::TypedStore;

use crate::{
    Result,
    runner::{Changed, Reconciler, Related, Wake},
    segments::Disks,
};

const WHO: &str = "recovery";

pub struct RecoveryController {
    instances: TypedStore<InstanceSpec, InstanceStatus>,
    nodes: TypedStore<NodeSpec, NodeStatus>,
    migrations: TypedStore<MigrationSpec, MigrationStatus>,
    disks: Disks,
    margin_s: u32,
    /// How long a guest still waits whose node is confirmed to be off, from its
    /// last pass until the loop asks for it.
    waits: Mutex<BTreeMap<String, Duration>>,
    now: Arc<dyn Fn() -> Timestamp + Send + Sync>,
}

impl RecoveryController {
    pub fn new(
        instances: TypedStore<InstanceSpec, InstanceStatus>,
        nodes: TypedStore<NodeSpec, NodeStatus>,
        migrations: TypedStore<MigrationSpec, MigrationStatus>,
    ) -> Self {
        Self {
            disks: Disks::beside(&instances),
            instances,
            nodes,
            migrations,
            margin_s: ha::RECOVERY_MARGIN_S,
            waits: Mutex::default(),
            now: Arc::new(Timestamp::now),
        }
    }

    /// Drive this controller from a clock the caller owns.
    pub fn with_clock(mut self, now: impl Fn() -> Timestamp + Send + Sync + 'static) -> Self {
        self.now = Arc::new(now);
        self
    }

    pub fn with_margin(mut self, margin_s: u32) -> Self {
        self.margin_s = margin_s;
        self
    }
}

impl RecoveryController {
    /// Every migration there is. See [`Migrations`].
    async fn migrations(&self) -> Result<Migrations> {
        let found = self.migrations.list_accounted().await?;
        Ok(Migrations {
            readable: found.objects,
            unreadable: found.unreadable,
        })
    }
}

impl Reconciler for RecoveryController {
    type Spec = InstanceSpec;
    type Status = InstanceStatus;

    fn name(&self) -> &'static str {
        "recovery"
    }

    fn related(&self) -> Vec<Related> {
        let nodes = |changed: Changed<'_>| match changed.value.map(serde_json::from_slice::<Node>) {
            // Nodes report every few seconds. Of one that is off there are no
            // reports, and which guests it had is in the guests.
            Some(Ok(node)) if !recovery::needs_migrations(&node) => Wake::These(Vec::new()),
            _ => Wake::All,
        };
        vec![
            Related {
                prefix: self.nodes.prefix(),
                wake: Arc::new(nodes),
            },
            // One that is open can hold its guest back.
            Related::of::<MigrationSpec, MigrationStatus>(self.migrations.prefix(), |migration| {
                vec![migration.guest().to_string()]
            }),
        ]
    }

    fn requeue_after(&self, object: Option<&Instance>) -> Option<Duration> {
        let name = object?.meta.name.to_string();
        self.waits.lock().unwrap().remove(&name)
    }

    async fn reconcile(&self, name: &str, object: Option<&Instance>) -> Result<()> {
        let Some(instance) = object else {
            return Ok(());
        };
        // Not placed: nothing to recover from, and the scheduler already owns
        // this guest's next move.
        let Some(node_name) = instance.spec.node.clone().filter(|n| !n.is_empty()) else {
            return Ok(());
        };
        // A guest nobody asked to recover costs one read and no writes. Checked
        // before the node is fetched, because this is nearly every guest in
        // nearly every cell and a list read per pass per guest is a cost with
        // no answer attached.
        if instance.spec.on_node_loss != OnNodeLoss::Restart {
            return Ok(());
        }

        let Some(node) = self
            .nodes
            .get(&format!("nodes/{}", node_name.trim_start_matches("nodes/")))
            .await?
        else {
            // The node object has gone while a guest still names it. Not this
            // controller's to fix: clearing `spec.node` here would race with
            // whoever is removing the node, and a guest placed on a machine
            // nobody can describe is a thing to look at rather than to move.
            warn!(instance = %name, node = %node_name, "a guest names a node that is not there");
            return Ok(());
        };

        let (migrations, tied) = if recovery::needs_migrations(&node) {
            let migrations = self.migrations().await?;
            (
                migrations,
                self.disks.read().await?.tied_or_unread(instance),
            )
        } else {
            (Migrations::default(), Ok(Vec::new()))
        };
        let now = (self.now)();
        match recovery::may_recover(instance, &node, &migrations, &tied, now, self.margin_s) {
            Err(
                why @ (NotRecoverable::MayRunAtTheDestination { .. }
                | NotRecoverable::MigrationUnreadable { .. }
                | NotRecoverable::VolumeOutOfReach { .. }
                | NotRecoverable::RootDiskOutOfReach { .. }
                | NotRecoverable::VolumesUnreadable { .. }),
            ) => {
                warn!(instance = %name, node = %node_name, %why, "not recovered");
                Ok(())
            }
            // Nothing, and nothing written. Why is answerable at
            // `:explainRecovery`, which runs this same function on demand.
            Err(why) => {
                // Nothing else will happen that could wake it. Of a node that is
                // not confirmed to be off, the confirmation will.
                if let Some(rest) = why
                    .remaining()
                    .filter(|_| recovery::needs_migrations(&node))
                {
                    self.waits.lock().unwrap().insert(name.to_string(), rest);
                }
                Ok(())
            }
            Ok(()) => {
                info!(
                    instance = %name,
                    node = %node_name,
                    "its node has been quiet past its fencing deadline; unplacing it so it can \
                     be started elsewhere"
                );
                // The one write. Clearing the assignment is a spec change and
                // therefore a controller's to make; what happens next is
                // ordinary placement, by the scheduler, on a guest that is
                // now unplaced like any other.
                let mut next = instance.clone();
                next.spec.node = None;
                next.meta.labels.remove(HANDED_OVER_LABEL);
                // The dead node still stands in the status as the holder, and
                // cannot take itself out.
                ha::mark_fenced_from(&mut next.meta.labels, &node_name);
                // A spec change no agent can notice is not a spec change — the
                // same rule the scheduler follows when it assigns one.
                next.meta.generation += 1;
                self.instances
                    .update(&next, &Writer::controller(WHO))
                    .await?;
                Ok(())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        sync::{
            Arc,
            atomic::{AtomicU64, Ordering},
        },
        time::Duration,
    };

    use velstra_cloud_model::{
        handover::ReceiverState,
        meta::{Condition, Meta, Placement, ResourceName, set_condition},
        migration::{Migration, MigrationMode},
        resources::{InstanceState, Resource},
    };
    use velstra_cloud_store::{MemoryStore, Store};

    use super::*;
    use crate::migration::MigrationController;

    const MOVE: &str = "projects/p1/migrations/m1";
    const GUEST: &str = "projects/p1/instances/i1";
    const NODE: &str = "nodes/node-b";
    const S: u64 = 1000;

    struct Fixture {
        store: Arc<dyn Store>,
        instances: TypedStore<InstanceSpec, InstanceStatus>,
        controller: RecoveryController,
        now: Arc<AtomicU64>,
        /// When the node was last heard from.
        heard: u64,
    }

    async fn fixture(fence_after_s: u32, policy: OnNodeLoss) -> Fixture {
        let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let instances: TypedStore<InstanceSpec, InstanceStatus> =
            TypedStore::new(store.clone(), "cell-1", "instances");
        let nodes: TypedStore<NodeSpec, NodeStatus> =
            TypedStore::new(store.clone(), "cell-1", "nodes");

        // Anchored to real time, because `last_heartbeat` is stamped with the
        // store's clock in production and the two have to be the same kind of
        // number.
        let heard = Timestamp::now().0;

        let mut n: velstra_cloud_model::resources::Node = Resource::new(
            Meta::new(
                ResourceName::parse(NODE).unwrap(),
                Placement::new("eu", "cell-1"),
            ),
            NodeSpec {
                roles: vec![],
                evacuate: false,
                fence_after_s,
                vcpu_overcommit: 0,
                schedulable: true,
                labels: vec![],
                cpu_baseline: None,
                gateway: false,
                wanted: None,
            },
            NodeStatus {
                shared_state: true,
                shared_state_id: String::new(),
                vmm: "qemu".into(),
                hypervisor: None,
                fetching: Vec::new(),
                last_heartbeat: Timestamp(heard),
                ..Default::default()
            },
        );
        n.meta
            .labels
            .insert(ha::FENCED_HEARTBEAT_LABEL.into(), heard.to_string());
        set_condition(&mut n.status.conditions, Condition::ready(1));
        nodes.create(&n, &Writer::controller("test")).await.unwrap();

        let mut i: Instance = Resource::new(
            Meta::new(
                ResourceName::parse(GUEST).unwrap(),
                Placement::new("eu", "cell-1"),
            ),
            InstanceSpec {
                start_order: 0,
                machine_type: None,
                start_delay_s: 0,
                on_node_loss: policy,
                node: Some("node-b".into()),
                vcpus: 2,
                memory_mib: 4096,
                image: "projects/p1/images/debian".into(),
                root_disk_gib: 20,
                ..Default::default()
            },
            InstanceStatus {
                state: InstanceState::Running,
                node: Some("node-b".into()),
                on_node_loss: Some(policy),
                ..Default::default()
            },
        );
        i.status.observed_generation = i.meta.generation;
        instances
            .create(&i, &Writer::controller("test"))
            .await
            .unwrap();

        let now = Arc::new(AtomicU64::new(heard));
        let reading = now.clone();
        let controller = RecoveryController::new(
            instances.clone(),
            nodes,
            TypedStore::new(store.clone(), "cell-1", "migrations"),
        )
        .with_margin(60)
        .with_clock(move || Timestamp(reading.load(Ordering::Relaxed)));

        Fixture {
            store,
            instances,
            controller,
            now,
            heard,
        }
    }

    impl Fixture {
        fn quiet_for(&self, seconds: u64) {
            self.now.store(self.heard + seconds * S, Ordering::Relaxed);
        }

        /// What the operator has put on the node, if anything.
        async fn confirm(&self, heartbeat: Option<&str>) {
            let nodes = &self.controller.nodes;
            let mut n = nodes.get(NODE).await.unwrap().unwrap();
            n.meta.labels.remove(ha::FENCED_HEARTBEAT_LABEL);
            if let Some(heartbeat) = heartbeat {
                n.meta
                    .labels
                    .insert(ha::FENCED_HEARTBEAT_LABEL.into(), heartbeat.into());
            }
            nodes.update(&n, &Writer::controller("test")).await.unwrap();
        }

        async fn pass(&self) {
            let i = self.instances.get(GUEST).await.unwrap().unwrap();
            self.controller.reconcile(GUEST, Some(&i)).await.unwrap();
        }

        async fn placed_on(&self) -> Option<String> {
            self.instances.get(GUEST).await.unwrap().unwrap().spec.node
        }

        /// What the API's `:explainRecovery` would say about this guest right
        /// now — the same function, on the same objects.
        async fn verdict(&self) -> std::result::Result<(), ha::NotRecoverable> {
            let i = self.instances.get(GUEST).await.unwrap().unwrap();
            let n = self
                .controller
                .nodes
                .get(&format!(
                    "nodes/{}",
                    i.spec.node.as_deref().unwrap_or_default()
                ))
                .await
                .unwrap()
                .unwrap();
            let migrations = self.controller.migrations().await.unwrap();
            let tied = self.controller.disks.read().await.unwrap();
            let tied = tied.tied_or_unread(&i);
            let now = Timestamp(self.now.load(Ordering::Relaxed));
            recovery::may_recover(&i, &n, &migrations, &tied, now, 60)
        }
    }

    /// The whole feature, in order: nothing, a note saying wait, then the one
    /// write that hands the guest back to the scheduler.
    #[tokio::test]
    async fn a_guest_is_unplaced_only_once_its_node_is_certainly_stopped() {
        let f = fixture(60, OnNodeLoss::Restart).await;

        // Just heard from: nothing, and the note says how long is left rather
        // than "not yet", which is a thing somebody refreshes instead of waits
        // for.
        f.quiet_for(10);
        f.pass().await;
        assert_eq!(f.placed_on().await.as_deref(), Some("node-b"));
        let Err(ha::NotRecoverable::NotQuietLongEnough { need_s, .. }) = f.verdict().await else {
            panic!("nothing explained why the guest had not moved");
        };
        assert_eq!(need_s, 120, "the answer does not say how long is left");

        // Past the node's own deadline but inside the margin: still nothing.
        // The agent has stopped its guests by now; the margin is what covers
        // the two clocks disagreeing about when "now" is.
        f.quiet_for(70);
        f.pass().await;
        assert_eq!(f.placed_on().await.as_deref(), Some("node-b"));

        // Past both: unplaced, which is all this controller ever does. The
        // scheduler takes it from here exactly as it would any unplaced guest.
        f.quiet_for(130);
        f.pass().await;
        assert_eq!(
            f.placed_on().await,
            None,
            "the guest was not handed back to the scheduler"
        );
    }

    /// Silence is never enough, however long: a node nobody hears may be running
    /// its guests. Only the operator's word for exactly this silence moves them.
    #[tokio::test]
    async fn no_silence_moves_a_guest_until_the_fencing_is_confirmed() {
        let f = fixture(60, OnNodeLoss::Restart).await;
        let earlier = (f.heard - 1).to_string();
        for confirmed in [None, Some(earlier.as_str()), Some("yes")] {
            f.confirm(confirmed).await;
            for quiet in [130, 86_400, 365 * 86_400] {
                f.quiet_for(quiet);
                f.pass().await;
                assert_eq!(
                    f.placed_on().await.as_deref(),
                    Some("node-b"),
                    "moved after {quiet} s with {confirmed:?} as the confirmation"
                );
                assert!(matches!(
                    f.verdict().await,
                    Err(ha::NotRecoverable::FenceNotConfirmed { .. })
                ));
            }
        }

        f.confirm(Some(&f.heard.to_string())).await;
        f.pass().await;
        assert_eq!(f.placed_on().await, None);
    }

    /// It may run where it was being moved to, whatever project that is written in.
    #[tokio::test]
    async fn a_stored_migration_of_another_project_holds_back_recovery() {
        for project in ["projects/p1", "projects/p2"] {
            let f = fixture(60, OnNodeLoss::Restart).await;
            let name = format!("{project}/migrations/m1");
            let migration = Resource::new(
                Meta::new(
                    ResourceName::parse(&name).unwrap(),
                    Placement::new("eu", "cell-1"),
                ),
                MigrationSpec {
                    instance: GUEST.into(),
                    from_node: "node-b".into(),
                    to_node: "node-c".into(),
                    ..Default::default()
                },
                MigrationStatus {
                    node: Some("node-c".into()),
                    ..Default::default()
                },
            );
            let (migrations, test) = (&f.controller.migrations, Writer::controller("test"));
            migrations.create(&migration, &test).await.unwrap();
            f.quiet_for(130);
            f.pass().await;
            assert_eq!(f.placed_on().await.as_deref(), Some("node-b"), "{name}");
            assert!(matches!(
                f.verdict().await,
                Err(NotRecoverable::MayRunAtTheDestination { .. })
            ));

            let stored = migrations.get(&name).await.unwrap().unwrap();
            migrations
                .delete(&name, stored.meta.revision, &test)
                .await
                .unwrap();
            f.pass().await;
            assert_eq!(f.placed_on().await, None, "{name}");
        }
    }

    /// It could start nowhere else. Once its volume can be reached from elsewhere it is
    /// recovered.
    #[tokio::test]
    async fn a_guest_whose_volume_only_the_lost_node_reaches_stays() {
        use velstra_cloud_model::resources::{PoolSpec, PoolStatus, VolumeSpec, VolumeStatus};
        let f = fixture(60, OnNodeLoss::Restart).await;
        let test = Writer::controller("test");
        let at = |name: &str| {
            let name = ResourceName::parse(name).unwrap();
            Meta::new(name, Placement::new("eu", "cell-1"))
        };
        let pools: TypedStore<PoolSpec, PoolStatus> =
            TypedStore::new(f.store.clone(), "cell-1", "pools");
        let local = PoolSpec {
            node: "node-b".into(),
            ..Default::default()
        };
        let local = Resource::new(at("pools/local"), local, Default::default());
        pools.create(&local, &test).await.unwrap();
        let volumes: TypedStore<VolumeSpec, VolumeStatus> =
            TypedStore::new(f.store.clone(), "cell-1", "volumes");
        let data = VolumeSpec {
            pool: "local".into(),
            ..Default::default()
        };
        let data = Resource::new(at("projects/p1/volumes/data"), data, Default::default());
        volumes.create(&data, &test).await.unwrap();
        let mut guest = f.instances.get(GUEST).await.unwrap().unwrap();
        guest.spec.volumes = vec![data.meta.name.to_string()];
        guest.meta.generation += 1;
        f.instances.update(&guest, &test).await.unwrap();

        f.quiet_for(130);
        f.pass().await;
        assert_eq!(f.placed_on().await.as_deref(), Some("node-b"));
        assert!(matches!(
            f.verdict().await,
            Err(NotRecoverable::VolumeOutOfReach { .. })
        ));

        let mut shared = pools.get("pools/local").await.unwrap().unwrap();
        shared.spec.node = String::new();
        shared.meta.generation += 1;
        pools.update(&shared, &test).await.unwrap();
        f.pass().await;
        assert_eq!(f.placed_on().await, None);
    }

    /// It starts again there once the node is back, and nowhere else without its disk.
    #[tokio::test]
    async fn a_guest_whose_root_disk_only_the_lost_node_has_stays() {
        let f = fixture(60, OnNodeLoss::Restart).await;
        let nodes = &f.controller.nodes;
        let mut node = nodes.get(NODE).await.unwrap().unwrap();
        node.status.shared_state = false;
        nodes.update(&node, &Writer::agent("node-b")).await.unwrap();
        f.quiet_for(130);
        f.pass().await;
        assert_eq!(f.placed_on().await.as_deref(), Some("node-b"));
        assert!(matches!(
            f.verdict().await,
            Err(NotRecoverable::RootDiskOutOfReach { .. })
        ));
    }

    fn moved(mode: MigrationMode, from: &str, to: &str, says: ReceiverState) -> Migration {
        Resource::new(
            Meta::new(
                ResourceName::parse(MOVE).unwrap(),
                Placement::new("eu", "cell-1"),
            ),
            MigrationSpec {
                instance: GUEST.into(),
                from_node: from.into(),
                to_node: to.into(),
                mode,
                ..Default::default()
            },
            MigrationStatus {
                node: Some(to.into()),
                receiver_state: says,
                ..Default::default()
            },
        )
    }

    /// The source is off and the guest was on its way. Only the destination can say
    /// whether it arrived, and starting it on a third node before that is a second copy.
    #[tokio::test]
    async fn a_guest_that_was_being_sent_waits_for_the_word_of_its_destination() {
        for (says, held) in [
            (ReceiverState::Waiting, true),
            (ReceiverState::Receiving, true),
            (ReceiverState::Holding, true),
            (ReceiverState::Closed, false),
        ] {
            let f = fixture(60, OnNodeLoss::Restart).await;
            let sent = moved(MigrationMode::Live, "node-b", "node-c", says);
            let test = Writer::controller("test");
            f.controller.migrations.create(&sent, &test).await.unwrap();
            f.quiet_for(130);
            f.pass().await;
            let expected = held.then_some("node-b");
            assert_eq!(f.placed_on().await.as_deref(), expected, "{says:?}");
        }
    }

    /// The guest had been handed to a node that is off now, and the migration has no
    /// end yet. If recovery put the guest on the node it came from before the
    /// migration has noted that the other one is off, the migration would take it away
    /// from there again: for good, if that node is heard from in between.
    #[tokio::test]
    async fn a_recovered_guest_is_not_handed_back_to_the_node_it_was_lost_on() {
        let modes = [MigrationMode::Live, MigrationMode::Reboot];
        for (mode, returns) in modes.into_iter().flat_map(|m| [(m, false), (m, true)]) {
            let what = format!("{mode:?}, the lost node returns: {returns}");
            let f = fixture(60, OnNodeLoss::Restart).await;
            let test = Writer::controller("test");
            let (instances, migrations) = (&f.instances, &f.controller.migrations);
            let nodes = &f.controller.nodes;
            let handed = moved(mode, "node-a", "node-b", ReceiverState::Holding);
            migrations.create(&handed, &test).await.unwrap();
            // It was lost before it had said that it has the guest.
            let mut i = instances.get(GUEST).await.unwrap().unwrap();
            i.status.node = None;
            let there = Writer::agent("node-b");
            instances.update(&i, &there).await.unwrap();
            let moving = MigrationController::new(
                instances.clone(),
                migrations.clone(),
                nodes.clone(),
                "cell-1",
            );

            f.quiet_for(130);
            let mut was_on = Vec::new();
            for round in 0..3 {
                f.pass().await;
                // The scheduler, and the node the guest came from is the one with room.
                let mut i = instances.get(GUEST).await.unwrap().unwrap();
                if i.spec.node.is_none() {
                    i.spec.node = Some("node-a".into());
                    i.meta.generation += 1;
                    instances.update(&i, &test).await.unwrap();
                }
                was_on.extend(f.placed_on().await);
                if returns && round == 0 {
                    let mut n = nodes.get(NODE).await.unwrap().unwrap();
                    n.status.last_heartbeat = Timestamp(f.heard + 131 * S);
                    nodes.update(&n, &there).await.unwrap();
                }
                for _ in 0..3 {
                    let m = migrations.get(MOVE).await.unwrap();
                    moving.reconcile(MOVE, m.as_ref()).await.unwrap();
                }
                was_on.extend(f.placed_on().await);
            }
            was_on.dedup();
            let expected: &[&str] = match returns {
                // Heard from again, it goes on with the guest it was handed.
                true => &["node-b"],
                false => &["node-b", "node-a"],
            };
            assert_eq!(was_on, expected, "{what}");
        }
    }

    /// A node that does not fence is never recovered from, however long it has
    /// been quiet — and the guest carries the reason.
    #[tokio::test]
    async fn a_node_that_does_not_fence_leaves_its_guests_where_they_are() {
        let f = fixture(0, OnNodeLoss::Restart).await;
        f.quiet_for(86_400);
        f.pass().await;

        assert_eq!(
            f.placed_on().await.as_deref(),
            Some("node-b"),
            "a guest was moved off a node that never stops its own"
        );
        let Err(why @ ha::NotRecoverable::NodeDoesNotFence { .. }) = f.verdict().await else {
            panic!("the reason a guest was left alone is not answerable");
        };
        assert!(why.to_string().contains("fencing deadline"), "{why}");
    }

    /// A guest whose policy is `leave` costs one read and no writes.
    ///
    /// This is nearly every guest in nearly every cell, so it is the path that
    /// has to be free. A note about a decision nobody asked for would make a
    /// quiet cell noisy on every pass.
    #[tokio::test]
    async fn a_guest_that_did_not_ask_for_this_is_left_alone_and_silently() {
        let f = fixture(60, OnNodeLoss::Leave).await;
        let before = f.instances.get(GUEST).await.unwrap().unwrap().meta.revision;
        f.quiet_for(86_400);
        f.pass().await;

        assert_eq!(f.placed_on().await.as_deref(), Some("node-b"));
        // And nothing was written about it. This is nearly every guest in
        // nearly every cell, so it is the path that has to be free.
        let after = f.instances.get(GUEST).await.unwrap().unwrap();
        assert_eq!(
            after.meta.revision, before,
            "a guest nobody asked to recover was written about anyway"
        );
    }

    /// The machine is off, so it does not matter that its node had read that the
    /// guest stays where it is.
    #[tokio::test]
    async fn a_policy_set_after_the_node_was_lost_counts() {
        let f = fixture(60, OnNodeLoss::Leave).await;
        let mut i = f.instances.get(GUEST).await.unwrap().unwrap();
        i.spec.on_node_loss = OnNodeLoss::Restart;
        i.meta.generation += 1;
        let test = Writer::controller("test");
        f.instances.update(&i, &test).await.unwrap();
        f.quiet_for(130);
        f.confirm(None).await;
        f.pass().await;
        assert_eq!(f.placed_on().await.as_deref(), Some("node-b"));

        f.confirm(Some(&f.heard.to_string())).await;
        f.pass().await;
        assert_eq!(f.placed_on().await, None);
    }

    /// Once unplaced, this controller has nothing more to say.
    ///
    /// Without the guard it would look at an unplaced guest every pass and
    /// write a note about a node it is no longer on.
    #[tokio::test]
    async fn an_unplaced_guest_is_left_to_the_scheduler() {
        let f = fixture(60, OnNodeLoss::Restart).await;
        f.quiet_for(130);
        f.pass().await;
        assert_eq!(f.placed_on().await, None);

        let before = f.instances.get(GUEST).await.unwrap().unwrap();
        f.pass().await;
        let after = f.instances.get(GUEST).await.unwrap().unwrap();
        assert_eq!(
            before.meta.revision, after.meta.revision,
            "a pass over an unplaced guest wrote something"
        );
    }

    /// The controller as it runs, which looks at everything once and then not
    /// again for an hour.
    struct Running {
        guest: TypedStore<InstanceSpec, InstanceStatus>,
        nodes: TypedStore<NodeSpec, NodeStatus>,
        heard: u64,
        _stop: tokio::sync::watch::Sender<bool>,
    }

    /// The node may be quiet for two seconds, and nobody has confirmed anything.
    async fn running() -> Running {
        let f = fixture(2, OnNodeLoss::Restart).await;
        f.confirm(None).await;
        let nodes = f.controller.nodes.clone();
        let controller = f.controller.with_margin(0).with_clock(Timestamp::now);
        let (stop, stopped) = tokio::sync::watch::channel(false);
        tokio::spawn(crate::runner::run(
            Arc::new(controller),
            f.instances.clone(),
            f.store,
            crate::runner::LoopConfig {
                resync: Duration::from_secs(3600),
                ..Default::default()
            },
            crate::metrics::Metrics::new(),
            stopped,
        ));
        Running {
            guest: f.instances,
            nodes,
            heard: f.heard,
            _stop: stop,
        }
    }

    impl Running {
        async fn confirm(&self) {
            let mut n = self.nodes.get(NODE).await.unwrap().unwrap();
            let heard = self.heard.to_string();
            n.meta
                .labels
                .insert(ha::FENCED_HEARTBEAT_LABEL.into(), heard);
            let test = Writer::controller("test");
            self.nodes.update(&n, &test).await.unwrap();
        }

        /// How long after the last heartbeat the guest was taken off its node.
        async fn unplaced_after(&self) -> Option<Duration> {
            for _ in 0..500 {
                let guest = self.guest.get(GUEST).await.unwrap().unwrap();
                if guest.spec.node.is_none() {
                    let now = Timestamp::now().0;
                    return Some(Duration::from_millis(now - self.heard));
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            None
        }
    }

    #[tokio::test]
    async fn a_confirmation_is_acted_on_when_it_is_given() {
        let cell = running().await;
        tokio::time::sleep(Duration::from_millis(2500)).await;
        let guest = cell.guest.get(GUEST).await.unwrap().unwrap();
        assert!(guest.spec.node.is_some());
        cell.confirm().await;
        assert!(cell.unplaced_after().await.is_some());
    }

    /// The rest of the time is waited for, and not the next look at everything.
    #[tokio::test]
    async fn a_confirmation_that_comes_early_counts_when_the_time_is_over() {
        let cell = running().await;
        cell.confirm().await;
        let after = cell.unplaced_after().await.expect("it is unplaced");
        assert!(after >= Duration::from_secs(2), "{after:?}");
    }

    /// Nodes report all the time, and only one that is off is a reason to look.
    #[tokio::test]
    async fn a_report_of_a_node_wakes_nobody() {
        let f = fixture(60, OnNodeLoss::Restart).await;
        let prefix = f.controller.nodes.prefix();
        let related = f.controller.related();
        let nodes = related.iter().find(|r| r.prefix == prefix);
        let nodes = nodes.expect("nodes are watched");
        let wakes = async || {
            let node = f.controller.nodes.get(NODE).await.unwrap().unwrap();
            let bytes = serde_json::to_vec(&node).unwrap();
            (nodes.wake)(crate::runner::Changed {
                name: NODE,
                value: Some(&bytes),
            })
        };
        assert_eq!(wakes().await, Wake::All);
        f.confirm(Some("1")).await;
        assert_eq!(wakes().await, Wake::These(vec![]));
        f.confirm(None).await;
        assert_eq!(wakes().await, Wake::These(vec![]));
    }
}
