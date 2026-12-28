//! Placement: read the nodes, ask [`place`], write one field.
//!
//! There is no claim, no reservation and no placement table, and the absence of
//! all three is the design. A reservation that is not released when a scheduler
//! dies is capacity that never comes back, and a table that has to agree with
//! what the nodes report is a second source of truth that will eventually
//! disagree with the first. Here the only durable record of a placement is
//! `spec.node` on the instance, written with a compare-and-swap: two schedulers
//! looking at one instance produce one assignment and one retry, and a
//! scheduler that dies mid-decision leaves nothing behind at all.

use std::{
    collections::BTreeSet,
    sync::{Arc, Mutex},
};

use tracing::info;
use velstra_cloud_model::{
    Condition,
    access::Writer,
    holdings::{Read, groups_of_unread},
    hypervisor::{self, GuestHypervisor, board_version},
    meta::{condition, set_condition},
    migration::{MigrationSpec, MigrationStatus},
    reconcile::{
        needs_placement, place, scheduled_condition, unschedulable_condition,
        volumes_unreadable_condition,
    },
    resources::{Instance, InstanceSpec, InstanceStatus, Node, NodeSpec, NodeStatus, Resource},
    room::with_promises,
    unread::{Told, Unread},
};
use velstra_cloud_store::{Accounted, TypedStore, prefix_for};

use crate::{
    Error, Related, Result,
    runner::Reconciler,
    segments::{Disks, Wires, footprint_of},
    status::StatusWriter,
};

/// One stored window as the model's decisions see it.
pub(crate) fn window_view(
    w: &velstra_cloud_model::resources::MaintenanceWindow,
) -> velstra_cloud_model::maintenance::WindowView {
    velstra_cloud_model::maintenance::WindowView {
        name: w.meta.name.to_string(),
        node: w.spec.node.clone(),
        starts_at: w.spec.starts_at,
        minutes: w.spec.minutes,
        drain: w.spec.drain,
        note: w.spec.note.clone(),
    }
}

/// The nodes these windows keep out of service. One nobody can read closes the node
/// it names.
pub(crate) fn closed_by(
    all: &Accounted<
        velstra_cloud_model::maintenance::MaintenanceWindowSpec,
        velstra_cloud_model::maintenance::MaintenanceWindowStatus,
    >,
    now: velstra_cloud_model::meta::Timestamp,
) -> Vec<velstra_cloud_model::maintenance::Closed> {
    let mut windows: Vec<_> = all.objects.iter().map(window_view).collect();
    for unread in &all.unreadable {
        match velstra_cloud_model::maintenance::made_out(unread, now) {
            Some(window) => windows.push(window),
            None => tracing::warn!(
                window = %unread,
                "a maintenance window cannot be read and does not say for which node"
            ),
        }
    }
    velstra_cloud_model::maintenance::closed_now(&windows, now)
}

pub struct Scheduler {
    instances: TypedStore<InstanceSpec, InstanceStatus>,
    nodes: TypedStore<NodeSpec, NodeStatus>,
    /// For the one question that needs them: which ranges are already on a node
    /// that is its guests' first hop.
    wires: Wires,
    /// Which volumes a guest has, and which nodes reach them.
    disks: Disks,
    /// The moves that are under way, from the same store: the room a guest is
    /// being moved into is not there for another one.
    migrations: TypedStore<MigrationSpec, MigrationStatus>,
    status: StatusWriter<InstanceSpec, InstanceStatus>,
    cell: String,
    /// Instances that could not be placed, so that a node coming back can wake
    /// exactly them. A hint for the queue and never a fact about the world:
    /// losing it in a restart costs one resync of latency and nothing else.
    pending: Arc<Mutex<BTreeSet<String>>>,
    /// The cell's PCI device classes, read to answer what an instance asked
    /// for. `None` in a cell that has none — which is most cells, and where
    /// an instance naming a class is refused by name rather than placed onto
    /// a machine that cannot give it anything.
    classes: Option<
        TypedStore<
            velstra_cloud_model::pci::DeviceClassSpec,
            velstra_cloud_model::resources::DeviceClassStatus,
        >,
    >,
    /// The cell's maintenance windows, so that a node somebody has declared out
    /// of service is not handed new work at two in the morning. `None` in a
    /// cell where nothing has ever been scheduled for maintenance.
    windows: Option<
        TypedStore<
            velstra_cloud_model::maintenance::MaintenanceWindowSpec,
            velstra_cloud_model::maintenance::MaintenanceWindowStatus,
        >,
    >,
}

impl Scheduler {
    pub fn new(
        instances: TypedStore<InstanceSpec, InstanceStatus>,
        nodes: TypedStore<NodeSpec, NodeStatus>,
        status: StatusWriter<InstanceSpec, InstanceStatus>,
        cell: &str,
    ) -> Self {
        Self {
            classes: None,
            windows: None,
            wires: Wires::beside(&instances),
            disks: Disks::beside(&instances),
            migrations: instances.sibling("migrations"),
            instances,
            nodes,
            status,
            cell: cell.to_string(),
            pending: Arc::new(Mutex::new(BTreeSet::new())),
        }
    }

