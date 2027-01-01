//! The controller's part in a migration: the guard, and the one spec write.
//!
//! Almost nothing about moving a guest is a controller's business. The
//! destination starts a receiver, the source sends, and both report what they
//! can see on their own machine. How they agree on where the guest is, is
//! [`velstra_cloud_model::handover`]. What is here is what neither agent may
//! write for itself:
//!
//! * the finalizer that keeps a live migration from vanishing while the two
//!   sides have not agreed yet. The source sends nothing before it is there;
//! * `instance.spec.node`, at the one moment the source has let go. Earlier
//!   would tell the destination to claim a guest the source still runs, later
//!   would leave a guest nobody is assigned. [`should_reassign`] pins it;
//! * what an operator has confirmed about a dead node, copied onto the
//!   migrations it took part in. On the node that confirmation ends with its
//!   next heartbeat; the other side may be told after that;
//! * that a guest may return to a node it was once taken from, by taking the mark
//!   of that off the guest. See [`handover::is_free_of_the_old_copy`];
//! * the end of a cold move whose destination has gone silent: see [`giving_up`];
//! * the end of a record. One of a move that is over is deleted once it has been kept
//!   long enough, and a deleted one goes when no node has a disk any more that it stands
//!   for. When that is, is [`velstra_cloud_model::migration_record`]'s.
//!
//! It writes no conditions and enforces no deadline. What a migration is doing
//! is [`migration_condition`](velstra_cloud_model::migration::migration_condition),
//! computed when somebody reads one: a *stored* sentence would be worst when it
//! is needed most, with the agent that would have to write it dead. The deadline
//! is kept by the two agents, which are the ones that can end a transfer.
//!
//! A migration that is under way, or finished, costs one read and no write.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex},
};

use tracing::{debug, info, warn};
use velstra_cloud_model::{
    access::Writer,
    ha,
    handover::{self, MIGRATION_FINALIZER},
    meta::Timestamp,
    migration::{Migration, MigrationSpec, MigrationStatus, arrived, should_reassign},
    migration_record::{runs_out_at, waits_for_a_disk},
    resources::{DesiredState, Instance, InstanceSpec, InstanceStatus, Node, NodeSpec, NodeStatus},
};
use velstra_cloud_store::{TypedStore, prefix_for};

use crate::{Related, Result, runner::Reconciler};

/// The name this controller writes under. It appears in a store refusal, so it
/// is the word an operator sees when a write of ours was wrong.
const WHO: &str = "migration";

/// Note what this does **not** hold: a
/// [`StatusWriter`](crate::status::StatusWriter). It has no business writing a
/// migration's status at all, and not carrying the means to is the cheapest way
/// to keep it that way.
pub struct MigrationController {
    instances: TypedStore<InstanceSpec, InstanceStatus>,
    migrations: TypedStore<MigrationSpec, MigrationStatus>,
    nodes: TypedStore<NodeSpec, NodeStatus>,
    cell: String,
    /// Instance name to the migrations that are about it, learned as migrations
    /// are reconciled. Only ever an optimisation — the handover is triggered by
    /// the *instance* changing, and without this the only thing that would
    /// notice is the resync. A migration missing from here is found one resync
    /// later, which costs latency and never correctness.
    watching: Arc<Mutex<BTreeMap<String, BTreeSet<String>>>>,
    /// Since when this process sees that the destination of a cold move is silent.
    silent: Mutex<BTreeMap<String, Timestamp>>,
    sees_silence_for_ms: u64,
}

impl MigrationController {
    pub fn new(
        instances: TypedStore<InstanceSpec, InstanceStatus>,
        migrations: TypedStore<MigrationSpec, MigrationStatus>,
        nodes: TypedStore<NodeSpec, NodeStatus>,
        cell: &str,
    ) -> Self {
        Self {
            instances,
            migrations,
            nodes,
            cell: cell.to_string(),
            watching: Arc::new(Mutex::new(BTreeMap::new())),
            silent: Default::default(),
            sees_silence_for_ms: giving_up::SEEN_SILENT_FOR_MS,
        }
    }

