//! Whatever happens to a cell and in whichever order, no guest runs twice, and
//! none is left lying about without a reason.
//!
//! Three nodes with their agents, the controllers and two guests. At random,
//! guests are moved, nodes lose their connection or their power, agents end and
//! start again with or without what they had written down, objects become
//! unreadable, lists are answered from an old copy, a controller that leads no more acts
//! once again on what it has read, operators fence a machine or
//! change what is to become of a guest whose node is lost, and time passes. The
//! nodes share the directory their guests are kept in. After every single event the machines are looked at. The
//! numbers are the same every time, so a walk that fails fails again:
//! `WALK=17 cargo test -p velstra-cloud-e2e --test any_order -- --nocapture`.
//!
//! [`handover`](../handover/index.html) goes through one migration and every
//! single failure of it in full. This goes through what that leaves out, which is
//! one thing after another.

mod common;

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

use common::Line;
use velstra_cloud_controller::{
    evacuation::EvacuationController, instance::InstanceController, migration::MigrationController,
    recovery::RecoveryController, runner::Reconciler, scheduler::Scheduler, status::StatusWriter,
    sweep,
};
use velstra_cloud_model::{
    Writer,
    giving_up::given_up_at,
    ha,
    ha::{FENCED_HEARTBEAT_LABEL, OnNodeLoss},
    handover,
    meta::{ConditionStatus, Meta, Placement, ResourceName, Timestamp, condition},
    migration::{Migration, MigrationMode, MigrationSpec, MigrationStatus, migration_condition},
    reconcile::NODE_SILENT_AFTER_MS,
    resources::{
        DesiredState, Image, ImageFormat, ImageSpec, ImageStatus, Instance, InstanceSpec,
        InstanceState, InstanceStatus, NODE_RELEASE_FINALIZER, NetworkSpec, NetworkStatus, Node,
        NodeSpec, NodeStatus, PortSpec, PortStatus, Resource,
    },
};
use velstra_cloud_nodeagent::{
    Agent, AgentConfig, FakeDatapath, FakeNetwork, FakeVmm, Fault, Layout, fake::FakeFabric,
};
use velstra_cloud_store::{Expect, MemoryStore, Store, TypedStore};

const REGION: &str = "eu-central";
const CELL: &str = "cell-1";
const NODES: [&str; 3] = ["node-a", "node-b", "node-c"];
/// One that recovery starts elsewhere, and one that it leaves alone. That is how
/// they begin; operators change it.
const GUESTS: [(&str, OnNodeLoss); 2] = [
    ("projects/p1/instances/restarts", OnNodeLoss::Restart),
    ("projects/p1/instances/stays", OnNodeLoss::Leave),
];
/// The port of the guest with the same number.
const PORTS: [&str; 2] = ["projects/p1/ports/restarts", "projects/p1/ports/stays"];
const NETWORK: &str = "projects/p1/networks/n1";
const IMAGE: &str = "projects/p1/images/sha256-abc";
const DIGEST: &str = "sha256:17bfebfb2d61335a30fb1119cc9894ed15605293c627cf8428f28864a832bf5a";
const FENCE_AFTER_S: u64 = 60;
/// The longest an agent goes without a pass or a heartbeat.
const TICK: Duration = Duration::from_secs(20);
/// How long the API takes a silent node as the destination of a move. That is
/// longer than recovery waits.
const TAKEN_AS_A_DESTINATION: Duration = Duration::from_millis(NODE_SILENT_AFTER_MS);

/// About a minute. More of them with `WALKS=20000`.
const WALKS: u64 = 1000;
const EVENTS: usize = 90;

fn meta(name: &str) -> Meta {
    Meta::new(
        ResourceName::parse(name).unwrap(),
        Placement::new(REGION, CELL),
    )
}

/// The same numbers every time.
struct Dice(u64);

impl Dice {
    fn below(&mut self, n: u64) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (self.0 >> 33) % n
    }

    fn of<T: Copy>(&mut self, all: &[T]) -> T {
        all[self.below(all.len() as u64) as usize]
    }
}

struct Machine {
    id: &'static str,
    vmm: Arc<FakeVmm>,
    datapath: Arc<FakeDatapath>,
    line: Arc<Line>,
    /// What only this machine has.
    run: tempfile::TempDir,
    /// What every machine of the cell has.
    shared: Arc<tempfile::TempDir>,
    /// `None` while it does not run.
    agent: Option<Agent>,
    has_power: bool,
    /// The agent has gone over its guests after the deadline was over. What
    /// recovery may start then has ended here, whoever turned what off.
    fenced_itself: bool,
    /// What ran here at the last look.
    ran: BTreeSet<&'static str>,
    /// Those of them that began here while the cell heard this node, and it has
    /// heard it ever since. Nobody can have given them to another one.
    settled: BTreeSet<&'static str>,
}

impl Machine {
    fn guests_file(&self) -> std::path::PathBuf {
        let layout = Layout {
            run_dir: self.shared.path().join("instances"),
            sockets_dir: Some(self.run.path().into()),
            ..Default::default()
        };
        layout.guests_file(self.id)
    }

    fn start_agent(&mut self) {
        let mut config = AgentConfig::new(self.id, REGION, CELL);
        config.shared_state = true;
        config.resend_after = Duration::ZERO;
        config.guests_file = Some(self.guests_file());
        let (line, vmm) = (self.line.clone(), self.vmm.clone());
        let agent = Agent::new(line, config, vmm, self.datapath.clone());
        self.agent = Some(agent.pretend_no_networks());
    }