    /// Give this scheduler the cell's device classes.
    ///
    /// Opt-in rather than required, so a cell that passes no hardware through
    /// needs no extra store — and so adding this could not change the shape of
    /// every existing caller.
    pub fn with_device_classes(
        mut self,
        classes: TypedStore<
            velstra_cloud_model::pci::DeviceClassSpec,
            velstra_cloud_model::resources::DeviceClassStatus,
        >,
    ) -> Self {
        self.classes = Some(classes);
        self
    }

    /// The classes, by id, for a guest that asks for hardware. Empty when this
    /// cell has none. When they cannot be read the pass fails and is tried
    /// again: "there is no such class" is an answer about the cell, and would
    /// stay on the guest until something else woke it.
    async fn device_classes(
        &self,
        instance: &Instance,
    ) -> Result<std::collections::BTreeMap<String, velstra_cloud_model::pci::DeviceClassSpec>> {
        let Some(store) = &self.classes else {
            return Ok(Default::default());
        };
        if instance.spec.devices.is_empty() {
            return Ok(Default::default());
        }
        let classes = store.list_accounted().await?;
        let asked = |class: &Unread| {
            let id = class.name.rsplit('/').next();
            let mut devices = instance.spec.devices.iter();
            devices.any(|device| Some(device.as_str()) == id)
        };
        if let Some(class) = classes.unreadable.iter().find(|c| asked(c)) {
            return Err(Error::Refused(format!(
                "{class} cannot be read, and this guest asks for it"
            )));
        }
        Ok(classes
            .objects
            .into_iter()
            .map(|c| (c.meta.name.id().to_string(), c.spec))
            .collect())
    }

    /// Give this scheduler the cell's maintenance windows.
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

    /// The nodes that are out of service this instant.
    ///
    /// Empty when they cannot be read — and that direction is deliberate. A
    /// list that fails to load makes this scheduler place onto a node somebody
    /// is about to unplug, which costs one migration; treating every node as
    /// closed would stop the cell placing anything at all because one read
    /// failed, which is the worse of the two by a distance.
    ///
    /// One window nobody can read is another matter: it closes the node it names.
    async fn closed_nodes(&self) -> Vec<velstra_cloud_model::maintenance::Closed> {
        let Some(store) = &self.windows else {
            return Vec::new();
        };
        let now = velstra_cloud_model::meta::Timestamp::now();
        match store.list_accounted().await {
            Ok(all) => closed_by(&all, now),
            Err(e) => {
                tracing::warn!(error = %e, "could not read this cell's maintenance windows");
                Vec::new()
            }
        }
    }

    /// Which anti-affinity group already occupies which node.
    ///
    /// Derived from the instances themselves on every pass rather than cached:
    /// a group membership that outlives its instance is an anti-affinity rule
    /// that refuses a node forever, for a guest that stopped existing.
    ///
    /// A guest nobody can read is in its group all the same, and one that does
    /// not say its group may be in this one.
    fn occupied_groups(
        instance: &Instance,
        all: &Accounted<InstanceSpec, InstanceStatus>,
        nodes: &[Node],
    ) -> Vec<(String, String)> {
        let mut occupied = Self::groups_by(instance, &all.objects, |i| {
            i.spec.placement_policy.anti_affinity_group.clone()
        });
        occupied.extend(groups_of_unread(
            &all.unreadable,
            "spec/placement_policy/anti_affinity_group",
            instance,
            instance
                .spec
                .placement_policy
                .anti_affinity_group
                .as_deref(),
            nodes,
        ));
        occupied
    }

    /// Which affinity group is already on which node — the opposite ask, read
    /// the same way and for the same reason. Only a guest that says its group
    /// counts here: being drawn to a node by one that may be a stranger takes
    /// nothing from anybody and helps nobody.
    fn grouped_with(
        instance: &Instance,
        all: &Accounted<InstanceSpec, InstanceStatus>,
        nodes: &[Node],
    ) -> Vec<(String, String)> {
        let field = "spec/placement_policy/affinity_group";
        let mut together = Self::groups_by(instance, &all.objects, |i| {
            i.spec.placement_policy.affinity_group.clone()
        });
        let told: Vec<Unread> = all
            .unreadable
            .iter()
            .filter(|guest| matches!(guest.text(field), Told::Is(_)))
            .cloned()
            .collect();
        together.extend(groups_of_unread(
            &told,
            field,
            instance,
            instance.spec.placement_policy.affinity_group.as_deref(),
            nodes,
        ));
        together
    }

    /// Put on the guest why it has no node. The same words are written once.
    async fn say(&self, instance: &Instance, why: Condition) -> Result<()> {
        let mut next = instance.clone();
        set_condition(&mut next.status.conditions, why);
        self.status.write(instance, &next).await?;
        Ok(())
    }

    /// A guest that was put on its node by hand has no machine type until it
    /// runs. The one it got there is its own from then on.
    async fn keep_its_machine_type(&self, instance: &Instance) -> Result<()> {
        let runs_with = instance.status.hypervisor.as_ref();
        // Said by the node, so only what is a machine type becomes the guest's.
        let is_one = |h: &&GuestHypervisor| board_version(&h.machine_type).is_some();
        let Some(runs_with) = runs_with.filter(is_one) else {
            return Ok(());
        };
        if instance.spec.machine_type.is_some() || instance.meta.is_deleting() {
            return Ok(());
        }
        let mut kept = instance.clone();
        kept.spec.machine_type = Some(runs_with.machine_type.clone());
        kept.meta.generation += 1;
        self.instances
            .update(&kept, &Writer::controller("scheduler"))
            .await?;
        Ok(())
    }