    /// Believe at the first look that a node is silent. For tests in which no time passes.
    pub fn believes_silence_at_once(mut self) -> Self {
        self.sees_silence_for_ms = 0;
        self
    }

    fn forget(&self, name: &str) {
        self.silent.lock().unwrap().remove(name);
        self.watching.lock().unwrap().values_mut().for_each(|set| {
            set.remove(name);
        });
    }

    /// The guard on a live migration. `true` when something was written and the
    /// rest waits for the next pass.
    async fn guard(
        &self,
        name: &str,
        migration: &Migration,
        instance: Option<&Instance>,
    ) -> Result<bool> {
        let wanted = handover::is_transfer(migration)
            && !instance.is_some_and(|i| arrived(migration, i))
            && !migration.meta.is_deleting()
            && migration.status.completed_at.is_none();
        if !wanted || handover::is_guarded(&migration.meta) {
            return Ok(false);
        }
        let mut next = migration.clone();
        next.meta.add_finalizer(MIGRATION_FINALIZER);
        self.migrations
            .update(&next, &Writer::controller(WHO))
            .await?;
        info!(
            migration = name,
            "guarded until both nodes agree where the guest is"
        );
        Ok(true)
    }

    /// Let a deleted migration go once nothing depends on it.
    async fn let_go(
        &self,
        name: &str,
        migration: &Migration,
        instance: Option<&Instance>,
        now: Timestamp,
    ) -> Result<()> {
        let is_told = instance.is_some() && giving_up::is_still_told(migration, now);
        if is_told || !handover::may_forget(migration, instance) {
            return Ok(());
        }
        let source = self.node(migration.source()).await?;
        let destination = self.node(migration.destination()).await?;
        let (from, to) = (source.as_ref(), destination.as_ref());
        if let Some(node) = waits_for_a_disk(migration, instance, from, to, now) {
            debug!(
                migration = name,
                node, "deleted, and kept until that node has nothing left of the guest's disk"
            );
            return Ok(());
        }
        if handover::is_guarded(&migration.meta) {
            let mut next = migration.clone();
            next.meta.remove_finalizer(MIGRATION_FINALIZER);
            self.migrations
                .update(&next, &Writer::controller(WHO))
                .await?;
            return Ok(());
        }
        if migration.meta.finalizers.is_empty() {
            self.migrations
                .delete(name, migration.meta.revision, &Writer::controller(WHO))
                .await?;
            info!(migration = name, "gone");
        }
        Ok(())
    }

    async fn node(&self, id: &str) -> Result<Option<Node>> {
        Ok(self.nodes.get(&format!("nodes/{id}")).await?)
    }

    /// Delete the record of a move that is over once it has been kept long enough.
    async fn clear_away(
        &self,
        name: &str,
        migration: &Migration,
        guest_exists: bool,
        now: Timestamp,
    ) -> Result<()> {
        if runs_out_at(migration, guest_exists).is_none_or(|at| at > now) {
            return Ok(());
        }
        let mut next = migration.clone();
        next.meta.deleted_at = Some(now);
        let who = Writer::controller(WHO);
        self.migrations.update(&next, &who).await?;
        info!(migration = name, "the record of a move that is over goes");
        Ok(())
    }