    fn runs(&self) -> BTreeSet<&'static str> {
        let guests = GUESTS.into_iter().map(|(guest, _)| guest);
        guests.filter(|guest| self.vmm.is_running(guest)).collect()
    }

    fn is_cut(&self) -> bool {
        self.line.cut.load(Ordering::SeqCst) || self.line.refuses.load(Ordering::SeqCst)
    }
}

struct Walk {
    store: Arc<dyn Store>,
    instances: TypedStore<InstanceSpec, InstanceStatus>,
    migrations: TypedStore<MigrationSpec, MigrationStatus>,
    nodes: TypedStore<NodeSpec, NodeStatus>,
    machines: Vec<Machine>,
    fabric: FakeFabric,
    dice: Dice,
    /// Keys of objects nobody can read, with the field that makes them so and
    /// what it was.
    unreadable: BTreeMap<String, (&'static str, serde_json::Value)>,
    moves: usize,
    /// The moves as the last controller has read them.
    read_before: Vec<Migration>,
    counts: Counts,
    said: Vec<String>,
}

/// The moves the control plane has given up.
fn given_up(moves: &[Migration]) -> BTreeSet<String> {
    let ended = moves.iter().filter(|m| given_up_at(m).is_some());
    ended.map(|m| m.meta.uid.clone()).collect()
}

/// That the walks go where something can happen.
#[derive(Default, Debug)]
struct Counts {
    recovered: usize,
    moved: usize,
    /// Moved to a node the guest had been taken from.
    moved_back: usize,
    fenced_with_power_on: usize,
    stopped_themselves: usize,
    /// While the node that had the guest was not heard.
    changed_too_late: usize,
    /// Acted on by a former leader after they had been deleted.
    too_late: usize,
    /// Cold moves whose destination went silent.
    given_up: usize,
}

impl Walk {
    async fn new(seed: u64) -> Self {
        let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let test = Writer::controller("test");
        let images: TypedStore<ImageSpec, ImageStatus> =
            TypedStore::new(store.clone(), CELL, "images");
        let mut image: Image = Resource::new(
            meta(IMAGE),
            ImageSpec {
                from: String::new(),
                family: "debian-13".into(),
                version: "1".into(),
                source_instance: None,
                digest: DIGEST.into(),
                format: ImageFormat::Raw,
                size_bytes: 1024,
                source_url: "file:///abc.raw".into(),
                signature: None,
                state: Default::default(),
                replacement: String::new(),
                shared_with: Default::default(),
            },
            ImageStatus::default(),
        );
        image.status.was_verified(&image.spec, 1024);
        images.create(&image, &test).await.unwrap();

        let (network, fabric) = (FakeNetwork::new(), FakeFabric::new());
        let shared = Arc::new(tempfile::tempdir().unwrap());
        let machines = NODES
            .into_iter()
            .map(|id| {
                let vmm = Arc::new(network.host(id));
                vmm.drive_transfers();
                vmm.cache_image(DIGEST);
                let mut machine = Machine {
                    id,
                    vmm,
                    datapath: Arc::new(fabric.datapath(id)),
                    line: Arc::new(Line::to(&store)),
                    run: tempfile::tempdir().unwrap(),
                    shared: shared.clone(),
                    agent: None,
                    has_power: true,
                    fenced_itself: false,
                    ran: BTreeSet::new(),
                    settled: BTreeSet::new(),
                };
                machine.start_agent();
                machine
            })
            .collect();
        let mut walk = Self {
            instances: TypedStore::new(store.clone(), CELL, "instances"),
            migrations: TypedStore::new(store.clone(), CELL, "migrations"),
            nodes: TypedStore::new(store.clone(), CELL, "nodes"),
            store,
            machines,
            fabric,
            dice: Dice(seed),
            unreadable: BTreeMap::new(),
            moves: 0,
            read_before: Vec::new(),
            counts: Counts::default(),
            said: vec![format!("walk {seed}")],
        };
        for id in NODES {
            let node: Node = Resource::new(
                meta(&format!("nodes/{id}")),
                NodeSpec {
                    fence_after_s: FENCE_AFTER_S as u32,
                    schedulable: true,
                    ..Default::default()
                },
                NodeStatus {
                    shared_state: true,
                    shared_state_id: "one-directory".into(),
                    ..Default::default()
                },
            );
            walk.nodes.create(&node, &test).await.unwrap();
        }
        let network = Resource::new(
            meta(NETWORK),
            NetworkSpec {
                vni: 100,
                mtu: 1450,
                ..Default::default()
            },
            NetworkStatus::default(),
        );
        TypedStore::<NetworkSpec, NetworkStatus>::new(walk.store.clone(), CELL, "networks")
            .create(&network, &test)
            .await
            .unwrap();
        for (at, name) in PORTS.into_iter().enumerate() {
            let port = Resource::new(
                meta(name),
                PortSpec {
                    network: NETWORK.into(),
                    node: Some(NODES[at].into()),
                    address: Some(format!("10.0.0.{}/24", at + 5)),
                    ..Default::default()
                },
                PortStatus::default(),
            );
            TypedStore::<PortSpec, PortStatus>::new(walk.store.clone(), CELL, "ports")
                .create(&port, &test)
                .await
                .unwrap();
        }
        for (at, (name, on_node_loss)) in GUESTS.into_iter().enumerate() {
            let mut guest: Instance = Resource::new(
                meta(name),
                InstanceSpec {
                    vcpus: 1,
                    memory_mib: 512,
                    image: IMAGE.into(),
                    root_disk_gib: 10,
                    desired_state: DesiredState::Running,
                    on_node_loss,
                    node: Some(NODES[at].into()),
                    ports: vec![PORTS[at].into()],
                    ..Default::default()
                },
                InstanceStatus::default(),
            );
            guest.meta.add_finalizer(NODE_RELEASE_FINALIZER);
            walk.instances.create(&guest, &test).await.unwrap();
        }
        for _ in 0..4 {
            walk.a_turn_of_everybody().await;
        }
        for (name, _) in GUESTS {
            assert_eq!(walk.running(name).len(), 1, "{name} never started");
        }
        walk
    }