    /// A group is a project's: another one may use the same word.
    fn groups_by(
        instance: &Instance,
        instances: &[Instance],
        group_of: impl Fn(&Instance) -> Option<String>,
    ) -> Vec<(String, String)> {
        instances
            .iter()
            .filter(|i| i.meta.name.is_beside(&instance.meta.name))
            .filter_map(|i| Some((group_of(i)?, i.spec.node.clone()?)))
            .collect()
    }
}

/// What the store answered, as the model's decisions take it.
pub(crate) fn read<S, T>(found: &Accounted<S, T>) -> Read<'_, Resource<S, T>> {
    Read {
        objects: &found.objects,
        unread: &found.unreadable,
    }
}

impl Reconciler for Scheduler {
    type Spec = InstanceSpec;
    type Status = InstanceStatus;

    fn name(&self) -> &'static str {
        "scheduler"
    }

    fn related(&self) -> Vec<Related> {
        // A node coming back, or being made schedulable again, is the event
        // that unblocks everything that could not be placed. Without it an
        // operator who has just fixed a node waits out the resync interval
        // wondering whether anything noticed.
        let pending = self.pending.clone();
        vec![Related::named(
            prefix_for(&self.cell, "nodes"),
            move |_node: &str| pending.lock().unwrap().iter().cloned().collect(),
        )]
    }

    async fn reconcile(&self, name: &str, object: Option<&Instance>) -> Result<()> {
        let Some(instance) = object else {
            self.pending.lock().unwrap().remove(name);
            return Ok(());
        };
        if !needs_placement(instance) {
            self.pending.lock().unwrap().remove(name);
            return self.keep_its_machine_type(instance).await;
        }

        // In this order: see [`with_promises`].
        let migrations = self.migrations.list_accounted().await?;
        let all = self.instances.list_accounted().await?;
        let nodes = with_promises(self.nodes.list().await?, read(&all), read(&migrations));
        let generation = instance.meta.generation;

        let classes = self.device_classes(instance).await?;
        let closed = self.closed_nodes().await;
        let wires = self.wires.read_for(&nodes).await?;
        let mut footprint = footprint_of(&wires.segments(&migrations, &all, &nodes), instance)?;
        footprint.tied = match self.disks.read().await?.tied(instance) {
            Ok(tied) => tied,
            Err(unread) => {
                let why = volumes_unreadable_condition(&unread.to_string(), generation);
                self.say(instance, why).await?;
                // It is asked again, which is how the guest gets its node once the
                // object can be read.
                return Err(unread);
            }
        };
        match place(
            instance,
            &nodes,
            &Self::occupied_groups(instance, &all, &nodes),
            &Self::grouped_with(instance, &all, &nodes),
            &classes,
            &closed,
            velstra_cloud_model::meta::Timestamp::now(),
            &footprint,
        ) {
            Err(why) => {
                // The rejection chain goes on the object, because an operator
                // asking "why is this not running" should not have to find the
                // scheduler's log on whichever machine happened to run it.
                self.say(instance, unschedulable_condition(&why, generation))
                    .await?;
                self.pending.lock().unwrap().insert(name.to_string());
                Ok(())
            }
            Ok(node) => {
                let mut assigned = instance.clone();
                // Only when something was said before: an instance nobody has
                // spoken about needs no correction, and writing one anyway
                // would double the writes on the ordinary path. What this
                // corrects is a stale `NoValidHost` that would otherwise sit on
                // a freshly placed instance until its node first reports.
                if condition(&instance.status.conditions, "Ready").is_some() {
                    let mut corrected = instance.clone();
                    set_condition(
                        &mut corrected.status.conditions,
                        scheduled_condition(&node, generation),
                    );
                    if let Some(revision) = self.status.write(instance, &corrected).await? {
                        corrected.meta.revision = revision;
                        assigned = corrected;
                    }
                }

                assigned.spec.node = Some(node.clone());
                // Once. A guest that is placed again keeps the hardware it has.
                if assigned.spec.machine_type.is_none() {
                    assigned.spec.machine_type = hypervisor::newest_shared(&nodes);
                }
                assigned.meta.generation += 1;
                // The compare-and-swap is the entire race protocol: whoever
                // writes second is told the object moved, reads it again, and
                // finds an instance that needs no placement at all.
                self.instances
                    .update(&assigned, &Writer::controller("scheduler"))
                    .await?;
                self.pending.lock().unwrap().remove(name);
                info!(instance = name, node, "placed");
                Ok(())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use velstra_cloud_model::{
        ConditionStatus,
        meta::{Meta, Placement, ResourceName},
        reconcile::LOCAL_NETWORK_DATAPATH,
        resources::{
            Capacity, HostNetwork, PortSpec, PortStatus, Resource, SubnetSpec, SubnetStatus,
        },
    };
    use velstra_cloud_store::{MemoryStore, Store};

    use super::*;

    struct Fixture {
        raw: Arc<MemoryStore>,
        instances: TypedStore<InstanceSpec, InstanceStatus>,
        nodes: TypedStore<NodeSpec, NodeStatus>,
    }

    fn fixture() -> Fixture {
        let raw = Arc::new(MemoryStore::new());
        Fixture {
            instances: TypedStore::new(raw.clone(), "cell-1", "instances"),
            nodes: TypedStore::new(raw.clone(), "cell-1", "nodes"),
            raw,
        }
    }

    impl Fixture {
        fn scheduler(&self) -> Scheduler {
            Scheduler::new(
                self.instances.clone(),
                self.nodes.clone(),
                StatusWriter::new(self.raw.clone(), "cell-1", "instances", "scheduler"),
                "cell-1",
            )
        }

        async fn instance(&self, id: &str, memory_mib: u64) -> Instance {
            let i = Resource::new(
                Meta::new(
                    ResourceName::parse(&format!("projects/p1/instances/{id}")).unwrap(),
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
                    memory_mib,
                    ..Default::default()
                },
                InstanceStatus::default(),
            );
            self.instances
                .create(
                    &i,
                    &velstra_cloud_model::access::Writer::controller("scheduler"),
                )
                .await
                .unwrap();
            self.instances
                .get(&i.meta.name.to_string())
                .await
                .unwrap()
                .unwrap()
        }

        async fn node(&self, id: &str, memory_mib: u64, ready: bool) {
            let mut n = Resource::new(
                Meta::new(
                    ResourceName::parse(&format!("nodes/{id}")).unwrap(),
                    Placement::new("eu", "cell-1"),
                ),
                NodeSpec {
                    roles: vec![],
                    evacuate: false,
                    vcpu_overcommit: 0,
                    fence_after_s: 0,
                    schedulable: true,
                    labels: vec![],
                    cpu_baseline: None,
                    gateway: false,
                    wanted: None,
                },
                NodeStatus {
                    // A live machine: nothing is placed on one that has gone quiet.
                    last_heartbeat: velstra_cloud_model::meta::Timestamp::now(),
                    shared_state: false,
                    shared_state_id: String::new(),
                    vmm: "qemu".into(),
                    hypervisor: None,
                    fetching: Vec::new(),
                    capacity: Capacity {
                        vcpus: 16,
                        memory_mib,
                        disk_gib: 1000,
                        numa_free_mib: vec![memory_mib],
                        hugepages_1gi: 0,
                    },
                    ..Default::default()
                },
            );
            if ready {
                set_condition(&mut n.status.conditions, Condition::ready(1));
            }
            self.nodes
                .create(
                    &n,
                    &velstra_cloud_model::access::Writer::controller("scheduler"),
                )
                .await
                .unwrap();
        }

        async fn reload(&self, id: &str) -> Instance {
            self.instances
                .get(&format!("projects/p1/instances/{id}"))
                .await
                .unwrap()
                .unwrap()
        }
    }

    #[tokio::test]
    async fn a_guest_gets_the_newest_machine_type_all_nodes_have_and_keeps_it() {
        let f = fixture();
        let has = |types: &[&str]| {
            Some(hypervisor::NodeHypervisor {
                version: String::new(),
                machine_types: types.iter().map(|t| t.to_string()).collect(),
                ..Default::default()
            })
        };
        for (id, types) in [
            ("a", has(&["pc-i440fx-11.1", "pc-i440fx-10.0"])),
            ("b", has(&["pc-i440fx-10.0", "pc-i440fx-9.2"])),
        ] {
            f.node(id, 16384, true).await;
            let node = f.nodes.get(&format!("nodes/{id}")).await.unwrap().unwrap();
            let mut told = node.clone();
            told.status.hypervisor = types;
            f.nodes
                .update(&told, &velstra_cloud_model::access::Writer::agent(id))
                .await
                .unwrap();
        }
        let place = async |i: &Instance| {
            let name = i.meta.name.to_string();
            f.scheduler().reconcile(&name, Some(i)).await.unwrap();
            f.reload(i.meta.name.id()).await
        };

        let first = place(&f.instance("i1", 2048).await).await;
        assert_eq!(first.spec.machine_type.as_deref(), Some("pc-i440fx-10.0"));

        // Placed again after its node was lost, it has the hardware it had.
        let mut again = first.clone();
        again.spec.node = None;
        again.spec.machine_type = Some("pc-i440fx-9.2".into());
        again.meta.generation += 1;
        f.instances
            .update(&again, &Writer::controller("recovery"))
            .await
            .unwrap();
        let again = place(&f.reload("i1").await).await;
        assert!(again.spec.node.is_some());
        assert_eq!(again.spec.machine_type.as_deref(), Some("pc-i440fx-9.2"));
    }

    #[tokio::test]
    async fn a_guest_without_a_machine_type_keeps_the_one_it_runs_with() {
        let f = fixture();
        let mut guest = f.instance("i1", 2048).await;
        guest.spec.node = Some("a".into());
        guest.meta.generation += 1;
        f.instances
            .update(&guest, &Writer::controller("scheduler"))
            .await
            .unwrap();
        let name = guest.meta.name.to_string();
        let pass = async || {
            let now = f.reload("i1").await;
            f.scheduler().reconcile(&name, Some(&now)).await.unwrap();
            f.reload("i1").await
        };
        assert_eq!(pass().await.spec.machine_type, None, "it does not run yet");

        let runs_with = async |machine_type: &str| {
            let mut running = f.reload("i1").await;
            running.status.hypervisor = Some(GuestHypervisor {
                version: "10.0.13".into(),
                machine_type: machine_type.into(),
            });
            let agent = Writer::agent("a");
            f.instances.update(&running, &agent).await.unwrap();
            running
        };
        for odd in ["", "q35", "pc-i440fx-10.0,accel=tcg"] {
            runs_with(odd).await;
            assert_eq!(pass().await.spec.machine_type, None, "{odd}");
        }
        let running = runs_with("pc-i440fx-10.0").await;
        let kept = pass().await;
        assert_eq!(kept.spec.machine_type.as_deref(), Some("pc-i440fx-10.0"));
        assert_eq!(kept.meta.generation, running.meta.generation + 1);
        // And that was it.
        assert_eq!(pass().await.meta.revision, kept.meta.revision);
    }

    #[tokio::test]
    async fn an_unplaced_instance_gets_a_node_and_a_generation() {
        let f = fixture();
        f.node("a", 16384, true).await;
        let i = f.instance("i1", 2048).await;

        f.scheduler()
            .reconcile(&i.meta.name.to_string(), Some(&i))
            .await
            .unwrap();

        let placed = f.reload("i1").await;
        assert_eq!(placed.spec.node.as_deref(), Some("a"));
        assert_eq!(
            placed.meta.generation,
            i.meta.generation + 1,
            "a spec change no agent can notice is not a spec change"
        );
    }

    #[tokio::test]
    async fn a_placed_instance_is_never_re_placed() {
        // Moving a running guest is a migration — a deliberate act with its own
        // resource, never something a scheduler pass decides on its own.
        let f = fixture();
        f.node("a", 16384, true).await;
        let i = f.instance("i1", 2048).await;
        let scheduler = f.scheduler();
        scheduler
            .reconcile(&i.meta.name.to_string(), Some(&i))
            .await
            .unwrap();

        let placed = f.reload("i1").await;
        let revision = f.raw.revision().await.unwrap();
        scheduler
            .reconcile(&placed.meta.name.to_string(), Some(&placed))
            .await
            .unwrap();
        assert_eq!(
            f.raw.revision().await.unwrap(),
            revision,
            "reconciling a placed instance wrote something"
        );
    }

    /// Room that is spoken for is no room: by a guest placed a moment ago, which its
    /// node has not counted yet, and by one that is being moved there.
    #[tokio::test]
    async fn a_guest_is_not_placed_into_room_that_is_spoken_for() {
        let f = fixture();
        f.node("a", 8192, true).await;
        f.node("b", 4096, true).await;
        let who = velstra_cloud_model::access::Writer::controller("scheduler");

        // On its way to b.
        let mut moving = f.instance("moving", 4096).await;
        moving.spec.node = Some("c".into());
        moving.meta.generation += 1;
        f.instances.update(&moving, &who).await.unwrap();
        let migrations: TypedStore<MigrationSpec, MigrationStatus> =
            TypedStore::new(f.raw.clone(), "cell-1", "migrations");
        let migration = Resource::new(
            Meta::new(
                ResourceName::parse("projects/p1/migrations/m1").unwrap(),
                Placement::new("eu", "cell-1"),
            ),
            MigrationSpec {
                instance: moving.meta.name.to_string(),
                from_node: "c".into(),
                to_node: "b".into(),
                ..Default::default()
            },
            Default::default(),
        );
        migrations.create(&migration, &who).await.unwrap();

        let mut placed = Vec::new();
        for id in ["i1", "i2", "i3"] {
            let i = f.instance(id, 4096).await;
            f.scheduler()
                .reconcile(&i.meta.name.to_string(), Some(&i))
                .await
                .unwrap();
            placed.push(f.reload(id).await.spec.node);
        }
        assert_eq!(placed, [Some("a".to_string()), Some("a".to_string()), None]);

        // The move is given up, so there is room again.
        let given_up = migrations.list().await.unwrap().remove(0);
        migrations
            .delete(
                &given_up.meta.name.to_string(),
                given_up.meta.revision,
                &who,
            )
            .await
            .unwrap();
        let i = f.reload("i3").await;
        f.scheduler()
            .reconcile(&i.meta.name.to_string(), Some(&i))
            .await
            .unwrap();
        assert_eq!(f.reload("i3").await.spec.node.as_deref(), Some("b"));
    }

    /// Two projects that both chose `10.0.0.0/24`, on two nodes that are their
    /// guests' first hop. The guest of the first is on `a`; this is the other's.
    async fn two_on_one_range(f: &Fixture) -> Instance {
        f.node("a", 65536, true).await;
        f.node("b", 8192, true).await;
        for id in ["a", "b"] {
            let mut n = f.nodes.get(&format!("nodes/{id}")).await.unwrap().unwrap();
            n.status.datapath = LOCAL_NETWORK_DATAPATH.into();
            f.nodes
                .update(&n, &velstra_cloud_model::access::Writer::agent(id))
                .await
                .unwrap();
        }
        let who = velstra_cloud_model::access::Writer::controller("scheduler");
        let ports: TypedStore<PortSpec, PortStatus> =
            TypedStore::new(f.raw.clone(), "cell-1", "ports");
        let subnets: TypedStore<SubnetSpec, SubnetStatus> =
            TypedStore::new(f.raw.clone(), "cell-1", "subnets");
        let at = |name: &str| {
            Meta::new(
                ResourceName::parse(name).unwrap(),
                Placement::new("eu", "cell-1"),
            )
        };
        for (project, port) in [("p1", "old"), ("p2", "new")] {
            subnets
                .create(
                    &Resource::new(
                        at(&format!("projects/{project}/subnets/s")),
                        SubnetSpec {
                            cidr: "10.0.0.0/24".into(),
                            ..Default::default()
                        },
                        Default::default(),
                    ),
                    &who,
                )
                .await
                .unwrap();
            ports
                .create(
                    &Resource::new(
                        at(&format!("projects/{project}/ports/{port}")),
                        PortSpec {
                            subnet: format!("projects/{project}/subnets/s"),
                            ..Default::default()
                        },
                        Default::default(),
                    ),
                    &who,
                )
                .await
                .unwrap();
        }
        let guest = |name: &str, port: &str, node: Option<&str>| {
            Resource::new(
                at(name),
                InstanceSpec {
                    vcpus: 2,
                    memory_mib: 2048,
                    ports: vec![port.into()],
                    node: node.map(String::from),
                    ..Default::default()
                },
                InstanceStatus::default(),
            )
        };
        f.instances
            .create(
                &guest(
                    "projects/p1/instances/old",
                    "projects/p1/ports/old",
                    Some("a"),
                ),
                &who,
            )
            .await
            .unwrap();
        f.instances
            .create(
                &guest("projects/p2/instances/new", "projects/p2/ports/new", None),
                &who,
            )
            .await
            .unwrap();
        let new = f.instances.get("projects/p2/instances/new").await;
        new.unwrap().unwrap()
    }

    /// Where it is after the scheduler had a look.
    async fn scheduled(f: &Fixture, guest: &Instance) -> Option<String> {
        let name = guest.meta.name.to_string();
        let scheduler = f.scheduler();
        scheduler.reconcile(&name, Some(guest)).await.unwrap();
        let after = f.instances.get(&name).await.unwrap().unwrap();
        after.spec.node
    }

    /// The second never lands beside the first, however much emptier that node is.
    #[tokio::test]
    async fn a_guest_is_not_placed_beside_another_projects_overlapping_range() {
        let f = fixture();
        let new = two_on_one_range(&f).await;
        assert_eq!(scheduled(&f, &new).await.as_deref(), Some("b"));
    }

    /// Nor where the first is going.
    #[tokio::test]
    async fn a_guest_is_not_placed_where_an_overlapping_range_is_on_its_way() {
        let f = fixture();
        let new = two_on_one_range(&f).await;
        let migrations: TypedStore<MigrationSpec, MigrationStatus> =
            TypedStore::new(f.raw.clone(), "cell-1", "migrations");
        let name = ResourceName::parse("projects/p1/migrations/m").unwrap();
        let moving = MigrationSpec {
            instance: "projects/p1/instances/old".into(),
            from_node: "a".into(),
            to_node: "b".into(),
            ..Default::default()
        };
        let moving = Resource::new(
            Meta::new(name, Placement::new("eu", "cell-1")),
            moving,
            MigrationStatus::default(),
        );
        let who = Writer::controller("scheduler");
        migrations.create(&moving, &who).await.unwrap();
        assert_eq!(scheduled(&f, &new).await, None);
    }

    /// Nor on a node that is on that range itself.
    #[tokio::test]
    async fn a_guest_is_not_placed_on_a_node_whose_own_network_it_overlaps() {
        let f = fixture();
        let new = two_on_one_range(&f).await;
        let mut b = f.nodes.get("nodes/b").await.unwrap().unwrap();
        b.status.host_networks = vec![HostNetwork {
            interface: "eth0".into(),
            range: "10.0.0.0/16".into(),
        }];
        f.nodes.update(&b, &Writer::agent("b")).await.unwrap();
        assert_eq!(scheduled(&f, &new).await, None);
    }

    /// `i1`, with a volume in a pool that only `node` reaches.
    async fn with_a_volume_on(f: &Fixture, node: &str) -> Instance {
        use velstra_cloud_model::resources::{PoolSpec, PoolStatus, VolumeSpec, VolumeStatus};
        let who = Writer::controller("scheduler");
        let at = |name: &str| {
            let name = ResourceName::parse(name).unwrap();
            Meta::new(name, Placement::new("eu", "cell-1"))
        };
        let pools: TypedStore<PoolSpec, PoolStatus> =
            TypedStore::new(f.raw.clone(), "cell-1", "pools");
        let local = PoolSpec {
            node: node.into(),
            ..Default::default()
        };
        let local = Resource::new(at("pools/local"), local, Default::default());
        pools.create(&local, &who).await.unwrap();
        let volumes: TypedStore<VolumeSpec, VolumeStatus> =
            TypedStore::new(f.raw.clone(), "cell-1", "volumes");
        let data = VolumeSpec {
            pool: "local".into(),
            ..Default::default()
        };
        let data = Resource::new(at("projects/p1/volumes/data"), data, Default::default());
        volumes.create(&data, &who).await.unwrap();
        let mut guest = f.instance("i1", 2048).await;
        guest.spec.volumes = vec![data.meta.name.to_string()];
        guest.meta.generation += 1;
        f.instances.update(&guest, &who).await.unwrap();
        f.reload("i1").await
    }

    /// The other one is emptier and never gets it.
    #[tokio::test]
    async fn a_guest_goes_where_its_volume_is_or_waits_and_says_so() {
        let f = fixture();
        f.node("a", 65536, true).await;
        let guest = with_a_volume_on(&f, "b").await;
        assert_eq!(scheduled(&f, &guest).await, None);
        let waiting = f.reload("i1").await;
        let ready = condition(&waiting.status.conditions, "Ready").unwrap();
        assert_eq!(ready.reason, "NoValidHost");
        let volume = "projects/p1/volumes/data is in pools/local, which only b reaches";
        assert!(ready.message.contains(volume), "{}", ready.message);

        f.node("b", 8192, true).await;
        assert_eq!(scheduled(&f, &waiting).await.as_deref(), Some("b"));
    }

    /// Not placed on a guess, and the guest says what is in the way. The attachment does
    /// not say whose it is, so it may be this guest's. The next pass asks again.
    #[tokio::test]
    async fn a_guest_is_not_placed_while_it_is_unknown_where_its_volumes_are() {
        for (kind, name) in [
            ("pools", "pools/local"),
            ("attachments", "projects/p1/attachments/a1"),
        ] {
            let f = fixture();
            f.node("a", 65536, true).await;
            f.node("b", 8192, true).await;
            let guest = with_a_volume_on(&f, "b").await;
            let key = velstra_cloud_store::key_for("cell-1", kind, name);
            let any = velstra_cloud_store::Expect::Any;
            let before = f.raw.get(&key).await.unwrap();
            f.raw.put(&key, b"{".to_vec(), any).await.unwrap();
            let its = guest.meta.name.to_string();
            let refused = f.scheduler().reconcile(&its, Some(&guest)).await;
            let why = refused.unwrap_err().to_string();
            assert!(why.contains(&format!("{name} cannot be read")), "{why}");

            let waiting = f.reload("i1").await;
            assert_eq!(waiting.spec.node, None);
            let ready = condition(&waiting.status.conditions, "Ready").unwrap();
            assert_eq!(ready.status, ConditionStatus::False);
            assert_eq!(ready.reason, "VolumesUnreadable");
            assert_eq!(ready.message, why);
            // Said once, however often it is asked again.
            let revision = f.raw.revision().await.unwrap();
            let again = f.scheduler().reconcile(&its, Some(&waiting)).await;
            again.unwrap_err();
            assert_eq!(f.raw.revision().await.unwrap(), revision);

            match before {
                Some(stored) => f.raw.put(&key, stored.value, any).await.map(drop).unwrap(),
                None => f.raw.delete(&key, any).await.map(drop).unwrap(),
            }
            assert_eq!(scheduled(&f, &waiting).await.as_deref(), Some("b"));
            let ready = f.reload("i1").await.status.conditions;
            assert_eq!(condition(&ready, "Ready").unwrap().reason, "Scheduled");
        }
    }

    #[tokio::test]
    async fn nothing_fits_and_the_object_says_why() {
        let f = fixture();
        f.node("a", 4096, true).await;
        f.node("b", 8192, false).await;
        let i = f.instance("i1", 65536).await;

        f.scheduler()
            .reconcile(&i.meta.name.to_string(), Some(&i))
            .await
            .unwrap();

        let after = f.reload("i1").await;
        let ready = condition(&after.status.conditions, "Ready").unwrap();
        assert_eq!(ready.status, ConditionStatus::False);
        assert_eq!(ready.reason, "NoValidHost");
        assert!(
            ready.message.contains("a: 4096 MiB free"),
            "{}",
            ready.message
        );
        assert!(ready.message.contains("b: not ready"), "{}", ready.message);
        assert!(
            after.spec.node.is_none(),
            "an instance was placed on nothing"
        );
    }

    #[tokio::test]
    async fn saying_the_same_thing_twice_writes_once() {
        let f = fixture();
        f.node("a", 4096, true).await;
        let i = f.instance("i1", 65536).await;
        let scheduler = f.scheduler();
        scheduler
            .reconcile(&i.meta.name.to_string(), Some(&i))
            .await
            .unwrap();

        let after = f.reload("i1").await;
        let revision = f.raw.revision().await.unwrap();
        scheduler
            .reconcile(&after.meta.name.to_string(), Some(&after))
            .await
            .unwrap();
        assert_eq!(
            f.raw.revision().await.unwrap(),
            revision,
            "an unchanged rejection was written again, and every watcher woken for it"
        );
    }

    #[tokio::test]
    async fn a_stale_rejection_is_corrected_when_the_instance_is_finally_placed() {
        let f = fixture();
        let i = f.instance("i1", 2048).await;
        let scheduler = f.scheduler();
        scheduler
            .reconcile(&i.meta.name.to_string(), Some(&i))
            .await
            .unwrap();
        assert_eq!(
            condition(&f.reload("i1").await.status.conditions, "Ready")
                .unwrap()
                .reason,
            "NoValidHost"
        );

        f.node("a", 16384, true).await;
        let pending = f.reload("i1").await;
        scheduler
            .reconcile(&pending.meta.name.to_string(), Some(&pending))
            .await
            .unwrap();

        let placed = f.reload("i1").await;
        assert_eq!(placed.spec.node.as_deref(), Some("a"));
        let ready = condition(&placed.status.conditions, "Ready").unwrap();
        assert_eq!(
            ready.status,
            ConditionStatus::Unknown,
            "a placed instance still claimed there was no valid host"
        );
        assert_eq!(ready.reason, "Scheduled");
    }

    #[tokio::test]
    async fn two_schedulers_on_one_instance_place_it_once() {
        // Both hold the same copy — the exact race two replicas produce. One
        // compare-and-swap wins; the other must be told it lost rather than
        // overwrite the assignment with its own.
        let f = fixture();
        f.node("a", 16384, true).await;
        f.node("b", 16384, true).await;
        let i = f.instance("i1", 2048).await;
        let name = i.meta.name.to_string();

        let first = f.scheduler();
        let second = f.scheduler();
        first.reconcile(&name, Some(&i)).await.unwrap();
        let err = second.reconcile(&name, Some(&i)).await.unwrap_err();
        assert!(err.is_conflict(), "the loser overwrote the winner: {err}");

        // …and on the retry it finds nothing to do, which is what "does not
        // double-place" means.
        let placed = f.reload("i1").await;
        let node = placed.spec.node.clone();
        second.reconcile(&name, Some(&placed)).await.unwrap();
        assert_eq!(f.reload("i1").await.spec.node, node);
        assert_eq!(f.reload("i1").await.meta.generation, i.meta.generation + 1);
    }

    #[tokio::test]
    async fn anti_affinity_is_read_off_the_instances_that_exist() {
        let f = fixture();
        f.node("a", 16384, true).await;
        let scheduler = f.scheduler();

        let mut first = f.instance("i1", 2048).await;
        first.spec.placement_policy.anti_affinity_group = Some("web".into());
        first.meta.generation += 1;
        f.instances
            .update(&first, &Writer::controller("test"))
            .await
            .unwrap();
        let first = f.reload("i1").await;
        scheduler
            .reconcile(&first.meta.name.to_string(), Some(&first))
            .await
            .unwrap();

        let mut second = f.instance("i2", 2048).await;
        second.spec.placement_policy.anti_affinity_group = Some("web".into());
        second.meta.generation += 1;
        f.instances
            .update(&second, &Writer::controller("test"))
            .await
            .unwrap();
        let second = f.reload("i2").await;
        scheduler
            .reconcile(&second.meta.name.to_string(), Some(&second))
            .await
            .unwrap();

        let after = f.reload("i2").await;
        assert!(
            after.spec.node.is_none(),
            "an availability group landed on one host"
        );
        assert!(
            condition(&after.status.conditions, "Ready")
                .unwrap()
                .message
                .contains("web")
        );
    }

    /// A guest that ran on a node which was lost, as recovery leaves it.
    async fn recovered(f: &Fixture, memory_mib: u64) -> String {
        let mut lost = f.instance("i1", memory_mib).await;
        lost.status.node = Some("node-a".into());
        lost.status.conditions.push(Condition::new(
            "Ready",
            ConditionStatus::True,
            "Ready",
            "",
            lost.meta.generation,
        ));
        velstra_cloud_model::ha::mark_fenced_from(&mut lost.meta.labels, "node-a");
        let name = lost.meta.name.to_string();
        let key = velstra_cloud_store::key_for("cell-1", "instances", &name);
        let bytes = serde_json::to_vec(&lost).unwrap();
        f.raw
            .put(&key, bytes, velstra_cloud_store::Expect::Any)
            .await
            .unwrap();
        name
    }

    #[tokio::test]
    async fn a_guest_that_was_taken_from_a_lost_node_is_placed() {
        let f = fixture();
        f.node("node-b", 8192, true).await;
        let name = recovered(&f, 1024).await;
        let guest = f.instances.get(&name).await.unwrap().unwrap();
        f.scheduler().reconcile(&name, Some(&guest)).await.unwrap();
        let placed = f.instances.get(&name).await.unwrap().unwrap();
        assert_eq!(placed.spec.node.as_deref(), Some("node-b"));
    }

    #[tokio::test]
    async fn a_guest_that_was_taken_from_a_lost_node_says_why_it_fits_nowhere() {
        let f = fixture();
        f.node("node-b", 512, true).await;
        let name = recovered(&f, 1024).await;
        let guest = f.instances.get(&name).await.unwrap().unwrap();
        f.scheduler().reconcile(&name, Some(&guest)).await.unwrap();
        let left = f.instances.get(&name).await.unwrap().unwrap();
        assert_eq!(left.spec.node, None);
        let ready = condition(&left.status.conditions, "Ready").unwrap();
        assert_eq!(ready.reason, "NoValidHost");
    }
}