    /// Copy what an operator has confirmed about a dead node onto the migration.
    ///
    /// For the destination on the instance as well, and there first. The guest is
    /// started again because of what is written here, and if the destination
    /// comes back still running it, the migration may be long gone.
    async fn note_fencing(
        &self,
        name: &str,
        migration: &Migration,
        instance: Option<&Instance>,
    ) -> Result<bool> {
        if migration.status.completed_at.is_some() {
            return Ok(false);
        }
        let is_transfer = handover::is_transfer(migration);
        let mut next = migration.clone();
        for (node, label) in [
            (migration.source(), handover::SOURCE_FENCED_LABEL),
            (migration.destination(), handover::DESTINATION_FENCED_LABEL),
        ] {
            // Nobody waits for the source of a cold move: the guest is on its disk. Its
            // destination may be on its way back until it has had to do with the move.
            let is_asked = is_transfer
                || (label == handover::DESTINATION_FENCED_LABEL
                    && (migration.status.node.is_some()
                        || instance.is_some_and(|i| i.spec.node.as_deref() == Some(node))));
            if !is_asked || next.meta.labels.contains_key(label) {
                continue;
            }
            let Some(node) = self.node(node).await? else {
                continue;
            };
            if let Some(heartbeat) = handover::proven_dead(&node) {
                // A cold move brings nothing to a node before the guest is assigned to
                // it, and then recovery takes it from there.
                if is_transfer
                    && label == handover::DESTINATION_FENCED_LABEL
                    && migration.status.node.is_some()
                    && let Some(instance) = instance
                    && instance.spec.node.as_deref() != Some(migration.destination())
                    && !ha::fenced_from(&instance.meta.labels)
                        .any(|fenced| fenced == migration.destination())
                {
                    let mut marked = instance.clone();
                    ha::mark_fenced_from(&mut marked.meta.labels, migration.destination());
                    self.instances
                        .update(&marked, &Writer::controller(WHO))
                        .await?;
                }
                next.meta
                    .labels
                    .insert(label.to_string(), heartbeat.0.to_string());
            }
        }
        if next.meta.labels == migration.meta.labels {
            return Ok(false);
        }
        warn!(
            migration = name,
            from = migration.source(),
            to = migration.destination(),
            "a node of this migration was fenced; its answer is not waited for any more"
        );
        self.migrations
            .update(&next, &Writer::controller(WHO))
            .await?;
        Ok(true)
    }

    fn wake_me_when(&self, instance: &str, migration: &str) {
        self.watching
            .lock()
            .unwrap()
            .entry(instance.to_string())
            .or_default()
            .insert(migration.to_string());
    }
}

impl Reconciler for MigrationController {
    type Spec = MigrationSpec;
    type Status = MigrationStatus;

    fn name(&self) -> &'static str {
        "migration"
    }

    fn related(&self) -> Vec<Related> {
        // The handover is triggered by the source letting go of the instance,
        // which is a write to the *instance*. Watching only migrations would
        // mean the one moment this controller exists for arrives at resync
        // speed — minutes of a guest belonging to nobody.
        //
        // The nodes of a cold move that waits for one of them are in it as well.
        let woken_by = |kind: &str| {
            let watching = self.watching.clone();
            Related::named(prefix_for(&self.cell, kind), move |name: &str| {
                let watching = watching.lock().unwrap();
                let woken = watching.get(name).into_iter().flatten();
                woken.cloned().collect()
            })
        };
        vec![woken_by("instances"), woken_by("nodes")]
    }

    async fn reconcile(&self, name: &str, object: Option<&Migration>) -> Result<()> {
        self.reconcile_at(name, object, Timestamp::now()).await
    }
}

