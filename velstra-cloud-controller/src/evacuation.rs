//! Emptying a node that has been asked to give up its guests.
//!
//! `schedulable: false` says "nothing new here". `evacuate: true` says "and
//! none of the old either". They are separate fields because they are separate
//! intentions: an operator taking a machine out for an hour wants the first
//! without the second, and conflating them would move a fleet for a reboot.
//!
//! ## What this creates, and what it does not
//!
//! One `Migration` per guest that can move. Nothing else — the migration
//! machinery already knows how to move a guest, and a second path that also
//! moved guests would be a second set of rules about when that is safe.
//!
//! A guest that cannot move is left where it is. Some never can: one holding a
//! passed-through device is bound to that machine. A node that refused to drain
//! the rest because of it would be worse than one that moves what it can and
//! leaves the reason answerable at the node's `:explainMaintenance`.
//!
//! ## Level-triggered, like everything else
//!
//! Every pass asks the same question — "which guests are still here, and where
//! could each go" — and creates what is missing. A guest with a migration
//! already in flight is not offered again, so a controller that dies mid-pass
//! computes the same list next time minus what already happened. One that is
//! finished says nothing about today: the guest may be on this node again. Turning
//! `evacuate` off stops further moves; it does not bring anything back, because
//! a migration that has started is a thing to see through rather than a state
//! to unwind.

use std::collections::BTreeSet;

use tracing::{info, warn};
use velstra_cloud_model::{
    access::Writer,
    handover::{is_open, may_be_open},
    meta::{Meta, ResourceName},
    migration::{
        Handover, MigrationMode, MigrationSpec, MigrationStatus, evacuate, out_of_service,
    },
    reconcile::Footprint,
    resources::{
        Instance, InstanceSpec, InstanceState, InstanceStatus, Node, NodeSpec, NodeStatus, Resource,
    },
    room::with_promises,
    unread::Told,
};
use velstra_cloud_store::TypedStore;

use crate::{
    Result,
    rollout::may_run_on,
    runner::Reconciler,
    scheduler::read,
    segments::{Disks, Wires, footprint_of},
};

const WHO: &str = "evacuation";

pub struct EvacuationController {
    instances: TypedStore<InstanceSpec, InstanceStatus>,
    nodes: TypedStore<NodeSpec, NodeStatus>,
    migrations: TypedStore<MigrationSpec, MigrationStatus>,
    /// So a guest is not handed to a first-hop node whose segments its range
    /// overlaps — the same rule the scheduler applies. See [`Footprint`].
    wires: Wires,
    disks: Disks,
    /// Read only to turn an image's name into the name its bytes are filed
    /// under. The aggregate itself still comes from the nodes.
    images: TypedStore<
        velstra_cloud_model::resources::ImageSpec,
        velstra_cloud_model::resources::ImageStatus,
    >,
    /// The cell's maintenance windows. A window with `drain` set says the same
    /// thing `spec.evacuate` says, for a stretch of time somebody chose in
    /// advance — and it says it without writing that field, so the operator
    /// goes on being its only writer and a window that closes takes nothing of
    /// theirs with it.
    windows: Option<
        TypedStore<
            velstra_cloud_model::maintenance::MaintenanceWindowSpec,
            velstra_cloud_model::maintenance::MaintenanceWindowStatus,
        >,
    >,
}

impl EvacuationController {
    pub fn new(
        instances: TypedStore<InstanceSpec, InstanceStatus>,
        nodes: TypedStore<NodeSpec, NodeStatus>,
        migrations: TypedStore<MigrationSpec, MigrationStatus>,
        images: TypedStore<
            velstra_cloud_model::resources::ImageSpec,
            velstra_cloud_model::resources::ImageStatus,
        >,
    ) -> Self {
        Self {
            wires: Wires::beside(&instances),
            disks: Disks::beside(&instances),
            instances,
            nodes,
            migrations,
            images,
            windows: None,
        }
    }

    /// Give this controller the cell's maintenance windows.
    pub fn with_maintenance(
        mut self,
        windows: TypedStore<
            velstra_cloud_model::maintenance::MaintenanceWindowSpec,
            velstra_cloud_model::maintenance::MaintenanceWindowStatus,
        >,
    ) -> Self {
        self.windows = Some(windows);
        self
    }