    fn story(&self) -> String {
        self.said.join("\n")
    }

    fn say(&mut self, what: impl Into<String>) {
        self.said.push(what.into());
    }

    fn running(&self, guest: &str) -> Vec<&'static str> {
        self.machines
            .iter()
            .filter(|m| m.vmm.is_running(guest))
            .map(|m| m.id)
            .collect()
    }

    // ---- what goes on by itself ---------------------------------------------

    async fn pass(&mut self, at: usize) {
        let age = self.silence(self.machines[at].id).await;
        let machine = &mut self.machines[at];
        let Some(agent) = &machine.agent else {
            return;
        };
        let before = machine.runs();
        let heard = !machine.is_cut() && age.as_secs() < FENCE_AFTER_S;
        machine
            .settled
            .retain(|guest| heard && before.contains(guest));
        if heard {
            machine.settled.extend(before.difference(&machine.ran));
        }
        let sending: Vec<_> = before
            .iter()
            .filter(|guest| machine.vmm.is_sending(guest))
            .copied()
            .collect();
        agent.resync().await;
        let after = machine.runs();
        machine.ran = after.clone();
        let ended: Vec<_> = machine
            .settled
            .iter()
            .filter(|guest| !after.contains(*guest) && !sending.contains(guest))
            .copied()
            .collect();
        if machine.is_cut() {
            machine.fenced_itself |= age.as_secs() >= FENCE_AFTER_S + 30;
            if before != after {
                self.counts.stopped_themselves += 1;
            }
        } else {
            machine.fenced_itself = false;
        }
        let id = machine.id;
        self.note(id).await;
        for guest in ended {
            // Or its migration means to start it again on the other side.
            let restarts = |m: &Migration| {
                m.spec.mode == MigrationMode::Reboot && m.source() == id && handover::is_open(m)
            };
            assert!(
                !self.running(guest).is_empty() || self.moves_of(guest).await.iter().any(restarts),
                "{id} has ended {guest}, which ran nowhere else\n{}",
                self.story()
            );
        }
    }

    /// For how long the cell has not heard from a node.
    async fn silence(&self, id: &str) -> Duration {
        let node = self.node(id).await;
        node.status.last_heartbeat.age(Timestamp::now())
    }

    async fn node(&self, id: &str) -> Node {
        let name = format!("nodes/{id}");
        self.nodes.get(&name).await.unwrap().unwrap()
    }

    /// One of the controllers looks at everything it looks at.
    async fn controller(&mut self, which: u64) {
        if which == 1 {
            self.read_before = self.migrations.list().await.unwrap();
        }
        let (what, done) = match which {
            0 => (
                "instance",
                sweep(
                    &InstanceController::new(self.instances.clone()),
                    &self.instances,
                )
                .await
                .is_ok(),
            ),
            1 => (
                "migration",
                sweep(
                    &MigrationController::new(
                        self.instances.clone(),
                        self.migrations.clone(),
                        self.nodes.clone(),
                        CELL,
                    )
                    .believes_silence_at_once(),
                    &self.migrations,
                )
                .await
                .is_ok(),
            ),
            2 => {
                let recovery = RecoveryController::new(
                    self.instances.clone(),
                    self.nodes.clone(),
                    self.migrations.clone(),
                );
                ("recovery", sweep(&recovery, &self.instances).await.is_ok())
            }
            _ => ("scheduler", self.schedule().await),
        };
        self.note(&format!("{what} ({done})")).await;
        if which == 1 {
            let before = given_up(&self.read_before);
            let now = given_up(&self.migrations.list().await.unwrap());
            self.counts.given_up += now.difference(&before).count();
        }
    }

    /// It does not know yet that it leads no more, nor what has become of the moves since
    /// it has read them.
    async fn a_former_leader_goes_on(&mut self) {
        self.say("** a former leader goes on");
        let former = MigrationController::new(
            self.instances.clone(),
            self.migrations.clone(),
            self.nodes.clone(),
            CELL,
        )
        .believes_silence_at_once();
        for old in std::mem::take(&mut self.read_before) {
            let name = old.meta.name.to_string();
            let done = former.reconcile(&name, Some(&old)).await.is_ok();
            let is_deleted_since = match self.migrations.get(&name).await {
                Ok(Some(now)) => now.meta.is_deleting() && !old.meta.is_deleting(),
                _ => true,
            };
            self.counts.too_late += usize::from(is_deleted_since);
            self.note(&format!("the former leader, {name} ({done})"))
                .await;
            self.check();
        }
    }

    /// The real one: what recovery leaves behind has to be something it can place.
    async fn schedule(&mut self) -> bool {
        let scheduler = Scheduler::new(
            self.instances.clone(),
            self.nodes.clone(),
            StatusWriter::new(self.store.clone(), CELL, "instances", "scheduler"),
            CELL,
        );
        let before = self.without_a_node().await;
        let done = sweep(&scheduler, &self.instances).await.is_ok();
        self.counts.recovered += before.saturating_sub(self.without_a_node().await);
        done
    }