impl MigrationController {
    async fn reconcile_at(
        &self,
        name: &str,
        object: Option<&Migration>,
        now: Timestamp,
    ) -> Result<()> {
        let Some(migration) = object else {
            self.forget(name);
            return Ok(());
        };
        self.wake_me_when(migration.guest(), name);
        let instance = self.instances.get(migration.guest()).await?;
        if self.guard(name, migration, instance.as_ref()).await?
            || self
                .note_fencing(name, migration, instance.as_ref())
                .await?
        {
            // Written, and that write brings this migration back here.
            return Ok(());
        }

        // After the fencing of the destination has been looked for, so that a mark
        // made because of it is not taken off for what it said before.
        if let Some(instance) = &instance
            && handover::is_free_of_the_old_copy(migration, instance)
        {
            let mut next = instance.clone();
            ha::unmark_fenced_from(&mut next.meta.labels, migration.destination());
            self.instances
                .update(&next, &Writer::controller(WHO))
                .await?;
            info!(
                migration = name,
                instance = %instance.meta.name,
                to = migration.destination(),
                "nothing old is left of this guest where it was once fenced from; it may be \
                 moved there"
            );
            return Ok(());
        }

        if let Some(instance) = &instance
            && self.give_up(name, migration, instance, now).await?
        {
            return Ok(());
        }

        if let Some(instance) = &instance {
            let dead_source = handover::taken_from_a_dead_source(migration, instance);
            if dead_source || should_reassign(migration, instance) {
                let mut next = instance.clone();
                next.spec.node = Some(migration.destination().to_string());
                // A spec change no agent can notice is not a spec change: the
                // destination compares generations to know there is something new
                // for it.
                next.meta.generation += 1;
                ha::unmark_fenced_from(&mut next.meta.labels, migration.destination());
                if instance.spec.desired_state == DesiredState::Running {
                    // From here until that node reports, nothing else says that
                    // this guest was running.
                    next.meta.labels.insert(
                        handover::HANDED_OVER_LABEL.to_string(),
                        migration.destination().to_string(),
                    );
                }
                if dead_source {
                    ha::mark_fenced_from(&mut next.meta.labels, migration.source());
                }
                // The compare-and-swap is the whole race protocol. Two controllers
                // holding the same copy produce one handover and one retry, and the
                // retry finds an instance that needs none.
                self.instances
                    .update(&next, &Writer::controller(WHO))
                    .await?;
                info!(
                    migration = name,
                    instance = %instance.meta.name,
                    from = migration.source(),
                    to = migration.destination(),
                    dead_source,
                    "the instance is now assigned to the destination"
                );
                return Ok(());
            }
        }

        if migration.meta.is_deleting() {
            return self.let_go(name, migration, instance.as_ref(), now).await;
        }

        if instance.as_ref().is_some_and(|i| arrived(migration, i)) {
            // Nothing more can happen to it; stop waking it when its instance
            // moves.
            self.forget(name);
        }
        self.clear_away(name, migration, instance.is_some(), now)
            .await
    }
}

mod giving_up;

#[cfg(test)]
mod giving_up_tests;