    /// Create the migration that takes this guest off `node`.
    async fn ask_for(
        &self,
        node: &Node,
        migration: ResourceName,
        handover: Handover,
    ) -> Result<()> {
        let asked = Resource::new(
            Meta::new(migration, node.meta.placement.clone()),
            MigrationSpec {
                instance: handover.instance,
                from_node: node.meta.name.id().to_string(),
                to_node: handover.to_node,
                // Live, because emptying a node is maintenance and the
                // point of maintenance is that nobody notices. A guest
                // that cannot move live is one of the stranded ones,
                // with the reason on it.
                mode: MigrationMode::Live,
                ..MigrationSpec::default()
            },
            MigrationStatus::default(),
        );
        let (node, instance) = (&node.meta.name, &asked.spec.instance);
        match self
            .migrations
            .create(&asked, &Writer::controller(WHO))
            .await
        {
            Ok(_) => info!(
                %node,
                %instance,
                to = %asked.spec.to_node,
                "moving a guest off a node being emptied"
            ),
            // Somebody took the name since the list was read. If that is another
            // controller asking for the same move, the guest is on its way; if not,
            // the next pass finds the next name.
            Err(e) if is_taken(&e) => warn!(
                %node,
                %instance,
                migration = %asked.meta.name,
                "not moved in this pass: somebody else created its migration first"
            ),
            Err(e) => return Err(e.into()),
        }
        Ok(())
    }

    /// Whether an open window is asking this node to empty right now.
    ///
    /// `false` when the windows cannot be read. A failed read must not start
    /// moving a fleet: the cost of missing a drain is that it happens on the
    /// next pass, and the cost of inventing one is a night of migrations
    /// nobody asked for.
    async fn window_is_draining(&self, node: &str) -> bool {
        let Some(store) = &self.windows else {
            return false;
        };
        match store.list().await {
            Ok(all) => velstra_cloud_model::maintenance::draining(
                node,
                &all.iter()
                    .map(crate::scheduler::window_view)
                    .collect::<Vec<_>>(),
                velstra_cloud_model::meta::Timestamp::now(),
            ),
            Err(e) => {
                warn!(error = %e, node, "could not read this cell's maintenance windows");
                false
            }
        }
    }
}

/// The name for the migration that empties one guest off one node.
///
/// Derived from the guest and the node it is leaving, so two controllers on the
/// same pass ask for the *same* object and the second one's create is refused
/// as a duplicate. A random name would give one guest two transfers, and the
/// loser of that race is a machine nobody can account for.
///
/// A finished migration stays where it is, and a guest may leave the same node
/// more than once. So the first name nobody has is taken, and that is the same one
/// for everybody who read the same list.
fn migration_name(guest: &Instance, from: &str, taken: &BTreeSet<String>) -> Option<ResourceName> {
    let project = guest.meta.name.parent()?;
    let first = format!("{project}/migrations/{}-off-{from}", guest.meta.name.id());
    let later = (2..).map(|n| format!("{first}-{n}"));
    let name = std::iter::once(first.clone())
        .chain(later)
        .find(|name| !taken.contains(name))?;
    ResourceName::parse(&name).ok()
}

impl Reconciler for EvacuationController {
    type Spec = NodeSpec;
    type Status = NodeStatus;