    /// Those that somebody has asked to be emptied.
    async fn empty_the_nodes(&mut self) {
        let evacuation = EvacuationController::new(
            self.instances.clone(),
            self.nodes.clone(),
            self.migrations.clone(),
        );
        let done = sweep(&evacuation, &self.nodes).await.is_ok();
        self.note(&format!("evacuation ({done})")).await;
    }

    async fn without_a_node(&self) -> usize {
        let mut without = 0;
        for (name, _) in GUESTS {
            let guest = self.instances.get(name).await;
            without += usize::from(matches!(guest, Ok(Some(i)) if i.spec.node.is_none()));
        }
        without
    }

    /// What the hypervisors do whether or not an agent looks.
    fn wire(&mut self) {
        for at in 0..self.machines.len() {
            for (guest, _) in GUESTS {
                let vmm = &self.machines[at].vmm;
                if !vmm.is_sending(guest) {
                    continue;
                }
                if self.running(guest).len() < 2 {
                    if vmm.land(guest).is_ok() {
                        self.said.push(format!("{guest} lands"));
                    }
                } else {
                    vmm.acknowledge(guest);
                    self.said.push(format!("the source of {guest} hears of it"));
                }
            }
        }
    }

    async fn a_turn_of_everybody(&mut self) {
        for which in [3, 2, 0, 1] {
            self.controller(which).await;
            self.check();
        }
        for at in 0..self.machines.len() {
            self.pass(at).await;
            self.check();
        }
        self.wire();
        self.check();
    }

    /// Everybody who is there goes on with what they do, for so long.
    async fn time_passes(&mut self, ticks: u64) {
        self.say(format!("** {}s pass", ticks * TICK.as_secs()));
        for _ in 0..ticks {
            self.everything_is_older().await;
            for machine in &self.machines {
                if machine.agent.is_none() || machine.line.cut.load(Ordering::SeqCst) {
                    machine.line.catch_up();
                }
            }
            for at in 0..self.machines.len() {
                self.pass(at).await;
                self.check();
            }
        }
    }

    async fn everything_is_older(&mut self) {
        let by = TICK.as_millis() as u64;
        for entry in self.store.list("/").await.unwrap() {
            let mut object: serde_json::Value = serde_json::from_slice(&entry.value).unwrap();
            make_older(&mut object, by);
            let bytes = serde_json::to_vec(&object).unwrap();
            self.store
                .put(&entry.key, bytes, Expect::Any)
                .await
                .unwrap();
        }
        for machine in &self.machines {
            machine.vmm.pretend_time_passed(TICK);
            match &machine.agent {
                Some(agent) => agent.pretend_time_passed(TICK),
                None => {
                    let file = machine.guests_file();
                    let Ok(bytes) = std::fs::read(&file) else {
                        continue;
                    };
                    let mut record: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
                    make_older(&mut record, by);
                    std::fs::write(&file, record.to_string()).unwrap();
                }
            }
        }
    }

    // ---- what happens to it -------------------------------------------------

    async fn step(&mut self) {
        let at = self.dice.below(3) as usize;
        let guest = GUESTS[self.dice.below(2) as usize].0;
        match self.dice.below(48) {
            0..=8 => self.pass(at).await,
            9..=15 => {
                let which = self.dice.below(4);
                self.controller(which).await;
            }
            16..=18 => self.wire(),
            19..=21 => self.a_turn_of_everybody().await,
            22..=24 => self.ask_for_a_move(guest).await,
            25 => self.delete_a_move().await,
            26 => {
                let ticks = self.dice.below(8) + 1;
                self.time_passes(ticks).await;
            }
            27 => {
                self.say(format!("** {} is cut off", NODES[at]));
                self.machines[at].line.cut.store(true, Ordering::SeqCst);
            }
            28 => {
                self.say(format!("** nothing is taken from {}", NODES[at]));
                self.machines[at].line.refuses.store(true, Ordering::SeqCst);
            }
            29 | 30 => self.is_heard_again(at),
            31 => {
                self.say(format!("** the agent of {} ends", NODES[at]));
                self.machines[at].agent = None;
            }
            32 | 33 => self.starts_again(at).await,
            34 => self.lose_power(at),
            35 => self.lose_the_file(at),
            36 | 37 => self.fence(at).await,
            38 => self.make_unreadable(guest).await,
            39 | 40 => self.lose_a_node(at).await,
            41 | 42 => self.comes_back(at).await,
            43 | 44 => self.change_the_policy(guest).await,
            45 | 46 => self.a_former_leader_goes_on().await,
            _ => {
                let behind = self.dice.below(2) as usize;
                self.say(format!("** lists for {}: {behind} behind", NODES[at]));
                self.machines[at]
                    .line
                    .behind
                    .store(behind, Ordering::SeqCst);
                if self.dice.below(2) == 0 {
                    self.mend().await;
                }
            }
        }
        self.check();
    }

    fn is_heard_again(&mut self, at: usize) {
        self.say(format!("** {} is heard again", NODES[at]));
        let line = &self.machines[at].line;
        line.cut.store(false, Ordering::SeqCst);
        line.refuses.store(false, Ordering::SeqCst);
    }

    async fn starts_again(&mut self, at: usize) {
        self.say(format!("** the agent of {} is started", NODES[at]));
        self.machines[at].has_power = true;
        self.machines[at].start_agent();
        self.pass(at).await;
    }

    /// With everything that ran there.
    fn lose_power(&mut self, at: usize) {
        self.say(format!("** {} loses its power", NODES[at]));
        let machine = &mut self.machines[at];
        machine.has_power = false;
        machine.agent = None;
        for (guest, _) in GUESTS {
            machine.vmm.kill_hypervisor(guest);
        }
    }