#[cfg(test)]
mod record_tests;

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use velstra_cloud_model::{
        ha::FENCED_HEARTBEAT_LABEL,
        meta::{Meta, Placement, ResourceName, Revision, Timestamp},
        migration::MigrationMode,
        resources::{Instance, InstanceState, Resource},
    };
    use velstra_cloud_store::{MemoryStore, Store};

    use super::*;

    const MIGRATION: &str = "projects/p1/migrations/m1";
    const INSTANCE: &str = "projects/p1/instances/i1";

    struct Fixture {
        raw: Arc<MemoryStore>,
        instances: TypedStore<InstanceSpec, InstanceStatus>,
        migrations: TypedStore<MigrationSpec, MigrationStatus>,
    }

    fn fixture() -> (Fixture, MigrationController) {
        let raw = Arc::new(MemoryStore::new());
        let f = Fixture {
            instances: TypedStore::new(raw.clone(), "cell-1", "instances"),
            migrations: TypedStore::new(raw.clone(), "cell-1", "migrations"),
            raw: raw.clone(),
        };
        let controller = MigrationController::new(
            f.instances.clone(),
            f.migrations.clone(),
            TypedStore::new(raw.clone(), "cell-1", "nodes"),
            "cell-1",
        );
        (f, controller)
    }

    impl Fixture {
        /// A guest running on `on`, assigned there — the state a migration is
        /// asked for from.
        async fn instance(&self, on: &str) {
            let i = Resource::new(
                Meta::new(
                    ResourceName::parse(INSTANCE).unwrap(),
                    Placement::new("eu", "cell-1"),
                ),
                InstanceSpec {
                    start_order: 0,
                    machine_type: None,
                    start_delay_s: 0,
                    on_node_loss: Default::default(),
                    console: false,
                    devices: Vec::new(),
                    vcpus: 2,
                    memory_mib: 4096,
                    node: Some(on.to_string()),
                    ..Default::default()
                },
                InstanceStatus {
                    running_size: None,
                    hypervisor: None,
                    console_tail: String::new(),
                    console_bytes: 0,
                    devices: Vec::new(),
                    cpu: None,
                    observed_generation: 1,
                    state: InstanceState::Running,
                    node: Some(on.to_string()),
                    ..Default::default()
                },
            );
            self.instances
                .create(
                    &i,
                    &velstra_cloud_model::access::Writer::controller("migration"),
                )
                .await
                .unwrap();
        }

        async fn migration(&self, from: &str, to: &str) -> Migration {
            let m = Resource::new(
                Meta::new(
                    ResourceName::parse(MIGRATION).unwrap(),
                    Placement::new("eu", "cell-1"),
                ),
                MigrationSpec {
                    instance: INSTANCE.into(),
                    from_node: from.into(),
                    to_node: to.into(),
                    mode: MigrationMode::Live,
                    ..Default::default()
                },
                MigrationStatus::default(),
            );
            self.migrations
                .create(
                    &m,
                    &velstra_cloud_model::access::Writer::controller("migration"),
                )
                .await
                .unwrap();
            self.reload_migration().await
        }

        /// Let the controller do everything it has to do about it.
        async fn settle(&self, controller: &MigrationController) {
            for _ in 0..4 {
                let m = self.migrations.get(MIGRATION).await.unwrap();
                controller.reconcile(MIGRATION, m.as_ref()).await.unwrap();
            }
        }

        async fn cancel(&self) {
            let mut m = self.reload_migration().await;
            m.meta.deleted_at = Some(Timestamp::now());
            self.migrations
                .update(&m, &Writer::controller("api"))
                .await
                .unwrap();
        }

        async fn reload_migration(&self) -> Migration {
            self.migrations.get(MIGRATION).await.unwrap().unwrap()
        }

        async fn reload_instance(&self) -> Instance {
            self.instances.get(INSTANCE).await.unwrap().unwrap()
        }

        /// The source reports that the guest is no longer on it — the one event
        /// the handover waits for, written by the party that can see it.
        async fn source_lets_go(&self) {
            let mut i = self.reload_instance().await;
            i.status.node = None;
            i.status.state = InstanceState::Unknown;
            self.instances
                .update(&i, &Writer::agent("node-a"))
                .await
                .expect("the owning node reporting that it let go");
        }

        /// The destination claims the migration, as an agent does when it starts
        /// a receiver.
        async fn destination_claims(&self, node: &str) {
            let mut m = self.reload_migration().await;
            m.status.node = Some(node.to_string());
            m.status.receiver_url = Some("tcp:10.0.0.2:9000".into());
            m.status.receiver_ready = true;
            self.migrations
                .update(&m, &Writer::agent(node))
                .await
                .expect("the assignee claiming an object nobody holds");
        }

        /// A node that was last heard at `heard`, and what an operator has put on
        /// it since.
        async fn node(&self, id: &str, heard: u64, confirmed: Option<&str>) {
            let nodes: TypedStore<NodeSpec, NodeStatus> =
                TypedStore::new(self.raw.clone(), "cell-1", "nodes");
            let name = format!("nodes/{id}");
            let test = Writer::controller("test");
            let mut node = match nodes.get(&name).await.unwrap() {
                Some(node) => node,
                None => {
                    let meta = Meta::new(
                        ResourceName::parse(&name).unwrap(),
                        Placement::new("eu", "cell-1"),
                    );
                    let status = NodeStatus {
                        last_heartbeat: Timestamp(heard),
                        ..Default::default()
                    };
                    let node = Resource::new(meta, NodeSpec::default(), status);
                    nodes.create(&node, &test).await.unwrap();
                    nodes.get(&name).await.unwrap().unwrap()
                }
            };
            node.meta.labels.remove(FENCED_HEARTBEAT_LABEL);
            if let Some(confirmed) = confirmed {
                let label = FENCED_HEARTBEAT_LABEL.to_string();
                node.meta.labels.insert(label, confirmed.to_string());
            }
            nodes.update(&node, &test).await.unwrap();
        }

        async fn revision(&self) -> Revision {
            self.raw.revision().await.unwrap()
        }
    }

    #[tokio::test]
    async fn the_assignment_moves_only_after_the_source_has_let_go() {
        // The failure this prevents is the worst one in the whole dance: the
        // destination is told to claim a guest that is still running on the
        // source, and for a moment two hypervisors believe they have it.
        let (f, controller) = fixture();
        f.instance("node-a").await;
        f.migration("node-a", "node-b").await;

        f.settle(&controller).await;
        assert_eq!(
            f.reload_instance().await.spec.node.as_deref(),
            Some("node-a"),
            "the instance was handed over while the source still had the guest"
        );

        f.source_lets_go().await;
        let m = f.reload_migration().await;
        let before = f.reload_instance().await;
        controller.reconcile(MIGRATION, Some(&m)).await.unwrap();

        let handed_over = f.reload_instance().await;
        assert_eq!(handed_over.spec.node.as_deref(), Some("node-b"));
        assert_eq!(
            handed_over.meta.generation,
            before.meta.generation + 1,
            "a spec change no agent can notice is not a spec change"
        );
    }

    #[tokio::test]
    async fn a_migration_that_has_already_moved_the_assignment_moves_nothing_again() {
        let (f, controller) = fixture();
        f.instance("node-a").await;
        f.migration("node-a", "node-b").await;
        f.source_lets_go().await;
        f.settle(&controller).await;

        let generation = f.reload_instance().await.meta.generation;
        controller
            .reconcile(MIGRATION, Some(&f.reload_migration().await))
            .await
            .unwrap();
        assert_eq!(
            f.reload_instance().await.meta.generation,
            generation,
            "the handover was performed twice, and every agent was told to redo its work"
        );
    }

    #[tokio::test]
    async fn a_finished_migration_costs_nothing_to_look_at_again() {
        // The property that makes the resync affordable. A settled cell that
        // writes once per object per pass is a cell whose store load grows with
        // its size, for no information at all — and since what a migration is
        // doing is computed when somebody reads it, an arrived one gives this
        // controller nothing to do on any pass, including the first.
        let (f, controller) = fixture();
        f.instance("node-b").await;
        f.migration("node-a", "node-b").await;

        for pass in 1..=2 {
            let revision = f.revision().await;
            controller
                .reconcile(MIGRATION, Some(&f.reload_migration().await))
                .await
                .unwrap();
            assert_eq!(
                f.revision().await,
                revision,
                "pass {pass} over a finished migration wrote something"
            );
        }
    }

    #[tokio::test]
    async fn a_migration_that_ran_out_of_time_is_left_entirely_alone() {
        // The deadline belongs to the VMM doing the sending, and what the
        // migration *says* about it is computed on read. There is nothing here
        // to enforce and nothing to write down — and above all nothing to
        // repair: under pre-copy the source still has the guest, so a timeout
        // that moved anything would be the one thing worse than the timeout.
        let (f, controller) = fixture();
        f.instance("node-a").await;
        let mut m = f.migration("node-a", "node-b").await;
        // Created an hour ago with a one-minute budget: a transfer that was
        // never going to converge.
        m.meta.created_at = Timestamp(Timestamp::now().0 - 3_600_000);
        m.spec.timeout_s = 60;
        m.meta.generation += 1;
        f.migrations
            .update(&m, &Writer::controller("test"))
            .await
            .unwrap();
        f.settle(&controller).await;

        let revision = f.revision().await;
        controller
            .reconcile(MIGRATION, Some(&f.reload_migration().await))
            .await
            .unwrap();
        assert_eq!(
            f.revision().await,
            revision,
            "an overdue migration was written to"
        );

        let instance = f.reload_instance().await;
        assert_eq!(instance.spec.node.as_deref(), Some("node-a"));
        assert_eq!(instance.status.node.as_deref(), Some("node-a"));
        assert_eq!(instance.status.state, InstanceState::Running);
    }

    #[tokio::test]
    async fn the_guard_is_all_the_controller_writes_on_a_migration() {
        // The destination owns this object's status from the moment it claims
        // it. The controller puts the guard on, once, before anything is sent.
        let (f, controller) = fixture();
        f.instance("node-a").await;
        f.migration("node-a", "node-b").await;
        f.settle(&controller).await;
        assert!(
            f.reload_migration()
                .await
                .meta
                .has_finalizer(MIGRATION_FINALIZER)
        );
        f.destination_claims("node-b").await;

        let revision = f.revision().await;
        f.settle(&controller).await;
        assert_eq!(
            f.revision().await,
            revision,
            "the controller wrote a status the destination agent owns"
        );

        // ...and the spec write it *does* own still happens.
        f.source_lets_go().await;
        f.settle(&controller).await;
        assert_eq!(
            f.reload_instance().await.spec.node.as_deref(),
            Some("node-b"),
            "the handover stopped happening because the destination had claimed the migration"
        );
    }

    /// A node nobody hears may run the guest. Its answer is only done without once
    /// an operator has said, for exactly its last heartbeat, that it is off.
    #[tokio::test]
    async fn a_silent_node_is_waited_for_until_it_is_confirmed_to_be_off() {
        const HEARD: u64 = 1_800_000_000_000;
        let fenced = [
            ("node-a", handover::SOURCE_FENCED_LABEL),
            ("node-b", handover::DESTINATION_FENCED_LABEL),
        ];
        for (silent, label) in fenced {
            let (f, controller) = fixture();
            f.instance("node-a").await;
            f.migration("node-a", "node-b").await;
            f.settle(&controller).await;
            f.destination_claims("node-b").await;
            let earlier = (HEARD - 1).to_string();
            for confirmed in [None, Some(earlier.as_str()), Some("yes")] {
                f.node(silent, HEARD, confirmed).await;
                f.settle(&controller).await;
                let labels = f.reload_migration().await.meta.labels;
                assert!(!labels.contains_key(label), "{silent}: {confirmed:?}");
                let guest = f.reload_instance().await;
                assert_eq!(guest.spec.node.as_deref(), Some("node-a"));
                assert_eq!(ha::fenced_from(&guest.meta.labels).count(), 0);
            }

            f.node(silent, HEARD, Some(&HEARD.to_string())).await;
            f.settle(&controller).await;
            let labels = f.reload_migration().await.meta.labels;
            assert!(labels.contains_key(label), "{silent} is confirmed");
        }
    }

    #[tokio::test]
    async fn a_migration_cancelled_before_anything_was_sent_goes_when_the_source_says_so() {
        let (f, controller) = fixture();
        f.instance("node-a").await;
        f.migration("node-a", "node-b").await;
        f.settle(&controller).await;
        f.cancel().await;
        f.settle(&controller).await;
        assert!(
            f.migrations.get(MIGRATION).await.unwrap().is_some(),
            "the source may be about to begin, and has not said that it will not"
        );

        let mut i = f.reload_instance().await;
        i.status.transfer = Some(handover::GuestTransfer {
            migration: f.reload_migration().await.meta.uid,
            state: handover::TransferState::Stayed,
            since: Timestamp::now(),
        });
        f.instances
            .update(&i, &Writer::agent("node-a"))
            .await
            .unwrap();
        f.settle(&controller).await;

        assert!(f.migrations.get(MIGRATION).await.unwrap().is_none());
        assert_eq!(
            f.reload_instance().await.spec.node.as_deref(),
            Some("node-a")
        );
    }

    #[tokio::test]
    async fn a_cancelled_migration_that_had_landed_still_moves_the_assignment() {
        // The source lets go only of a guest the destination has said it holds.
        // Forgetting the migration then would leave the guest assigned to the
        // node it left, and that node would start it a second time.
        let (f, controller) = fixture();
        f.instance("node-a").await;
        f.migration("node-a", "node-b").await;
        f.settle(&controller).await;
        f.destination_claims("node-b").await;
        f.source_lets_go().await;
        f.cancel().await;
        f.settle(&controller).await;

        assert_eq!(
            f.reload_instance().await.spec.node.as_deref(),
            Some("node-b")
        );
    }

    #[tokio::test]
    async fn a_migration_whose_instance_does_not_exist_is_not_a_failure_here() {
        // Objects in a level-triggered system arrive in any order, and one that
        // names something that is not there yet is ordinary. Saying so is the
        // read path's job — `migration_condition` answers `NoSuchInstance` —
        // and backing this object off would only delay the pass that finds it.
        let (f, controller) = fixture();
        f.migration("node-a", "node-b").await;
        f.settle(&controller).await;
        let revision = f.revision().await;
        f.settle(&controller).await;
        assert_eq!(f.revision().await, revision);
    }

    #[tokio::test]
    async fn an_object_that_is_already_gone_is_not_an_error() {
        let (_, controller) = fixture();
        controller.reconcile(MIGRATION, None).await.unwrap();
    }
}