    fn name(&self) -> &'static str {
        "evacuation"
    }

    async fn reconcile(&self, name: &str, object: Option<&Node>) -> Result<()> {
        let Some(node) = object else {
            return Ok(());
        };
        if node.meta.is_deleting() {
            return Ok(());
        }
        let here = node.meta.name.id().to_string();
        // Not asked to. Nearly every node in nearly every cell takes this path,
        // so the field is read first and the windows only when it is unset —
        // one read and no writes for a cell where nothing is being emptied.
        if !node.spec.evacuate && !self.window_is_draining(&here).await {
            return Ok(());
        }

        // In this order: see [`with_promises`].
        let migrations = self.migrations.list_accounted().await?;
        let all = self.instances.list_accounted().await?;
        // Nothing moves a guest nobody can read: which node could take it is not
        // known, and its own node touches it no more than this does. The node
        // says so on itself, a rollout says it on the machine's row, and there
        // is an alert for the object.
        for guest in all.unreadable.iter().filter(|g| may_run_on(g, &here)) {
            warn!(
                node = %name,
                instance = %guest,
                "a guest cannot be moved off a node being emptied: it cannot be read"
            );
        }
        let mine: Vec<&Instance> = all
            .objects
            .iter()
            .filter(|i| {
                i.status.node.as_deref() == Some(here.as_str())
                    && i.status.state == InstanceState::Running
                    && !i.meta.is_deleting()
            })
            .collect();
        if mine.is_empty() {
            return Ok(());
        }

        // What an earlier pass sent there, or somebody else did, is not room.
        let nodes = with_promises(self.nodes.list().await?, read(&all), read(&migrations));
        let others: Vec<&Node> = nodes
            .iter()
            .filter(|n| n.meta.name.id() != here && !n.meta.is_deleting())
            .collect();

        // Which nodes hold which image, added up from what each node reports
        // about itself. Never the image collection: which nodes hold a copy is
        // an aggregate, and an aggregate is not a fact anybody owns.
        // Through the image object, because a node files bytes under their
        // digest and an object's name is a name. Comparing the two directly
        // answered "nobody has it" for every image, and an evacuation then moved
        // nothing at all — the machine stayed full with the window open.
        let images = self.images.list().await?;
        let cached = |image: &str| {
            images
                .iter()
                .find(|i| i.meta.name.to_string() == image)
                .and_then(|i| velstra_cloud_model::images::stored_name(&i.spec.digest))
                .map(|stored| velstra_cloud_model::resources::nodes_holding(&stored, &nodes))
                .unwrap_or_default()
        };

        let mut moving: Vec<String> = migrations
            .objects
            .iter()
            .filter(|m| is_open(m))
            .map(|m| m.guest().to_string())
            .collect();
        // A guest an unreadable migration may be about may be on its way
        // already, and a second one would send it twice.
        let names = mine.iter().map(|i| i.meta.name.to_string());
        moving.extend(names.filter(|guest| {
            migrations
                .unreadable
                .iter()
                .filter(|m| may_be_open(m))
                .any(|m| match m.text("spec/instance") {
                    Told::Is(instance) => instance == guest,
                    Told::Nothing => false,
                    Told::Unknown => m.is_beside(guest),
                })
        }));

        let wires = self.wires.read_for(others.iter().copied()).await?;
        let segments = wires.segments(&migrations, &all, &nodes);
        let disks = self.disks.read().await?;
        // A guest whose own port, subnet or network cannot be read stays: which range it
        // brings to another node is not known. The same for its volumes, and which nodes
        // reach them. The others go.
        let mut footprints = std::collections::BTreeMap::new();
        for guest in &mine {
            let footprint = footprint_of(&segments, guest).and_then(|footprint| {
                let tied = disks.tied(guest)?;
                Ok(Footprint { tied, ..footprint })
            });
            match footprint {
                Ok(footprint) => {
                    footprints.insert(guest.meta.name.to_string(), footprint);
                }
                Err(why) => warn!(node = %name, instance = %guest.meta.name, %why, "not moved"),
            }
        }
        let mine: Vec<&Instance> = mine
            .into_iter()
            .filter(|guest| footprints.contains_key(&guest.meta.name.to_string()))
            .collect();
        let brings = |guest: &Instance| -> Footprint {
            let name = guest.meta.name.to_string();
            footprints.get(&name).cloned().unwrap_or_default()
        };

        // A failed read fails the pass here too: a guest that waits for the next one
        // is better off than one on a machine about to be switched off.
        let now = velstra_cloud_model::meta::Timestamp::now();
        let closed = match &self.windows {
            Some(windows) => crate::scheduler::closed_by(&windows.list_accounted().await?, now),
            None => Vec::new(),
        };
        let out = |to: &Node| out_of_service(to, &closed, now);

        let (going, stranded) = evacuate(node, &mine, &others, &cached, &moving, &brings, &out);

        let known = migrations.objects.iter().map(|m| m.meta.name.to_string());
        let unread = migrations.unreadable.iter().map(|m| m.name.clone());
        let taken: BTreeSet<String> = known.chain(unread).collect();
        for handover in going {
            let guest = mine
                .iter()
                .find(|guest| guest.meta.name.to_string() == handover.instance);
            let Some(migration) = guest.and_then(|guest| migration_name(guest, &here, &taken))
            else {
                warn!(node = %name, instance = %handover.instance, "no name for its migration");
                continue;
            };
            self.ask_for(node, migration, handover).await?;
        }

        for stuck in stranded {
            // Said once per pass rather than written onto the guest: the agent
            // on this node owns that status, and `:explainMaintenance` answers
            // the same question on demand and cannot go stale. Not
            // `:explainMigration`: a move somebody asks for may go to a node
            // this one passes over.
            warn!(
                node = %name,
                instance = %stuck.instance,
                refused_by = stuck.refusals.len(),
                "a guest cannot be moved off a node being emptied; ask :explainMaintenance of the node why"
            );
        }
        Ok(())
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

#[cfg(test)]
mod cell_tests;

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use velstra_cloud_model::{
        meta::{Condition, Placement, Timestamp, set_condition},
        resources::{Capacity, NodeStatus},
    };
    use velstra_cloud_store::{MemoryStore, Store};

    use super::*;

    struct Fixture {
        nodes: TypedStore<NodeSpec, NodeStatus>,
        migrations: TypedStore<MigrationSpec, MigrationStatus>,
        windows: TypedStore<
            velstra_cloud_model::maintenance::MaintenanceWindowSpec,
            velstra_cloud_model::maintenance::MaintenanceWindowStatus,
        >,
        controller: EvacuationController,
    }

    /// A machine that takes guests, or one that is being emptied of them.
    pub(super) fn a_node(id: &str, evacuating: bool, memory_mib: u64) -> Node {
        let mut n: Node = Resource::new(
            Meta::new(
                ResourceName::parse(&format!("nodes/{id}")).unwrap(),
                Placement::new("eu", "cell-1"),
            ),
            NodeSpec {
                roles: vec![],
                evacuate: evacuating,
                vcpu_overcommit: 0,
                fence_after_s: 0,
                schedulable: !evacuating,
                labels: vec![],
                cpu_baseline: None,
                gateway: false,
                wanted: None,
            },
            NodeStatus {
                // Both machines on one state directory. Emptying a node is
                // only possible where a guest can leave its machine at all,
                // and what happens when it cannot has its own test below.
                shared_state: true,
                vmm: "qemu".into(),
                hypervisor: Some(velstra_cloud_model::hypervisor::NodeHypervisor {
                    version: "11.1.2".into(),
                    machine_types: vec!["pc-i440fx-11.1".into()],
                    ..Default::default()
                }),
                fetching: Vec::new(),
                capacity: Capacity {
                    vcpus: 32,
                    memory_mib,
                    disk_gib: 1000,
                    numa_free_mib: vec![memory_mib],
                    hugepages_1gi: 0,
                },
                agent_version: "1.0.0".into(),
                last_heartbeat: Timestamp::now(),
                // Both hold the image, so the move is not refused for a
                // reason this check is not about.
                images: vec![
                    "sha256-392d11b010cde76dc82ebe107aa399feff105625fd332b1ba58624426fcba7ca"
                        .into(),
                ],
                cpu: Some(velstra_cloud_model::cpu::NodeCpu {
                    arch: "x86_64".into(),
                    flags: ["sse4_2"].iter().map(|s| s.to_string()).collect(),
                    presents: "host".into(),
                    presented_flags: ["sse4_2"].iter().map(|s| s.to_string()).collect(),
                    can_mask: true,
                    ..Default::default()
                }),
                ..Default::default()
            },
        );
        set_condition(&mut n.status.conditions, Condition::ready(1));
        n
    }

    /// A guest running on `on`.
    pub(super) fn a_guest(id: &str, on: &str, memory_mib: u64) -> Instance {
        let mut i: Instance = Resource::new(
            Meta::new(
                ResourceName::parse(&format!("projects/p1/instances/{id}")).unwrap(),
                Placement::new("eu", "cell-1"),
            ),
            InstanceSpec {
                node: Some(on.into()),
                vcpus: 2,
                memory_mib,
                image: "projects/p1/images/sha256-abc".into(),
                root_disk_gib: 20,
                ..Default::default()
            },
            InstanceStatus {
                state: InstanceState::Running,
                node: Some(on.into()),
                hypervisor: Some(velstra_cloud_model::hypervisor::GuestHypervisor {
                    version: "11.1.2".into(),
                    machine_type: "pc-i440fx-11.1".into(),
                }),
                cpu: Some(velstra_cloud_model::cpu::GuestCpu {
                    model: "host".into(),
                    arch: "x86_64".into(),
                    flags: ["sse4_2"].iter().map(|s| s.to_string()).collect(),
                }),
                ..Default::default()
            },
        );
        i.status.observed_generation = i.meta.generation;
        i
    }

    /// The image every guest here runs from, which every node here holds.
    pub(super) async fn the_image(
        store: &Arc<dyn Store>,
    ) -> TypedStore<
        velstra_cloud_model::resources::ImageSpec,
        velstra_cloud_model::resources::ImageStatus,
    > {
        // The image object itself, because the aggregate is now taken through it:
        // a node files bytes under their digest, and the name is a name.
        let images: TypedStore<
            velstra_cloud_model::resources::ImageSpec,
            velstra_cloud_model::resources::ImageStatus,
        > = TypedStore::new(store.clone(), "cell-1", "images");
        images
            .create(
                &velstra_cloud_model::resources::Image::new(
                    Meta::new(
                        "projects/p1/images/sha256-abc".parse().unwrap(),
                        Placement::new("eu", "cell-1"),
                    ),
                    velstra_cloud_model::resources::ImageSpec {
                        digest: "sha256:392d11b010cde76dc82ebe107aa399feff105625fd332b1ba58624426fcba7ca".into(),
                        ..Default::default()
                    },
                    Default::default(),
                ),
                &velstra_cloud_model::Writer::controller("test"),
            )
            .await
            .unwrap();
        images
    }

    async fn fixture(evacuating: bool, guest_holds_device: bool) -> Fixture {
        let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let instances: TypedStore<InstanceSpec, InstanceStatus> =
            TypedStore::new(store.clone(), "cell-1", "instances");
        let nodes: TypedStore<NodeSpec, NodeStatus> =
            TypedStore::new(store.clone(), "cell-1", "nodes");
        let migrations: TypedStore<MigrationSpec, MigrationStatus> =
            TypedStore::new(store.clone(), "cell-1", "migrations");

        for (id, evac) in [("node-a", evacuating), ("node-b", false)] {
            let n = a_node(id, evac, 65536);
            nodes.create(&n, &Writer::controller("test")).await.unwrap();
        }
        let mut i = a_guest("i1", "node-a", 4096);
        if guest_holds_device {
            i.status.devices = vec!["0000:41:00.0".into()];
        }
        instances
            .create(&i, &Writer::controller("test"))
            .await
            .unwrap();

        let windows: TypedStore<
            velstra_cloud_model::maintenance::MaintenanceWindowSpec,
            velstra_cloud_model::maintenance::MaintenanceWindowStatus,
        > = TypedStore::new(store.clone(), "cell-1", "maintenance-windows");

        let images = the_image(&store).await;

        Fixture {
            nodes: nodes.clone(),
            migrations: migrations.clone(),
            windows: windows.clone(),
            controller: EvacuationController::new(instances, nodes, migrations, images)
                .with_maintenance(windows),
        }
    }

    /// Declare a window over node-a, open now.
    async fn declare(f: &Fixture, drain: bool) {
        declare_for(f, "node-a", drain).await;
    }

    async fn declare_for(f: &Fixture, node: &str, drain: bool) {
        let w: velstra_cloud_model::resources::MaintenanceWindow = Resource::new(
            Meta::new(
                ResourceName::parse("maintenance-windows/dimm-swap").unwrap(),
                Placement::new("eu", "cell-1"),
            ),
            velstra_cloud_model::maintenance::MaintenanceWindowSpec {
                node: node.into(),
                // A minute ago, so it is open without depending on how long the
                // test takes to get here.
                starts_at: Timestamp(Timestamp::now().0.saturating_sub(60_000)),
                minutes: 60,
                drain,
                note: "swapping the failed DIMM in slot 3".into(),
            },
            Default::default(),
        );
        f.windows
            .create(&w, &Writer::controller("test"))
            .await
            .unwrap();
    }

    impl Fixture {
        async fn pass(&self) {
            let n = self.nodes.get("nodes/node-a").await.unwrap().unwrap();
            self.controller
                .reconcile("nodes/node-a", Some(&n))
                .await
                .unwrap();
        }

        async fn asked(&self) -> Vec<String> {
            let mut out: Vec<String> = self
                .migrations
                .list()
                .await
                .unwrap()
                .into_iter()
                .map(|m| format!("{} -> {}", m.spec.instance, m.spec.to_node))
                .collect();
            out.sort();
            out
        }
    }

    /// One migration per guest, and a second pass asks for nothing.
    ///
    /// The second half is what makes this level-triggered rather than a job: a
    /// loop that runs again in a second must not start a second transfer of a
    /// machine it is already moving.
    #[tokio::test]
    async fn a_node_being_emptied_asks_once_per_guest() {
        let f = fixture(true, false).await;

        f.pass().await;
        assert_eq!(f.asked().await, ["projects/p1/instances/i1 -> node-b"]);

        f.pass().await;
        assert_eq!(
            f.asked().await.len(),
            1,
            "a second pass started a second transfer of the same guest"
        );
    }

    /// The other node does not reach the pool. It may have something of that name.
    #[tokio::test]
    async fn a_guest_stays_where_its_volumes_are() {
        use velstra_cloud_model::resources::{
            AttachmentSpec, AttachmentStatus, PoolSpec, PoolStatus, VolumeSpec, VolumeStatus,
        };
        let test = Writer::controller("test");
        let named = |name: &str| {
            let name = ResourceName::parse(name).unwrap();
            Meta::new(name, Placement::new("eu", "cell-1"))
        };
        for (node, moves) in [("node-a", false), ("node-b", true), ("", true)] {
            let f = fixture(true, false).await;
            let volume = "projects/p1/volumes/data";
            let pools: TypedStore<PoolSpec, PoolStatus> = f.nodes.sibling("pools");
            let spec = PoolSpec {
                node: node.into(),
                ..Default::default()
            };
            let pool = Resource::new(named("pools/local"), spec, Default::default());
            pools.create(&pool, &test).await.unwrap();
            let volumes: TypedStore<VolumeSpec, VolumeStatus> = f.nodes.sibling("volumes");
            let spec = VolumeSpec {
                pool: "local".into(),
                ..Default::default()
            };
            let data = Resource::new(named(volume), spec, Default::default());
            volumes.create(&data, &test).await.unwrap();
            let attachments: TypedStore<AttachmentSpec, AttachmentStatus> =
                f.nodes.sibling("attachments");
            let spec = AttachmentSpec {
                volume: volume.into(),
                instance: "projects/p1/instances/i1".into(),
                node: "node-a".into(),
                ..Default::default()
            };
            let by_hand = named("projects/p1/attachments/by-hand");
            let attached = Resource::new(by_hand, spec, Default::default());
            attachments.create(&attached, &test).await.unwrap();
            f.pass().await;
            assert_eq!(f.asked().await.len(), usize::from(moves), "{node}");
        }
    }

    /// A node nobody asked to empty writes nothing.
    #[tokio::test]
    async fn a_node_that_was_not_asked_to_empty_is_left_alone() {
        let f = fixture(false, false).await;
        f.pass().await;
        assert!(
            f.asked().await.is_empty(),
            "a node that was merely draining had its guests moved"
        );
    }

    /// The point of the whole feature: nobody flipped `evacuate`, and the node
    /// empties anyway because the window somebody declared last week is open.
    ///
    /// And it empties *without that field being written*. The operator goes on
    /// being its only writer, so a window that closes takes nothing of theirs
    /// with it — there is nothing to unwind and nothing left flipped if this
    /// controller died in the middle.
    #[tokio::test]
    async fn an_open_window_that_asks_for_a_drain_empties_the_node_on_its_own() {
        let f = fixture(false, false).await;
        declare(&f, true).await;

        f.pass().await;
        assert_eq!(f.asked().await, ["projects/p1/instances/i1 -> node-b"]);

        let node = f.nodes.get("nodes/node-a").await.unwrap().unwrap();
        assert!(
            !node.spec.evacuate,
            "the controller wrote the operator's own field to make this happen"
        );
    }

    /// The distinction the `drain` field exists for. A window without it says
    /// "nothing new here"; a controller that read it as "and none of the old
    /// either" would move a fleet for a firmware update.
    #[tokio::test]
    async fn a_window_that_does_not_ask_for_a_drain_moves_nothing() {
        let f = fixture(false, false).await;
        declare(&f, false).await;
        f.pass().await;
        assert!(
            f.asked().await.is_empty(),
            "a four-minute firmware window started migrating guests"
        );
    }

    /// Where a guest is sent is where one would be placed: not into a window, not to
    /// a machine that is not ready, and not to one that has gone quiet.
    #[tokio::test]
    async fn no_guest_is_sent_to_a_machine_that_is_out_of_service() {
        let f = fixture(true, false).await;
        declare_for(&f, "node-b", false).await;
        f.pass().await;
        assert!(f.asked().await.is_empty(), "sent into a window");

        type Broken = fn(&mut NodeStatus);
        let breaks: [Broken; 2] = [
            |s| s.conditions.clear(),
            |s| s.last_heartbeat = Timestamp(Timestamp::now().0 - 3_600_000),
        ];
        for broken in breaks {
            let f = fixture(true, false).await;
            let mut node = f.nodes.get("nodes/node-b").await.unwrap().unwrap();
            let before = node.status.clone();
            broken(&mut node.status);
            f.nodes
                .update(&node, &Writer::agent("node-b"))
                .await
                .unwrap();
            f.pass().await;
            assert!(f.asked().await.is_empty());
            // And it goes once the machine is back.
            let mut node = f.nodes.get("nodes/node-b").await.unwrap().unwrap();
            node.status = before;
            f.nodes
                .update(&node, &Writer::agent("node-b"))
                .await
                .unwrap();
            f.pass().await;
            assert_eq!(f.asked().await.len(), 1);
        }
    }

    /// A guest bound to its machine is left, and the rest of the node still
    /// empties.
    #[tokio::test]
    async fn a_guest_holding_hardware_is_left_where_it_is() {
        let f = fixture(true, true).await;
        f.pass().await;
        assert!(
            f.asked().await.is_empty(),
            "a guest holding a PCI device was asked to migrate"
        );
    }
    #[tokio::test]
    async fn is_not_emptied_by_asking_for_the_impossible() {
        // The finding this whole rule came from, at the place it would have hurt
        // most. A guest's root disk is a file on the machine it runs on, and
        // moving a guest transfers memory and not disks — so on an ordinary
        // cell, every migration this controller creates is one the destination
        // can never complete. The receiver answers `has no root disk on this
        // node`, once a pass, for ever.
        //
        // Which means an operator opening a maintenance window on a real cell
        // would have got: a node that never empties, one migration per guest
        // that never finishes, and nothing at all said about why. Emptying a
        // machine is the moment somebody is *waiting*, usually with a
        // maintenance window booked around it.
        //
        // Nothing is asked for now. The guest stays, and the reason is
        // answerable at `:explainMaintenance` like every other refusal.
        let f = fixture(false, false).await;
        for id in ["node-a", "node-b"] {
            let mut node = f.nodes.get(&format!("nodes/{id}")).await.unwrap().unwrap();
            node.status.shared_state = false;
            f.nodes.update(&node, &Writer::agent(id)).await.unwrap();
        }
        declare(&f, true).await;

        f.pass().await;
        assert_eq!(
            f.asked().await,
            Vec::<String>::new(),
            "a migration was created that no destination could ever complete"
        );
    }
}