    /// It is gone, as before the first start of this version, or from another
    /// machine.
    fn lose_the_file(&mut self, at: usize) {
        let from = self.dice.below(3) as usize;
        let machine = &self.machines[at];
        if machine.agent.is_some() {
            return;
        }
        let _ = std::fs::remove_file(machine.guests_file());
        if from != at {
            let _ = std::fs::copy(self.machines[from].guests_file(), machine.guests_file());
        }
        self.say(format!("** {} has lost guests.json", NODES[at]));
    }

    /// An operator confirms that a node is off. Either they have turned it off, or
    /// they are wrong about it: then only its agent keeps the guests from running
    /// twice, which is the second barrier. It holds for those the agent had read
    /// may be started elsewhere, so here they are only wrong where nothing runs any
    /// more.
    async fn fence(&mut self, at: usize) {
        let id = NODES[at];
        if self.silence(id).await.as_secs() < FENCE_AFTER_S {
            return;
        }
        if self.machines[at].has_power {
            let has_ended = self.machines[at].fenced_itself && self.machines[at].runs().is_empty();
            if has_ended && self.dice.below(2) == 0 {
                self.say(format!("** {id} is taken for off, and is not"));
                self.counts.fenced_with_power_on += 1;
            } else {
                self.lose_power(at);
            }
        }
        self.say(format!("** the fencing of {id} is confirmed"));
        let mut node = self.node(id).await;
        node.meta.labels.insert(
            FENCED_HEARTBEAT_LABEL.into(),
            node.status.last_heartbeat.0.to_string(),
        );
        self.nodes
            .update(&node, &Writer::controller("operator"))
            .await
            .unwrap();
    }

    /// One after the other what loses a guest to another node. By chance alone
    /// that is rare, and most of what can go wrong comes after it.
    async fn lose_a_node(&mut self, at: usize) {
        if self.dice.below(2) == 0 {
            self.lose_power(at);
        } else {
            self.say(format!("** {} is cut off", NODES[at]));
            self.machines[at].line.cut.store(true, Ordering::SeqCst);
        }
        self.time_passes(7).await;
        // To get back what is on it.
        if self.dice.below(3) == 0 {
            for (guest, _) in GUESTS {
                self.change_the_policy(guest).await;
            }
        }
        self.fence(at).await;
        self.a_turn_of_everybody().await;
    }

    async fn change_the_policy(&mut self, name: &str) {
        let Ok(Some(mut guest)) = self.instances.get(name).await else {
            return;
        };
        guest.spec.on_node_loss = match guest.spec.on_node_loss {
            OnNodeLoss::Leave => OnNodeLoss::Restart,
            OnNodeLoss::Restart => OnNodeLoss::Leave,
        };
        guest.meta.generation += 1;
        self.say(format!("** {name}: {:?}", guest.spec.on_node_loss));
        if let Some(node) = &guest.status.node
            && self.silence(node).await.as_secs() >= FENCE_AFTER_S
        {
            self.counts.changed_too_late += 1;
        }
        self.instances
            .update(&guest, &Writer::controller("operator"))
            .await
            .unwrap();
    }

    async fn comes_back(&mut self, at: usize) {
        self.is_heard_again(at);
        if self.machines[at].agent.is_none() {
            self.starts_again(at).await;
        }
        self.a_turn_of_everybody().await;
    }

    async fn moves_of(&self, guest: &str) -> Vec<Migration> {
        let all = self.migrations.list().await.unwrap();
        all.into_iter().filter(|m| m.guest() == guest).collect()
    }

    /// As the API lets somebody ask: of a guest that runs, to a node that was heard
    /// from not long ago, and one at a time.
    async fn ask_for_a_move(&mut self, name: &str) {
        if self
            .unreadable
            .keys()
            .any(|key| key.contains("/migrations/"))
        {
            return;
        }
        let Ok(Some(guest)) = self.instances.get(name).await else {
            return;
        };
        let (Some(from), Some(holder)) = (&guest.spec.node, &guest.status.node) else {
            return;
        };
        let lost: Vec<&str> = ha::fenced_from(&guest.meta.labels).collect();
        let to = match self.dice.below(3) {
            0 => self.dice.of(&NODES),
            _ => {
                let mut known = NODES.into_iter().filter(|node| lost.contains(node));
                known.next_back().unwrap_or(self.dice.of(&NODES))
            }
        };
        if from != holder
            || from == to
            || guest.status.state != InstanceState::Running
            || self.moves_of(name).await.iter().any(handover::is_open)
            || self.silence(to).await > TAKEN_AS_A_DESTINATION
        {
            return;
        }
        self.moves += 1;
        let mode = match self.dice.below(4) {
            0 => MigrationMode::Reboot,
            _ => MigrationMode::Live,
        };
        let back = lost.contains(&to);
        self.counts.moved_back += usize::from(back);
        self.say(format!(
            "** {name} is to move to {to}, {mode:?}, back: {back}"
        ));
        let mut migration: Migration = Resource::new(
            meta(&format!("projects/p1/migrations/m{}", self.moves)),
            MigrationSpec {
                instance: name.into(),
                from_node: from.clone(),
                to_node: to.into(),
                mode,
                timeout_s: 300,
                ..Default::default()
            },
            MigrationStatus::default(),
        );
        migration.meta.created_at = Timestamp::now();
        self.migrations
            .create(&migration, &Writer::controller("api"))
            .await
            .unwrap();
    }

    async fn delete_a_move(&mut self) {
        let all = self.migrations.list().await.unwrap();
        let Some(mut migration) = all.into_iter().find(|m| !m.meta.is_deleting()) else {
            return;
        };
        self.say(format!("** {} is deleted", migration.meta.name));
        self.counts.moved += usize::from(migration.status.completed_at.is_some());
        migration.meta.deleted_at = Some(Timestamp::now());
        self.migrations
            .update(&migration, &Writer::controller("api"))
            .await
            .unwrap();
    }

    async fn make_unreadable(&mut self, guest: &str) {
        let (kind, name, field) = match self.dice.below(2) {
            0 => ("instances", guest.to_string(), "vcpus"),
            _ => {
                let all = self.migrations.list().await.unwrap();
                let Some(migration) = all.first() else {
                    return;
                };
                ("migrations", migration.meta.name.to_string(), "mode")
            }
        };
        let key = velstra_cloud_store::key_for(CELL, kind, &name);
        if self.unreadable.contains_key(&key) {
            return;
        }
        self.say(format!("** {name} cannot be read any more"));
        let was = self.set(&key, field, "of a later version".into()).await;
        self.unreadable.insert(key, (field, was));
    }

    async fn mend(&mut self) {
        self.say("** everything can be read again");
        for (key, (field, was)) in std::mem::take(&mut self.unreadable) {
            self.set(&key, field, was).await;
        }
    }

    async fn set(&self, key: &str, field: &str, value: serde_json::Value) -> serde_json::Value {
        let entry = self.store.get(key).await.unwrap().unwrap();
        let mut object: serde_json::Value = serde_json::from_slice(&entry.value).unwrap();
        let was = std::mem::replace(&mut object["spec"][field], value);
        let bytes = serde_json::to_vec(&object).unwrap();
        self.store.put(key, bytes, Expect::Any).await.unwrap();
        was
    }

    // ---- what has to hold ---------------------------------------------------

    /// What is stored about the guests, for the story of a walk that failed.
    async fn say_what_is_stored(&mut self) {
        for (name, _) in GUESTS {
            if let Ok(Some(guest)) = self.instances.get(name).await {
                self.say(format!(
                    "{name}: {:?} {:?}",
                    guest.meta.labels, guest.status
                ));
            }
        }
        for id in NODES {
            let node = self.node(id).await;
            self.say(format!(
                "{id}: {:?} {:?}",
                node.meta.labels, node.status.conditions
            ));
        }
        for migration in self.migrations.list().await.unwrap() {
            self.say(format!("{:?} {:?}", migration.spec, migration.status));
        }
    }

    async fn note(&mut self, who: &str) {
        let mut line = format!("{who:<12}");
        for (name, _) in GUESTS {
            let short = name.rsplit('/').next().unwrap();
            let runs = self.running(name);
            let at = match self.instances.get(name).await {
                Ok(Some(i)) => format!(
                    "{:?}/{:?} {:?} {:?}",
                    i.spec.node,
                    i.status.node,
                    i.status.state,
                    ha::fenced_from(&i.meta.labels).collect::<Vec<_>>()
                ),
                _ => "unreadable".to_string(),
            };
            line += &format!(" | {short} on {runs:?}: {at}");
        }
        for m in self.migrations.list().await.unwrap() {
            line += &format!(
                " | {} {:?} {:?}{}",
                m.meta.name.id(),
                m.status.receiver_state,
                m.status.completed_at.is_some(),
                if m.meta.is_deleting() {
                    " deleting"
                } else {
                    ""
                }
            );
        }
        self.said.push(line);
    }

    fn check(&self) {
        for (guest, _) in GUESTS {
            let running = self.running(guest);
            // Landed, and the source has not heard of it: its copy is paused.
            let paused = self.machines.iter().any(|m| m.vmm.is_sending(guest));
            assert!(
                running.len() < 2 || (running.len() == 2 && paused),
                "{guest} runs on {running:?}\n{}",
                self.story()
            );
        }
    }

    /// Whatever is broken stays broken, and everybody else goes on until nothing
    /// changes. A guest that runs nowhere then has a reason somebody can read.
    async fn nobody_lies_about_without_a_reason(&mut self) {
        self.say("** and now nothing new happens");
        self.time_passes(6).await;
        for _ in 0..12 {
            self.a_turn_of_everybody().await;
        }
        self.say_what_is_stored().await;
        for (name, _) in GUESTS {
            if !self.running(name).is_empty() {
                continue;
            }
            assert!(
                self.reason(name).await.is_some(),
                "{name} runs nowhere, and nothing says why\n{}",
                self.story()
            );
        }
    }

    async fn reason(&self, name: &str) -> Option<String> {
        let Ok(Some(guest)) = self.instances.get(name).await else {
            return Some("it cannot be read".into());
        };
        let said = guest
            .status
            .conditions
            .iter()
            .find(|c| c.status != ConditionStatus::True && c.kind != "Released");
        if let Some(said) = said {
            return Some(said.message.clone());
        }
        // It has a new node, and that one may not claim it while it cannot read
        // everything about it. Until then it says so for itself.
        let assigned = guest.spec.node.as_deref();
        if let Some(assigned) = assigned
            && guest.status.node.as_deref() != Some(assigned)
        {
            let node = self.node(assigned).await;
            let unread = node.status.conditions.iter().find(|c| {
                c.kind == "CellRead"
                    && c.status == ConditionStatus::False
                    && c.message.contains("migrations/")
            });
            if let Some(unread) = unread {
                return Some(unread.message.clone());
            }
        }
        // Whoever would have to say it cannot. The cell shows that on the node.
        for node in [&guest.status.node, &guest.spec.node].into_iter().flatten() {
            if self.silence(node).await.as_secs() >= FENCE_AFTER_S {
                return Some(format!("{node} is not heard"));
            }
            let node = self.node(node).await;
            let doubt = node
                .status
                .conditions
                .iter()
                .find(|c| c.kind == ha::GUESTS_KNOWN && c.status == ConditionStatus::False);
            if let Some(doubt) = doubt {
                return Some(doubt.message.clone());
            }
        }
        let migrations = self.moves_of(name).await;
        let open = migrations.iter().find(|m| handover::is_open(m))?;
        Some(migration_condition(open, Some(&guest), 0).message)
    }

    async fn everything_is_well_again(&mut self) {
        self.mend().await;
        for at in 0..self.machines.len() {
            self.is_heard_again(at);
            self.machines[at].line.behind.store(0, Ordering::SeqCst);
            if self.machines[at].agent.is_none() {
                self.starts_again(at).await;
            }
        }
        // Longer than the time any migration has.
        for _ in 0..4 {
            self.time_passes(5).await;
            for _ in 0..8 {
                self.a_turn_of_everybody().await;
            }
        }
        self.say_what_is_stored().await;
        for (name, _) in GUESTS {
            let running = self.running(name);
            assert_eq!(
                running.len(),
                1,
                "{name} runs on {running:?}\n{}",
                self.story()
            );
            let guest = self.instances.get(name).await.unwrap().unwrap();
            let on = Some(running[0]);
            let port = name.replace("/instances/", "/ports/");
            let host = self.fabric.host_of(&port);
            assert_eq!(host.as_deref(), on, "{port}\n{}", self.story());
            assert_eq!(guest.spec.node.as_deref(), on, "{}", self.story());
            assert_eq!(guest.status.node.as_deref(), on, "{}", self.story());
            assert_eq!(
                guest.status.state,
                InstanceState::Running,
                "{}",
                self.story()
            );
        }
        for machine in &self.machines {
            let node = self.node(machine.id).await;
            let doubt = node
                .status
                .conditions
                .iter()
                .find(|c| c.kind == ha::GUESTS_KNOWN && c.status == ConditionStatus::False);
            assert!(doubt.is_none(), "{doubt:?}\n{}", self.story());
        }
    }
}

/// Everything in this object that names a moment, `by` milliseconds earlier.
fn make_older(value: &mut serde_json::Value, by: u64) {
    const MOMENTS: [&str; 11] = [
        "last_heartbeat",
        "heartbeat",
        "heard_at",
        "created_at",
        "started_at",
        "completed_at",
        "deleted_at",
        "stop_requested_at",
        "since",
        "last_transition",
        FENCED_HEARTBEAT_LABEL,
    ];
    match value {
        serde_json::Value::Object(fields) => {
            for (name, value) in fields {
                if !MOMENTS.contains(&name.as_str()) {
                    make_older(value, by);
                } else if let Some(at) = value.as_i64().filter(|at| *at != 0) {
                    *value = at.saturating_sub_unsigned(by).into();
                } else if let Some(at) = value.as_str().and_then(|at| at.parse::<u64>().ok()) {
                    *value = (at - by).to_string().into();
                }
            }
        }
        serde_json::Value::Array(items) => {
            items.iter_mut().for_each(|item| make_older(item, by));
        }
        _ => {}
    }
}

/// The storage below the store fails over, and that takes longer than a node waits.
#[tokio::test]
async fn an_outage_of_the_store_ends_what_could_run_elsewhere_and_starts_it_again_once() {
    let [(restarts, _), (stays, _)] = GUESTS;
    let mut walk = Walk::new(0).await;
    let starts = |walk: &Walk, guest: &str| -> usize {
        let machines = walk.machines.iter();
        machines.map(|m| m.vmm.count(Fault::Start, guest)).sum()
    };
    let (home, before) = (walk.running(restarts), starts(&walk, restarts));
    let (stays_on, never_again) = (walk.running(stays), starts(&walk, stays));
    for machine in &walk.machines {
        machine.line.cut.store(true, Ordering::SeqCst);
    }
    walk.time_passes(FENCE_AFTER_S / TICK.as_secs() + 1).await;
    assert!(walk.running(restarts).is_empty(), "{}", walk.story());
    walk.time_passes(20).await;
    assert_eq!(walk.running(stays), stays_on, "{}", walk.story());
    assert_eq!(starts(&walk, restarts), before, "{}", walk.story());

    for at in 0..walk.machines.len() {
        walk.is_heard_again(at);
    }
    for _ in 0..6 {
        walk.a_turn_of_everybody().await;
        walk.time_passes(1).await;
    }
    assert_eq!(walk.running(restarts), home, "{}", walk.story());
    assert_eq!(starts(&walk, restarts), before + 1, "{}", walk.story());
    assert_eq!(walk.running(stays), stays_on, "{}", walk.story());
    assert_eq!(starts(&walk, stays), never_again, "{}", walk.story());
}

/// The store was away for all nodes at once. It hears them again, and is too busy
/// to answer a list for longer than a node takes to call itself stuck. That a node
/// is not ready keeps new guests away and does nothing to those it has.
#[tokio::test]
async fn nodes_that_get_nothing_done_after_an_outage_keep_their_guests() {
    let [(restarts, _), (stays, _)] = GUESTS;
    let deadline = FENCE_AFTER_S / TICK.as_secs();
    for (away, is_ended) in [(deadline - 1, false), (deadline + 1, true)] {
        let mut walk = Walk::new(0).await;
        let boots = |walk: &Walk, guest: &str| -> usize {
            walk.machines.iter().map(|m| m.vmm.boots(guest)).sum()
        };
        let home = GUESTS.map(|(guest, _)| walk.running(guest));
        let before = GUESTS.map(|(guest, _)| boots(&walk, guest));
        for machine in &walk.machines {
            machine.line.cut.store(true, Ordering::SeqCst);
        }
        walk.time_passes(away).await;
        // The silence has done this, and nothing after it does more.
        assert_eq!(walk.running(restarts).is_empty(), is_ended);

        for at in 0..walk.machines.len() {
            let line = &walk.machines[at].line;
            line.lists_nothing.store(true, Ordering::SeqCst);
            walk.is_heard_again(at);
            walk.pass(at).await;
        }
        let left = walk.running(restarts);
        for _ in 0..2 * 5 * 60 / TICK.as_secs() {
            walk.time_passes(1).await;
            walk.a_turn_of_everybody().await;
            walk.empty_the_nodes().await;
            assert_eq!(walk.running(restarts), left, "{}", walk.story());
            assert_eq!(walk.running(stays), home[1], "{}", walk.story());
        }
        for id in NODES {
            let node = walk.node(id).await;
            let ready = condition(&node.status.conditions, "Ready").unwrap();
            assert_eq!(ready.status, ConditionStatus::False, "{id}");
            assert_eq!(ready.reason, "PassIsStuck", "{id}");
            assert!(walk.silence(id).await < TICK, "{id} is heard");
            assert!(node.spec.schedulable && !node.spec.evacuate, "{id}");
            assert_eq!(ha::confirmed_heartbeat(&node.meta.labels), None, "{id}");
        }
        // One of them goes on before the others, and could take what they have.
        let first = &walk.machines[2].line;
        first.lists_nothing.store(false, Ordering::SeqCst);
        for _ in 0..3 {
            walk.time_passes(1).await;
            walk.a_turn_of_everybody().await;
            walk.empty_the_nodes().await;
        }
        let node = walk.node(NODES[2]).await;
        let ready = condition(&node.status.conditions, "Ready").unwrap();
        assert_eq!(ready.status, ConditionStatus::True);
        assert_eq!(walk.running(restarts), left, "{}", walk.story());
        assert_eq!(walk.running(stays), home[1], "{}", walk.story());
        for (at, (name, _)) in GUESTS.into_iter().enumerate() {
            let guest = walk.instances.get(name).await.unwrap().unwrap();
            assert_eq!(guest.spec.node.as_deref(), Some(NODES[at]), "{name}");
            assert!(walk.moves_of(name).await.is_empty(), "{name}");
            assert_eq!(boots(&walk, name), before[at], "{name}");
        }

        for machine in &walk.machines {
            machine.line.lists_nothing.store(false, Ordering::SeqCst);
        }
        for _ in 0..6 {
            walk.a_turn_of_everybody().await;
            walk.time_passes(1).await;
        }
        for id in NODES {
            let node = walk.node(id).await;
            let ready = condition(&node.status.conditions, "Ready").unwrap();
            assert_eq!(ready.status, ConditionStatus::True, "{id}");
        }
        let now = GUESTS.map(|(guest, _)| walk.running(guest));
        assert_eq!(now, home, "{}", walk.story());
        let after = GUESTS.map(|(guest, _)| boots(&walk, guest));
        assert_eq!(after, [before[0] + usize::from(is_ended), before[1]]);
    }
}

async fn walk(seed: u64) -> Counts {
    let mut walk = Walk::new(seed).await;
    for event in 1..=EVENTS {
        walk.step().await;
        if event % 45 == 0 {
            walk.nobody_lies_about_without_a_reason().await;
        }
    }
    walk.everything_is_well_again().await;
    walk.counts
}

#[tokio::test(flavor = "multi_thread")]
async fn no_order_of_events_runs_a_guest_twice_or_loses_one() {
    let seeds: Vec<u64> = match std::env::var("WALK") {
        Ok(one) => vec![one.parse().unwrap()],
        Err(_) => {
            let walks = std::env::var("WALKS").map_or(WALKS, |n| n.parse().unwrap());
            (0..walks).collect()
        }
    };
    let all = seeds.len() as u64;
    let mut walks = tokio::task::JoinSet::new();
    let mut names = BTreeMap::new();
    for seed in seeds {
        names.insert(walks.spawn(walk(seed)).id(), seed);
    }
    let mut total = Counts::default();
    let mut failed = Vec::new();
    while let Some(done) = walks.join_next().await {
        match done {
            Ok(counts) => {
                total.recovered += counts.recovered;
                total.moved += counts.moved;
                total.moved_back += counts.moved_back;
                total.fenced_with_power_on += counts.fenced_with_power_on;
                total.stopped_themselves += counts.stopped_themselves;
                total.changed_too_late += counts.changed_too_late;
                total.too_late += counts.too_late;
                total.given_up += counts.given_up;
            }
            Err(e) => failed.push(names[&e.id()]),
        }
    }
    failed.sort();
    assert!(failed.is_empty(), "{} of {all}: {failed:?}", failed.len());
    if all > 1 {
        let often = all as usize / 20;
        assert!(
            total.recovered > often
                && total.moved > often
                && total.moved_back > often
                && total.fenced_with_power_on > often
                && total.stopped_themselves > often
                && total.changed_too_late > often
                && total.too_late > often
                && total.given_up > 0,
            "these walks do not go where anything can happen: {total:?}"
        );
    }
}
