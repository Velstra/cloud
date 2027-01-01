//! At most one node runs a guest, whoever fails and whenever.
//!
//! A live migration is taken through one step at a time. After every prefix of
//! that sequence one participant fails: an agent is replaced or stays away, a
//! node loses its connection to the cell, a hypervisor ends, the controllers
//! stop, the last message between the two hypervisors is lost. Then everything
//! runs on. After every single step nobody may have started a second copy, and
//! in the end exactly one node runs the guest, and it is the one the record
//! names. The same again with the migration cancelled, before or after.
//!
//! Nothing here knows how the nodes agree. It only looks at what the machines
//! run and at what the cell has written down.
//!
//! The guest has two volumes that were attached to it. Its hypervisor is one that
//! tells the next one nothing about them. No volume may ever be written to from two
//! machines, or from any once nothing is written down about it.

use std::{
    collections::BTreeSet,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

mod common;

use common::Line;
use velstra_cloud_api::{Api, StaticTokenVerifier};
use velstra_cloud_controller::{
    attachment::AttachmentController, disk::DiskController, instance::InstanceController,
    migration::MigrationController, recovery::RecoveryController, sweep,
};
use velstra_cloud_model::{
    Writer,
    ha::{self, FENCED_HEARTBEAT_LABEL, OnNodeLoss},
    meta::{Meta, Placement, ResourceName, Timestamp},
    migration::{Migration, MigrationMode, MigrationSpec, MigrationStatus},
    resources::{
        AttachmentSpec, AttachmentStatus, DesiredState, Image, ImageFormat, ImageSpec, ImageStatus,
        Instance, InstanceSpec, InstanceState, InstanceStatus, NODE_RELEASE_FINALIZER, NetworkSpec,
        NetworkStatus, Node, NodeSpec, NodeStatus, PortSpec, PortStatus, Resource, VolumeSpec,
        VolumeStatus,
    },
    throttle::Limits,
};
use velstra_cloud_nodeagent::{
    Agent, AgentConfig, FakeDatapath, FakeNetwork, FakeVmm,
    fake::{FakeFabric, Fault},
};
use velstra_cloud_store::{Expect, MemoryStore, Store, TypedStore};

const REGION: &str = "eu-central";
const CELL: &str = "cell-1";
const TOKEN: &str = "e2e-token";
const GUEST: &str = "projects/p1/instances/i1";
const MOVE: &str = "projects/p1/migrations/m1";
const MOVE_AGAIN: &str = "projects/p1/migrations/m2";
const PORT: &str = "projects/p1/ports/web";
const NETWORK: &str = "projects/p1/networks/n1";
const IMAGE: &str = "projects/p1/images/sha256-abc";
const DATA: &str = "projects/p1/volumes/data";
const LOGS: &str = "projects/p1/volumes/logs";
/// Not attached to begin with.
const MORE: &str = "projects/p1/volumes/more";
const LIMITS: Limits = Limits {
    iops: 500,
    read_mibps: 40,
    write_mibps: 20,
};
const DIGEST: &str = "sha256:17bfebfb2d61335a30fb1119cc9894ed15605293c627cf8428f28864a832bf5a";

/// How many turns of the cell a failure lasts.
const OUTAGE: usize = 6;
/// How many turns the cell gets to come to rest once everything works again.
const RECOVERY: usize = 30;

// ---- the cell --------------------------------------------------------------

struct Machine {
    id: &'static str,
    vmm: Arc<FakeVmm>,
    datapath: Arc<FakeDatapath>,
    line: Arc<Line>,
    agent: Agent,
}

impl Machine {
    fn new(
        id: &'static str,
        store: &Arc<dyn Store>,
        network: &FakeNetwork,
        fabric: &FakeFabric,
    ) -> Self {
        let vmm = Arc::new(network.host(id));
        vmm.drive_transfers();
        vmm.receives_with_volumes(true);
        let datapath = Arc::new(fabric.datapath(id));
        let line = Arc::new(Line::to(store));
        let agent = agent(id, &line, &vmm, &datapath);
        Self {
            id,
            vmm,
            datapath,
            line,
            agent,
        }
    }

    /// The agent process ends and another one starts. It remembers nothing.
    fn replace_agent(&mut self) {
        self.agent = agent(self.id, &self.line, &self.vmm, &self.datapath);
    }
}

fn agent(id: &str, line: &Arc<Line>, vmm: &Arc<FakeVmm>, datapath: &Arc<FakeDatapath>) -> Agent {
    let mut config = AgentConfig::new(id, REGION, CELL);
    config.shared_state = true;
    // A turn of this cell takes no time at all.
    config.resend_after = std::time::Duration::ZERO;
    Agent::new(line.clone(), config, vmm.clone(), datapath.clone()).pretend_no_networks()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Actor {
    Controllers,
    Destination,
    Source,
    /// The two hypervisors, which go on whether or not an agent looks.
    Wire,
}

const TURN: [Actor; 4] = [
    Actor::Controllers,
    Actor::Destination,
    Actor::Source,
    Actor::Wire,
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Failure {
    SourceAgentReplaced,
    SourceAgentAway,
    SourceCutOff,
    SourceHypervisorDies,
    DestinationAgentReplaced,
    DestinationAgentAway,
    DestinationCutOff,
    DestinationHypervisorDies,
    ControllersAway,
    AcknowledgementLost,
    SourceHypervisorSilent,
    DestinationHypervisorSilent,
    ReceiverHalfMade,
    CancelInVain,
}

const FAILURES: [Failure; 14] = [
    Failure::SourceAgentReplaced,
    Failure::SourceAgentAway,
    Failure::SourceCutOff,
    Failure::SourceHypervisorDies,
    Failure::DestinationAgentReplaced,
    Failure::DestinationAgentAway,
    Failure::DestinationCutOff,
    Failure::DestinationHypervisorDies,
    Failure::ControllersAway,
    Failure::AcknowledgementLost,
    Failure::SourceHypervisorSilent,
    Failure::DestinationHypervisorSilent,
    Failure::ReceiverHalfMade,
    Failure::CancelInVain,
];

/// A migration is changed after it was asked for. The API refuses that. This is
/// written into the cell all the same, as an older API would have.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Edit {
    ToNode,
    FromNode,
    Guest,
    Cold,
    PostCopy,
}

const EDITS: [Edit; 5] = [
    Edit::ToNode,
    Edit::FromNode,
    Edit::Guest,
    Edit::Cold,
    Edit::PostCopy,
];

/// Who gets to look first when a node was lost. Nothing orders controllers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Order {
    RecoveryFirst,
    RecoveryAfterTheOthers,
}

impl Order {
    const ALL: [Order; 2] = [Order::RecoveryFirst, Order::RecoveryAfterTheOthers];
}

/// What there was before the migration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Before {
    /// The guest has only ever run on the source.
    Nothing,
    /// It ran on the destination, which was lost and fenced. Recovery started it
    /// on the source, and the destination is back, without it.
    LostThere,
}

impl Before {
    const ALL: [Before; 2] = [Before::Nothing, Before::LostThere];
}

struct Cell {
    address: String,
    /// The API, which ends with the scenario: there are thousands of them.
    server: tokio::task::JoinHandle<()>,
    instances: TypedStore<InstanceSpec, InstanceStatus>,
    migrations: TypedStore<MigrationSpec, MigrationStatus>,
    nodes: TypedStore<NodeSpec, NodeStatus>,
    attachments: TypedStore<AttachmentSpec, AttachmentStatus>,
    volumes: TypedStore<VolumeSpec, VolumeStatus>,
    fabric: FakeFabric,
    source: Machine,
    destination: Machine,
    /// A node that has nothing to do with it.
    bystander: Machine,
    /// The machine that has lost its power, and will not come back.
    dark: Option<Actor>,
    /// Steps taken, which also says whose turn it is.
    step: usize,
    /// Whoever is away, and the step at which it is back.
    away: Option<(Failure, usize)>,
    lose_acknowledgement: bool,
    acknowledgement_lost: bool,
    /// A hypervisor died with the only copy of the guest's memory, so starting
    /// it from its disk is all that is left. Never otherwise.
    memory_lost: bool,
    /// Fencing was confirmed and had not worked.
    fencing_failed: bool,
    /// How often the guest was started on the way to where the migration begins,
    /// beyond the one time it has to be.
    started_before: usize,
    /// What happened, for the sentence a failed test prints.
    said: Vec<String>,
}

impl Drop for Cell {
    fn drop(&mut self) {
        self.server.abort();
    }
}

fn meta(name: &str) -> Meta {
    Meta::new(
        ResourceName::parse(name).unwrap(),
        Placement::new(REGION, CELL),
    )
}

impl Cell {
    /// A guest running on the source, and a migration asked for.
    async fn moving() -> Cell {
        Self::moving_after(Before::Nothing).await
    }

    async fn moving_after(before: Before) -> Cell {
        let mut cell = match before {
            Before::Nothing => Self::with_a_guest_on("node-a").await,
            Before::LostThere => {
                let mut cell = Self::with_a_guest_on("node-b").await;
                cell.recover_from_the_destination().await;
                cell.destination.replace_agent();
                cell.dark = None;
                cell.destination.agent.resync().await;
                cell
            }
        };
        cell.ask_for_the_move().await;
        cell
    }

    /// The destination loses its power and is fenced, and the guest is started
    /// on the source.
    async fn recover_from_the_destination(&mut self) {
        self.register_nodes().await;
        self.lose_power(Actor::Destination);
        self.confirm_fencing(Actor::Destination).await;
        for _ in 0..4 {
            self.controllers().await;
            self.recover().await;
            self.source.agent.resync().await;
        }
        let story = self.said.join("\n");
        assert!(self.source.vmm.is_running(GUEST), "not recovered\n{story}");
        self.memory_lost = false;
        self.started_before = 1;
    }

    async fn with_a_guest_on(node: &str) -> Cell {
        let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let api = Api::new(
            store.clone(),
            REGION,
            CELL,
            Arc::new(StaticTokenVerifier::single(TOKEN)),
        )
        .with_cell_admins(vec!["dev".into()]);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            axum::serve(listener, velstra_cloud_api::server(api))
                .await
                .unwrap();
        });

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

        TypedStore::<NetworkSpec, NetworkStatus>::new(store.clone(), CELL, "networks")
            .create(
                &Resource::new(
                    meta(NETWORK),
                    NetworkSpec {
                        vni: 100,
                        mtu: 1450,
                        ..Default::default()
                    },
                    NetworkStatus::default(),
                ),
                &test,
            )
            .await
            .unwrap();
        TypedStore::<PortSpec, PortStatus>::new(store.clone(), CELL, "ports")
            .create(
                &Resource::new(
                    meta(PORT),
                    PortSpec {
                        network: NETWORK.into(),
                        node: Some(node.into()),
                        address: Some("10.0.0.5/24".into()),
                        ..Default::default()
                    },
                    PortStatus::default(),
                ),
                &test,
            )
            .await
            .unwrap();

        let (network, fabric) = (FakeNetwork::new(), FakeFabric::new());
        let cell = Cell {
            address,
            server,
            instances: TypedStore::new(store.clone(), CELL, "instances"),
            migrations: TypedStore::new(store.clone(), CELL, "migrations"),
            nodes: TypedStore::new(store.clone(), CELL, "nodes"),
            attachments: TypedStore::new(store.clone(), CELL, "attachments"),
            volumes: TypedStore::new(store.clone(), CELL, "volumes"),
            source: Machine::new("node-a", &store, &network, &fabric),
            destination: Machine::new("node-b", &store, &network, &fabric),
            bystander: Machine::new("node-c", &store, &network, &fabric),
            fabric,
            dark: None,
            step: 0,
            away: None,
            lose_acknowledgement: false,
            acknowledgement_lost: false,
            memory_lost: false,
            fencing_failed: false,
            started_before: 0,
            said: Vec::new(),
        };
        for name in [DATA, LOGS, MORE] {
            let status = VolumeStatus {
                at: Some(format!("rbd:volumes/{}", name.replace('/', "~"))),
                ..Default::default()
            };
            let spec = VolumeSpec {
                limits: LIMITS,
                ..Default::default()
            };
            let volume = Resource::new(meta(name), spec, status);
            cell.volumes.create(&volume, &test).await.unwrap();
        }
        // One state directory: the root disk is there on both machines.
        for machine in cell.machines() {
            machine.vmm.cache_image(DIGEST);
        }

        let mut guest: Instance = Resource::new(
            meta(GUEST),
            InstanceSpec {
                vcpus: 2,
                memory_mib: 2048,
                image: IMAGE.into(),
                root_disk_gib: 20,
                desired_state: DesiredState::Running,
                on_node_loss: OnNodeLoss::Restart,
                node: Some(node.into()),
                ports: vec![PORT.into()],
                volumes: vec![DATA.into(), LOGS.into()],
                ..Default::default()
            },
            InstanceStatus::default(),
        );
        guest.meta.add_finalizer(NODE_RELEASE_FINALIZER);
        cell.instances.create(&guest, &test).await.unwrap();
        for _ in 0..4 {
            cell.controllers().await;
            cell.source.agent.resync().await;
            cell.destination.agent.resync().await;
        }
        let machine = cell.machines().into_iter().find(|m| m.id == node).unwrap();
        assert!(machine.vmm.is_running(GUEST), "the guest never started");
        let open = machine.vmm.may_write();
        assert_eq!(open, [DATA, LOGS].map(String::from).into());
        cell
    }

    async fn ask_for_the_move(&mut self) {
        let mut migration: Migration = Resource::new(
            meta(MOVE),
            MigrationSpec {
                instance: GUEST.into(),
                from_node: "node-a".into(),
                to_node: "node-b".into(),
                ..Default::default()
            },
            MigrationStatus::default(),
        );
        migration.meta.created_at = Timestamp::now();
        self.migrations
            .create(&migration, &Writer::controller("test"))
            .await
            .unwrap();
        self.said.clear();
    }

    fn machines(&self) -> [&Machine; 3] {
        [&self.source, &self.destination, &self.bystander]
    }

    async fn controllers(&self) {
        let disks = DiskController::new(self.attachments.clone(), self.instances.clone())
            .with_nodes(self.nodes.clone());
        sweep(&disks, &self.instances).await.unwrap();
        let attached = AttachmentController::new(self.attachments.clone(), self.volumes.clone());
        sweep(&attached, &self.attachments).await.unwrap();
        sweep(
            &InstanceController::new(self.instances.clone()),
            &self.instances,
        )
        .await
        .unwrap();
        sweep(
            &MigrationController::new(
                self.instances.clone(),
                self.migrations.clone(),
                self.nodes.clone(),
                CELL,
            ),
            &self.migrations,
        )
        .await
        .unwrap();
    }

    /// Whether the guest runs on a node it could have been sent to.
    fn has_landed(&self) -> bool {
        self.destination.vmm.is_running(GUEST) || self.bystander.vmm.is_running(GUEST)
    }

    fn wire(&mut self) {
        if !self.source.vmm.is_sending(GUEST) {
            return;
        }
        if !self.has_landed() {
            if self.source.vmm.land(GUEST).is_ok() {
                self.said.push("the guest lands".into());
            }
        } else if self.lose_acknowledgement {
            self.source.vmm.lose_acknowledgement(GUEST);
            self.acknowledgement_lost = true;
            self.said.push("the source never hears of it".into());
        } else {
            self.source.vmm.acknowledge(GUEST);
            self.said.push("the source hears of it".into());
        }
    }

    fn is_away(&self, actor: Actor) -> bool {
        use Failure::*;
        self.dark == Some(actor)
            || matches!(
                (actor, self.away.map(|(who, _)| who)),
                (Actor::Source, Some(SourceAgentAway))
                    | (Actor::Destination, Some(DestinationAgentAway))
                    | (Actor::Controllers, Some(ControllersAway))
            )
    }

    /// One participant does its part.
    async fn take_step(&mut self) {
        if self.away.is_some_and(|(_, back)| self.step >= back) {
            self.away = None;
            self.source.line.cut.store(false, Ordering::SeqCst);
            self.destination.line.cut.store(false, Ordering::SeqCst);
            self.source.vmm.hear(GUEST);
            self.destination.vmm.hear(GUEST);
            self.said.push("everybody is back".into());
        }
        let actor = TURN[self.step % TURN.len()];
        self.step += 1;
        if !self.is_away(actor) {
            match actor {
                Actor::Controllers => self.controllers().await,
                Actor::Destination => {
                    self.destination.agent.resync().await;
                    self.bystander.agent.resync().await;
                }
                Actor::Source => {
                    self.source.agent.resync().await;
                }
                Actor::Wire => self.wire(),
            }
        }
        self.note(&format!("{actor:?}")).await;
        self.check();
        self.check_volumes().await;
    }

    /// Whoever attaches a volume next looks at what is written down.
    async fn check_volumes(&self) {
        let is_known = (self.acknowledgement_lost && self.starts() == 1) || self.fencing_failed;
        let mut written = BTreeSet::new();
        for volume in self.machines().iter().flat_map(|m| m.vmm.may_write()) {
            let story = || self.said.join("\n");
            let id = volume.rsplit('/').next().unwrap();
            let attachment = format!("projects/p1/attachments/i1-{id}");
            let attachment = self.attachments.get(&attachment).await.unwrap();
            assert!(
                attachment.is_some(),
                "{volume} is written to and attached to nothing\n{}",
                story()
            );
            let is_first = written.insert(volume.clone());
            assert!(
                is_first || is_known,
                "{volume} is written to from two nodes\n{}",
                story()
            );
        }
    }

    /// Both machines as the cell knows them: heard from a moment ago.
    async fn register_nodes(&self) {
        for id in ["node-a", "node-b"] {
            let node: Node = Resource::new(
                meta(&format!("nodes/{id}")),
                NodeSpec {
                    fence_after_s: 60,
                    schedulable: true,
                    ..Default::default()
                },
                NodeStatus {
                    shared_state: true,
                    shared_state_id: "one-directory".into(),
                    ..Default::default()
                },
            );
            let test = Writer::controller("test");
            if self
                .nodes
                .get(&node.meta.name.to_string())
                .await
                .unwrap()
                .is_none()
            {
                self.nodes.create(&node, &test).await.unwrap();
            }
            let mut node = self
                .nodes
                .get(&node.meta.name.to_string())
                .await
                .unwrap()
                .unwrap();
            node.status.last_heartbeat = Timestamp::now();
            self.nodes.update(&node, &Writer::agent(id)).await.unwrap();
        }
    }

    /// The machine loses its power: the agent, the guest and whatever was
    /// listening are gone, and nobody says so.
    fn lose_power(&mut self, who: Actor) {
        self.said.push(format!("** {who:?} loses its power"));
        self.dark = Some(who);
        self.notice_the_loss(who);
        let machine = match who {
            Actor::Source => &self.source,
            _ => &self.destination,
        };
        machine.vmm.kill_hypervisor(GUEST);
    }

    /// The operator has made sure that it is off, and says so.
    async fn confirm_fencing(&mut self, who: Actor) {
        self.said.push(format!("** {who:?} is confirmed to be off"));
        let id = match who {
            Actor::Source => "node-a",
            _ => "node-b",
        };
        let mut node = self
            .nodes
            .get(&format!("nodes/{id}"))
            .await
            .unwrap()
            .unwrap();
        node.meta.labels.insert(
            FENCED_HEARTBEAT_LABEL.into(),
            node.status.last_heartbeat.0.to_string(),
        );
        self.nodes
            .update(&node, &Writer::controller("operator"))
            .await
            .unwrap();
    }

    /// Recovery, an hour later, and a scheduler that has one node to choose.
    async fn recover(&mut self) {
        let left = match self.dark {
            Some(Actor::Source) => "node-b",
            _ => "node-a",
        };
        self.recover_on(left).await;
    }

    async fn recover_on(&mut self, left: &str) {
        let recovery = RecoveryController::new(
            self.instances.clone(),
            self.nodes.clone(),
            self.migrations.clone(),
        )
        .with_clock(|| Timestamp(Timestamp::now().0 + 3_600_000));
        sweep(&recovery, &self.instances).await.unwrap();
        let mut guest = self.instances.get(GUEST).await.unwrap().unwrap();
        if guest.spec.node.is_none() {
            guest.spec.node = Some(left.into());
            guest.meta.generation += 1;
            self.instances
                .update(&guest, &Writer::controller("scheduler"))
                .await
                .unwrap();
            self.said.push(format!("** scheduled on {left}"));
        }
    }

    fn notice_the_loss(&mut self, who: Actor) {
        let here = self.source.vmm.is_running(GUEST);
        let there = self.destination.vmm.is_running(GUEST);
        self.memory_lost |= match who {
            Actor::Source => here && !there,
            _ => there,
        };
    }

    fn fail(&mut self, failure: Failure) {
        self.said.push(format!("** {failure:?}"));
        let back = self.step + OUTAGE * TURN.len();
        match failure {
            Failure::SourceAgentReplaced => self.source.replace_agent(),
            Failure::DestinationAgentReplaced => self.destination.replace_agent(),
            Failure::SourceAgentAway => {
                self.source.replace_agent();
                self.away = Some((failure, back));
            }
            Failure::DestinationAgentAway => {
                self.destination.replace_agent();
                self.away = Some((failure, back));
            }
            Failure::ControllersAway => self.away = Some((failure, back)),
            Failure::SourceCutOff => {
                self.source.line.cut.store(true, Ordering::SeqCst);
                self.away = Some((failure, back));
            }
            Failure::DestinationCutOff => {
                self.destination.line.cut.store(true, Ordering::SeqCst);
                self.away = Some((failure, back));
            }
            Failure::SourceHypervisorDies => {
                self.notice_the_loss(Actor::Source);
                self.source.vmm.kill_hypervisor(GUEST);
            }
            Failure::DestinationHypervisorDies => {
                self.notice_the_loss(Actor::Destination);
                self.destination.vmm.kill_hypervisor(GUEST);
            }
            Failure::SourceHypervisorSilent => {
                self.source.vmm.silence(GUEST);
                self.away = Some((failure, back));
            }
            Failure::DestinationHypervisorSilent => {
                self.destination.vmm.silence(GUEST);
                self.away = Some((failure, back));
            }
            Failure::ReceiverHalfMade => self.destination.vmm.half_make_the_receiver(GUEST),
            Failure::CancelInVain => self.source.vmm.cancel_in_vain(GUEST),
            Failure::AcknowledgementLost => self.lose_acknowledgement = true,
        }
    }

    async fn cancel(&mut self) {
        self.said.push("** the migration is deleted".into());
        let answer = reqwest::Client::new()
            .delete(format!("{}/api/v1/{MOVE}", self.address))
            .bearer_auth(TOKEN)
            .send()
            .await
            .unwrap();
        // It may be over and gone already.
        let status = answer.status().as_u16();
        assert!(status < 300 || status == 404, "deleting answered {status}");
    }

    /// Which volumes the guest is to have from now on.
    async fn attach(&mut self, volumes: &[&str]) {
        self.said.push(format!("** it is to have {volumes:?}"));
        let mut guest = self.instances.get(GUEST).await.unwrap().unwrap();
        guest.spec.volumes = volumes.iter().map(|v| v.to_string()).collect();
        guest.meta.generation += 1;
        let api = Writer::controller("api");
        self.instances.update(&guest, &api).await.unwrap();
    }

    async fn edit(&mut self, edit: Edit) {
        let Some(mut migration) = self.migrations.get(MOVE).await.unwrap() else {
            return;
        };
        self.said
            .push(format!("** the migration is edited: {edit:?}"));
        let spec = &mut migration.spec;
        match edit {
            Edit::ToNode => spec.to_node = "node-c".into(),
            Edit::FromNode => spec.from_node = "node-c".into(),
            Edit::Guest => spec.instance = "projects/p1/instances/other".into(),
            Edit::Cold => spec.mode = MigrationMode::Reboot,
            Edit::PostCopy => spec.mode = MigrationMode::PostCopy,
        }
        migration.meta.generation += 1;
        self.migrations
            .update(&migration, &Writer::controller("api"))
            .await
            .unwrap();
    }

    fn starts(&self) -> usize {
        let boots: usize = self.machines().iter().map(|m| m.vmm.boots(GUEST)).sum();
        boots - self.started_before
    }

    /// The invariant, on the machines themselves.
    fn check(&self) {
        let here = self.source.vmm.is_running(GUEST);
        let there = self.has_landed();
        if self.destination.vmm.is_running(GUEST) && self.bystander.vmm.is_running(GUEST) {
            panic!("a third node runs the guest\n{}", self.said.join("\n"));
        }
        if !(here && there) {
            return;
        }
        // Landed, and the source has not heard of it: its copy is paused.
        if self.source.vmm.is_sending(GUEST) {
            return;
        }
        // The one case no control plane can prevent: the hypervisor of the
        // source resumes the guest on its own. Nobody started anything.
        if (self.acknowledgement_lost && self.starts() == 1) || self.fencing_failed {
            return;
        }
        panic!("two nodes run the guest\n{}", self.said.join("\n"));
    }

    async fn note(&mut self, who: &str) {
        let Some(instance) = self.instances.get(GUEST).await.unwrap() else {
            self.said
                .push(format!("{:>3} {who:<12} no guest", self.step));
            return;
        };
        let migration = self.migrations.get(MOVE).await.unwrap();
        self.said.push(format!(
            "{:>3} {who:<12} source runs={} sends={} | destination runs={} listens={} | \
             assigned={:?} held={:?} {:?} | {}",
            self.step,
            self.source.vmm.is_running(GUEST),
            self.source.vmm.is_sending(GUEST),
            self.destination.vmm.is_running(GUEST),
            self.destination.vmm.is_receiving(GUEST),
            instance.spec.node,
            instance.status.node,
            instance.status.state,
            match migration {
                None => "no migration".to_string(),
                Some(m) => format!("deleting={} {:?}", m.meta.is_deleting(), m.status),
            }
        ));
    }

    async fn is_over(&self) -> bool {
        self.migrations
            .get(MOVE)
            .await
            .unwrap()
            .is_none_or(|m| m.status.completed_at.is_some())
    }

    async fn recover_in(&mut self, order: Order) {
        for _ in 0..RECOVERY {
            match order {
                Order::RecoveryFirst => self.recover().await,
                Order::RecoveryAfterTheOthers => {
                    // All that the other controllers have to say about it, before
                    // recovery looks for the first time.
                    for _ in 0..8 {
                        self.controllers().await;
                    }
                    self.recover().await;
                }
            }
            for _ in TURN {
                self.take_step().await;
            }
        }
    }

    /// A second migration of the same guest to the same node, asked for at once.
    async fn move_again(&mut self) {
        self.said.push("** and a new one is asked for".into());
        let mut migration: Migration = Resource::new(
            meta(MOVE_AGAIN),
            MigrationSpec {
                instance: GUEST.into(),
                from_node: "node-a".into(),
                to_node: "node-b".into(),
                ..Default::default()
            },
            MigrationStatus::default(),
        );
        migration.meta.created_at = Timestamp::now();
        self.migrations
            .create(&migration, &Writer::controller("test"))
            .await
            .unwrap();
    }

    async fn come_to_rest(&mut self) {
        for _ in 0..(OUTAGE + RECOVERY) * TURN.len() {
            self.take_step().await;
        }
    }

    /// Exactly one node runs the guest, and it is the one that is written down.
    async fn check_the_end(&self, cancelled: bool) {
        let story = self.said.join("\n");
        let instance = self.instances.get(GUEST).await.unwrap().unwrap();
        let running: Vec<&str> = self
            .machines()
            .into_iter()
            .filter(|m| m.vmm.is_running(GUEST))
            .map(|m| m.id)
            .collect();
        assert_eq!(running.len(), 1, "it runs on {running:?}\n{story}");
        assert_eq!(instance.spec.node.as_deref(), Some(running[0]), "{story}");
        assert_eq!(instance.status.node.as_deref(), Some(running[0]), "{story}");
        assert_eq!(instance.status.state, InstanceState::Running, "{story}");
        assert_eq!(
            self.fabric.host_of(PORT).as_deref(),
            Some(running[0]),
            "its traffic goes to another node\n{story}"
        );
        self.check_its_volumes(&instance, running[0]).await;
        // A restart from disk loses everything the guest had not written, so it
        // does not pass for a guest that was saved.
        if !self.memory_lost {
            assert_eq!(self.starts(), 1, "it was restarted from its disk\n{story}");
        }
        if cancelled {
            assert!(
                self.migrations.get(MOVE).await.unwrap().is_none(),
                "the deleted migration never went away\n{story}"
            );
            assert!(!self.destination.vmm.is_receiving(GUEST), "{story}");
        }
    }
}

impl Cell {
    /// The guest has what it is to have, limited as it is to be, and nothing else is
    /// open or attached anywhere.
    async fn check_its_volumes(&self, guest: &Instance, node: &str) {
        let story = self.said.join("\n");
        let wanted: BTreeSet<String> = guest.spec.volumes.iter().cloned().collect();
        for machine in self.machines() {
            let open = machine.vmm.may_write();
            if machine.id != node {
                assert!(open.is_empty(), "{open:?} on {}\n{story}", machine.id);
                continue;
            }
            assert_eq!(open, wanted, "{story}");
            for volume in &wanted {
                let limits = machine.vmm.throttle_on(volume);
                assert_eq!(limits, Some(LIMITS), "{volume}\n{story}");
            }
        }
        let attached = self.attachments.list().await.unwrap();
        let volumes: BTreeSet<String> = attached.iter().map(|a| a.spec.volume.clone()).collect();
        assert_eq!(volumes, wanted, "{story}");
        for attachment in attached {
            let (name, status) = (&attachment.meta.name, &attachment.status);
            assert_eq!(attachment.spec.node, node, "{name}\n{story}");
            assert_eq!(status.node.as_deref(), Some(node), "{name}\n{story}");
            assert!(status.attached, "{name}\n{story}");
        }
    }
}

async fn length() -> usize {
    length_after(Before::Nothing).await
}

/// How many steps an undisturbed migration takes.
async fn length_after(before: Before) -> usize {
    let mut cell = Cell::moving_after(before).await;
    while !cell.is_over().await {
        cell.take_step().await;
        assert!(
            cell.step < 100,
            "the undisturbed migration never finished\n{}",
            cell.said.join("\n")
        );
    }
    let steps = cell.step;
    // Its attachments follow once the cell has seen where it is.
    cell.come_to_rest().await;
    cell.check_the_end(false).await;
    assert!(cell.destination.vmm.is_running(GUEST));
    assert_eq!(cell.starts(), 1, "the guest was restarted on the way");
    steps
}

/// Run every scenario, and report all that went wrong rather than the first.
async fn all<F>(scenarios: Vec<(String, F)>)
where
    F: Future<Output = ()> + Send + 'static,
{
    let count = scenarios.len();
    let limit = Arc::new(tokio::sync::Semaphore::new(16));
    let running: Vec<_> = scenarios
        .into_iter()
        .map(|(name, scenario)| {
            let limit = limit.clone();
            let task = tokio::spawn(async move {
                let _turn = limit.acquire_owned().await.unwrap();
                scenario.await;
            });
            (name, task)
        })
        .collect();
    let mut failed = Vec::new();
    for (name, task) in running {
        if let Err(e) = task.await {
            let why = e
                .try_into_panic()
                .ok()
                .and_then(|p| p.downcast_ref::<String>().cloned())
                .unwrap_or_default();
            failed.push((name, why.lines().next().unwrap_or_default().to_string()));
        }
    }
    assert!(
        failed.is_empty(),
        "{} of {count} went wrong:\n{}",
        failed.len(),
        failed
            .iter()
            .map(|(name, why)| format!("  {name}: {why}"))
            .collect::<Vec<_>>()
            .join("\n")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_migration_that_nobody_disturbs_moves_the_guest_and_does_not_restart_it() {
    for before in Before::ALL {
        length_after(before).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_migration_deleted_at_any_moment_leaves_one_guest() {
    for before in Before::ALL {
        let steps = length_after(before).await;
        all((0..=steps)
            .map(|at| {
                (format!("{before:?}: deleted after step {at}"), async move {
                    let mut cell = Cell::moving_after(before).await;
                    for _ in 0..at {
                        cell.take_step().await;
                    }
                    cell.cancel().await;
                    cell.come_to_rest().await;
                    cell.check_the_end(true).await;
                })
            })
            .collect())
        .await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn whoever_fails_at_any_moment_leaves_one_guest() {
    for before in Before::ALL {
        let steps = length_after(before).await;
        all((0..=steps)
            .flat_map(|at| FAILURES.map(|failure| (at, failure)))
            .map(|(at, failure)| {
                (
                    format!("{before:?}: {failure:?} after step {at}"),
                    async move {
                        let mut cell = Cell::moving_after(before).await;
                        for _ in 0..at {
                            cell.take_step().await;
                        }
                        cell.fail(failure);
                        cell.come_to_rest().await;
                        cell.check_the_end(false).await;
                    },
                )
            })
            .collect())
        .await;
    }
}

/// Both together, in either order. The first of the two things people do when
/// a migration looks stuck is to delete it.
#[tokio::test(flavor = "multi_thread")]
async fn a_failure_and_a_deletion_leave_one_guest() {
    for before in Before::ALL {
        let steps = length_after(before).await;
        all((0..=steps)
            .flat_map(|first| (0..=steps + 4).map(move |second| (first, second)))
            .flat_map(|(fails, deleted)| FAILURES.map(|failure| (fails, deleted, failure)))
            // All of them once is enough to find what the two have to do with each
            // other; the rest is about what the mark on the guest adds.
            .filter(|(fails, deleted, _)| before == Before::Nothing || (fails + deleted) % 5 == 0)
            .map(|(fails, deleted, failure)| {
                (
                    format!(
                        "{before:?}: {failure:?} after step {fails}, deleted after step {deleted}"
                    ),
                    async move {
                        let mut cell = Cell::moving_after(before).await;
                        for step in 0..=fails.max(deleted) {
                            if step == fails {
                                cell.fail(failure);
                            }
                            if step == deleted {
                                cell.cancel().await;
                            }
                            cell.take_step().await;
                        }
                        cell.come_to_rest().await;
                        cell.check_the_end(true).await;
                    },
                )
            })
            .collect())
        .await;
    }
}

/// A machine that is gone for good, at every step. Until somebody confirms that
/// it is off, nothing is started: it could be running the guest unheard. Once
/// they have, the guest runs on the machine that is left.
#[tokio::test(flavor = "multi_thread")]
async fn a_node_that_never_returns_costs_a_confirmation_and_not_the_guest() {
    for before in Before::ALL {
        let steps = length_after(before).await;
        all((0..=steps + 4)
            .flat_map(|at| [Actor::Source, Actor::Destination].map(|who| (at, who)))
            .flat_map(|(at, who)| [false, true].map(|deleted| (at, who, deleted)))
            .flat_map(|(at, who, deleted)| Order::ALL.map(|order| (at, who, deleted, order)))
            .map(|(at, who, deleted, order)| {
                let also = if deleted { ", and is deleted" } else { "" };
                (
                    format!("{before:?}: {who:?} is lost after step {at}{also}, {order:?}"),
                    async move {
                        let mut cell = Cell::moving_after(before).await;
                        cell.register_nodes().await;
                        for _ in 0..at {
                            cell.take_step().await;
                        }
                        let was_there = match who {
                            Actor::Source => cell.source.vmm.is_running(GUEST),
                            _ => cell.destination.vmm.is_running(GUEST),
                        };
                        cell.lose_power(who);
                        if deleted {
                            cell.cancel().await;
                        }
                        cell.recover_in(order).await;
                        let story = cell.said.join("\n");
                        assert_eq!(cell.starts(), 1, "started on a guess\n{story}");

                        cell.confirm_fencing(who).await;
                        cell.recover_in(order).await;
                        cell.check_the_end(deleted).await;
                        let left = if who == Actor::Source {
                            "node-b"
                        } else {
                            "node-a"
                        };
                        let story = cell.said.join("\n");
                        let holder = cell
                            .instances
                            .get(GUEST)
                            .await
                            .unwrap()
                            .unwrap()
                            .status
                            .node;
                        assert_eq!(holder.as_deref(), Some(left), "{story}");

                        if !was_there {
                            return;
                        }
                        // The machine comes back, and it was never off.
                        cell.fencing_failed = true;
                        cell.dark = None;
                        let machine = match who {
                            Actor::Source => &cell.source,
                            _ => &cell.destination,
                        };
                        machine.vmm.start_detached(GUEST);
                        cell.come_to_rest().await;
                        cell.check_the_end(deleted).await;
                    },
                )
            })
            .collect())
        .await;
    }
}

/// The API refuses this. It is what a cell sees whose API is older than its
/// nodes, and the nodes have to hold on their own.
#[tokio::test(flavor = "multi_thread")]
async fn a_second_migration_right_behind_a_deleted_one_leaves_one_guest() {
    for before in Before::ALL {
        let steps = length_after(before).await;
        all((0..=steps)
        .flat_map(|deleted| (0..6).map(move |later| (deleted, later)))
        .map(|(deleted, later)| {
            (
                format!("{before:?}: deleted after step {deleted}, asked for again {later} steps later"),
                async move {
                    let mut cell = Cell::moving_after(before).await;
                    for _ in 0..deleted {
                        cell.take_step().await;
                    }
                    cell.cancel().await;
                    for _ in 0..later {
                        cell.take_step().await;
                    }
                    cell.move_again().await;
                    cell.come_to_rest().await;
                    cell.check_the_end(true).await;
                    assert!(
                        cell.destination.vmm.is_running(GUEST),
                        "the second one never moved it\n{}",
                        cell.said.join("\n")
                    );
                },
            )
        })
        .collect())
    .await;
    }
}

/// What a tenant does to the guest while an operator is moving it.
#[tokio::test(flavor = "multi_thread")]
async fn a_guest_that_is_stopped_or_deleted_on_the_way_runs_nowhere_afterwards() {
    let steps = length().await;
    all((0..=steps)
        .flat_map(|at| [false, true].map(|delete| (at, delete)))
        .map(|(at, delete)| {
            let what = if delete { "deleted" } else { "stopped" };
            (format!("the guest is {what} after step {at}"), async move {
                let mut cell = Cell::moving().await;
                for _ in 0..at {
                    cell.take_step().await;
                }
                let mut guest = cell.instances.get(GUEST).await.unwrap().unwrap();
                if delete {
                    guest.meta.deleted_at = Some(Timestamp::now());
                } else {
                    guest.spec.desired_state = DesiredState::Stopped;
                    guest.meta.generation += 1;
                }
                cell.instances
                    .update(&guest, &Writer::controller("api"))
                    .await
                    .unwrap();
                cell.said.push(format!("** the guest is {what}"));
                for _ in 0..(OUTAGE + RECOVERY) * TURN.len() {
                    if cell.instances.get(GUEST).await.unwrap().is_none() {
                        break;
                    }
                    cell.take_step().await;
                }
                let story = cell.said.join("\n");
                assert!(!cell.source.vmm.is_running(GUEST), "{story}");
                assert!(!cell.destination.vmm.is_running(GUEST), "{story}");
                assert_eq!(cell.starts(), 1, "{story}");
                let left = cell.instances.get(GUEST).await.unwrap();
                assert_eq!(left.is_none(), delete, "{story}");
            })
        })
        .collect())
    .await;
}

/// Once a node has taken a migration up, the other one acts on what that node
/// reports. Read as something else than what it was taken up as, the same report
/// lets the source give the guest to a node that never had it.
#[tokio::test(flavor = "multi_thread")]
async fn a_migration_edited_at_any_moment_leaves_one_guest() {
    let steps = length().await;
    all((0..=steps)
        .flat_map(|at| EDITS.map(|edit| (at, edit)))
        .flat_map(|(at, edit)| [false, true].map(|deleted| (at, edit, deleted)))
        .map(|(at, edit, deleted)| {
            let also = if deleted { " and deleted" } else { "" };
            (
                format!("{edit:?} edited{also} after step {at}"),
                async move {
                    let mut cell = Cell::moving().await;
                    // A guest is given only to a node that is heard from.
                    cell.register_nodes().await;
                    for _ in 0..at {
                        cell.take_step().await;
                    }
                    let taken_up = cell
                        .migrations
                        .get(MOVE)
                        .await
                        .unwrap()
                        .is_none_or(|m| m.status.node.is_some());
                    cell.edit(edit).await;
                    if deleted {
                        cell.cancel().await;
                    }
                    // A cold move stops the guest and starts it from its disk.
                    cell.memory_lost |= edit == Edit::Cold && !taken_up;
                    cell.come_to_rest().await;
                    cell.check_the_end(deleted).await;
                    if taken_up && !deleted {
                        assert!(
                            cell.destination.vmm.is_running(GUEST),
                            "it was taken up and never moved\n{}",
                            cell.said.join("\n")
                        );
                    }
                },
            )
        })
        .collect())
    .await;
}

/// A live migration promises that the guest runs on. When its hypervisor ended
/// after it had arrived, it was started from its disk, and the migration says
/// so. It never says it of a guest that kept running.
#[tokio::test(flavor = "multi_thread")]
async fn a_guest_that_was_started_from_its_disk_on_arrival_is_reported_as_such() {
    let steps = length().await;
    let restarted = Arc::new(AtomicBool::new(false));
    all((0..steps)
        .map(|at| {
            let seen = restarted.clone();
            (format!("lost after step {at}"), async move {
                let mut cell = Cell::moving().await;
                for _ in 0..at {
                    cell.take_step().await;
                }
                cell.fail(Failure::DestinationHypervisorDies);
                while !cell.is_over().await {
                    cell.take_step().await;
                    assert!(cell.step < 300, "{}", cell.said.join("\n"));
                }
                let migration = cell.migrations.get(MOVE).await.unwrap().unwrap();
                let guest = cell.instances.get(GUEST).await.unwrap().unwrap();
                let moved = velstra_cloud_model::migration::migration_condition(
                    &migration,
                    Some(&guest),
                    0,
                );
                let booted = cell.destination.vmm.boots(GUEST) > 0;
                assert_eq!(
                    moved.message.contains("started again from its disk"),
                    booted,
                    "{}\n{}",
                    moved.message,
                    cell.said.join("\n")
                );
                if booted {
                    seen.store(true, Ordering::SeqCst);
                }
            })
        })
        .collect())
    .await;
    assert!(restarted.load(Ordering::SeqCst), "no scenario restarted it");
}

/// The other node cannot be reached, and somebody stops the guest or deletes it.
/// While that has to wait, the guest says for whom.
#[tokio::test(flavor = "multi_thread")]
async fn a_guest_that_cannot_be_stopped_yet_says_whom_it_waits_for() {
    let steps = length().await;
    let waited = Arc::new(AtomicBool::new(false));
    all((0..=steps)
        .flat_map(|at| [false, true].map(|delete| (at, delete)))
        .map(|(at, delete)| {
            let seen = waited.clone();
            let what = if delete { "deleted" } else { "stopped" };
            (format!("{what} after step {at}"), async move {
                let mut cell = Cell::moving().await;
                for _ in 0..at {
                    cell.take_step().await;
                }
                cell.fail(Failure::DestinationCutOff);
                cell.away = Some((Failure::DestinationCutOff, usize::MAX));
                // The wire is cut as well, so nothing arrives any more.
                let mut guest = cell.instances.get(GUEST).await.unwrap().unwrap();
                if delete {
                    guest.meta.deleted_at = Some(Timestamp::now());
                } else {
                    guest.spec.desired_state = DesiredState::Stopped;
                    guest.meta.generation += 1;
                }
                cell.instances
                    .update(&guest, &Writer::controller("api"))
                    .await
                    .unwrap();
                for _ in 0..OUTAGE {
                    cell.controllers().await;
                    cell.source.agent.resync().await;
                }
                let Some(guest) = cell.instances.get(GUEST).await.unwrap() else {
                    return;
                };
                if !cell.source.vmm.is_running(GUEST)
                    || guest.status.node.as_deref() != Some("node-a")
                {
                    return;
                }
                assert!(
                    guest
                        .status
                        .conditions
                        .iter()
                        .any(|c| c.message.contains("node-b")),
                    "it runs on and nobody says why: {:?}\n{}",
                    guest.status.conditions,
                    cell.said.join("\n")
                );
                seen.store(true, Ordering::SeqCst);
            })
        })
        .collect())
    .await;
    assert!(waited.load(Ordering::SeqCst), "no scenario had to wait");
}

/// The migration says that the guest runs on the other node, and nobody can read
/// it: as after a restore, or in the middle of an upgrade.
#[tokio::test(flavor = "multi_thread")]
async fn a_guest_is_not_recovered_beside_a_migration_nobody_can_read() {
    let steps = length().await;
    all((0..steps)
        .map(|at| {
            (format!("unreadable after step {at}"), async move {
                let mut cell = Cell::moving().await;
                cell.register_nodes().await;
                for _ in 0..at {
                    cell.take_step().await;
                }
                let store = cell.source.line.inner.clone();
                let key = velstra_cloud_store::key_for(CELL, "migrations", MOVE);
                let entry = store.get(&key).await.unwrap().unwrap();
                let mut object: serde_json::Value = serde_json::from_slice(&entry.value).unwrap();
                object["spec"]["mode"] = "Teleport".into();
                let garbled = serde_json::to_vec(&object).unwrap();
                store.put(&key, garbled, Expect::Any).await.unwrap();

                let landed = cell.destination.vmm.is_running(GUEST);
                let assigned = cell.instances.get(GUEST).await.unwrap().unwrap().spec.node;
                cell.lose_power(Actor::Source);
                cell.confirm_fencing(Actor::Source).await;
                let recovery = RecoveryController::new(
                    cell.instances.clone(),
                    cell.nodes.clone(),
                    cell.migrations.clone(),
                )
                .with_clock(|| Timestamp(Timestamp::now().0 + 3_600_000));
                sweep(&recovery, &cell.instances).await.unwrap();
                let guest = cell.instances.get(GUEST).await.unwrap().unwrap();
                assert_eq!(
                    guest.spec.node, assigned,
                    "given away while it may run on node-b (it does: {landed})"
                );
            })
        })
        .collect())
    .await;
}

/// The destination was fenced, and was not off: it comes back still running the
/// guest that recovery has started on the source since. What runs there is not
/// the guest that is to arrive, however early the migration is asked for.
#[tokio::test(flavor = "multi_thread")]
async fn a_guest_that_outlived_its_fencing_is_not_taken_for_the_one_that_arrives() {
    all((0..12)
        .map(|later| {
            (format!("{later} steps after the return"), async move {
                let mut cell = Cell::with_a_guest_on("node-b").await;
                cell.recover_from_the_destination().await;
                cell.fencing_failed = true;
                cell.destination.vmm.start_detached(GUEST);
                cell.destination.replace_agent();
                cell.dark = None;
                // Heard again, which is all it takes to be a destination.
                cell.register_nodes().await;
                for _ in 0..later {
                    cell.take_step().await;
                }
                cell.ask_for_the_move().await;
                while cell.destination.vmm.is_running(GUEST) {
                    cell.take_step().await;
                    let story = cell.said.join("\n");
                    assert!(cell.source.vmm.is_running(GUEST), "{story}");
                    assert!(!cell.source.vmm.is_sending(GUEST), "{story}");
                    assert!(cell.step < 100, "{story}");
                }
                cell.fencing_failed = false;
                cell.come_to_rest().await;
                cell.check_the_end(false).await;
                let story = cell.said.join("\n");
                assert!(cell.destination.vmm.is_running(GUEST), "{story}");
            })
        })
        .collect())
    .await;
}

/// The same by a cold move, which has no receiver that would tell the two apart.
/// The guest is stopped on the source once nothing old is left where it goes, and
/// not a step earlier: the old copy would be taken for the guest, on a disk that
/// has been written to since.
#[tokio::test(flavor = "multi_thread")]
async fn a_cold_move_does_not_take_up_a_guest_that_outlived_its_fencing() {
    let cases = (0..12).flat_map(|away| [0, 9].map(|hangs| (away, hangs)));
    all(cases
        .map(|(away, hangs)| {
            let case = format!("its agent is away for {away} steps, the guest ends after {hangs}");
            (case, async move {
                let mut cell = Cell::with_a_guest_on("node-b").await;
                cell.recover_from_the_destination().await;
                cell.fencing_failed = true;
                let vmm = cell.destination.vmm.clone();
                vmm.start_detached(GUEST);
                vmm.fail(Fault::Stop, GUEST, "it does not end");
                cell.destination.replace_agent();
                cell.dark = None;
                cell.ask_for_the_move().await;
                cell.edit(Edit::Cold).await;
                cell.away = Some((Failure::DestinationAgentAway, away));
                let from = cell.step;
                while vmm.is_running(GUEST) {
                    if cell.step - from >= away + hangs {
                        vmm.heal(Fault::Stop, GUEST);
                    }
                    cell.take_step().await;
                    let story = cell.said.join("\n");
                    assert!(cell.source.vmm.is_running(GUEST), "{story}");
                    assert!(cell.step < 100, "{story}");
                }
                cell.fencing_failed = false;
                // A cold move is a start from the disk.
                cell.memory_lost = true;
                cell.come_to_rest().await;
                cell.check_the_end(false).await;
                let story = cell.said.join("\n");
                assert!(cell.destination.vmm.is_running(GUEST), "{story}");
                assert!(cell.is_over().await, "{story}");
            })
        })
        .collect())
    .await;
}

/// The cell does not hear the destination, and the source reaches it all the
/// same. After its deadline nothing of a guest may begin to run there: by then an
/// operator may have been told that nothing does.
#[tokio::test(flavor = "multi_thread")]
async fn nothing_arrives_at_a_node_that_has_not_been_heard_for_too_long() {
    for has_begun in [false, true] {
        let mut cell = Cell::moving().await;
        cell.register_nodes().await;
        while cell.source.vmm.is_sending(GUEST) != has_begun
            || !cell.destination.vmm.is_receiving(GUEST)
        {
            cell.take_step().await;
            assert!(cell.step < 100, "{}", cell.said.join("\n"));
        }
        cell.destination.line.cut.store(true, Ordering::SeqCst);
        let agent = &cell.destination.agent;
        agent.pretend_last_report_was(std::time::Duration::from_secs(600));
        agent.resync().await;
        assert!(!cell.destination.vmm.is_receiving(GUEST));
        assert!(cell.source.vmm.land(GUEST).is_err(), "it still arrives");
        cell.source.agent.resync().await;
        assert!(cell.source.vmm.is_running(GUEST));
        assert_eq!(cell.starts(), 1);
    }
}

/// Controllers that do not take the mark off the guest, because they are down or
/// from before this rule. The guest stays where it is, and the migration says
/// what it waits for.
#[tokio::test(flavor = "multi_thread")]
async fn nothing_is_sent_to_a_node_whose_hold_on_the_guest_is_still_marked_as_ended() {
    let mut cell = Cell::moving_after(Before::LostThere).await;
    for _ in 0..OUTAGE * TURN.len() {
        cell.take_step().await;
        let mut guest = cell.instances.get(GUEST).await.unwrap().unwrap();
        if !ha::taken_from(&guest.meta.labels, Some("node-a"), "node-b") {
            guest
                .meta
                .labels
                .insert(ha::FENCED_FROM_LABEL.into(), "node-b".into());
            cell.instances
                .update(&guest, &Writer::controller("an older one"))
                .await
                .unwrap();
        }
    }
    let story = cell.said.join("\n");
    assert!(cell.source.vmm.is_running(GUEST), "{story}");
    assert!(!cell.source.vmm.is_sending(GUEST), "{story}");
    assert_eq!(cell.starts(), 1, "{story}");
    let migration = cell.migrations.get(MOVE).await.unwrap().unwrap();
    let guest = cell.instances.get(GUEST).await.unwrap().unwrap();
    let moved = velstra_cloud_model::migration::migration_condition(&migration, Some(&guest), 0);
    assert_eq!(moved.reason, "WaitingForController", "{}", moved.message);

    // And goes on once one does.
    cell.come_to_rest().await;
    cell.check_the_end(false).await;
    assert!(cell.destination.vmm.is_running(GUEST));
}

/// The destination reads its guests from a list that still has the mark on the
/// one that has just arrived, and which was taken off since.
#[tokio::test(flavor = "multi_thread")]
async fn a_guest_that_arrived_is_not_ended_because_of_what_an_old_list_says() {
    all((0..6)
        .map(|behind| {
            (format!("{behind} answers behind"), async move {
                let mut cell = Cell::moving_after(Before::LostThere).await;
                let line = &cell.destination.line;
                line.behind.store(behind, Ordering::SeqCst);
                cell.come_to_rest().await;
                cell.check_the_end(false).await;
                let story = cell.said.join("\n");
                assert!(cell.destination.vmm.is_running(GUEST), "{story}");
            })
        })
        .collect())
    .await;
}

/// Its node is lost, and then the one it was to be started on instead, before that
/// one had done anything. The port is still on the first one.
#[tokio::test]
async fn a_guest_that_loses_two_nodes_in_a_row_has_its_network_on_the_third() {
    let mut cell = Cell::with_a_guest_on("node-b").await;
    cell.register_nodes().await;
    for (lost, next) in [(Actor::Destination, "node-a"), (Actor::Source, "node-c")] {
        cell.lose_power(lost);
        cell.confirm_fencing(lost).await;
        for _ in 0..4 {
            cell.controllers().await;
            cell.recover_on(next).await;
        }
        let guest = cell.instances.get(GUEST).await.unwrap().unwrap();
        assert_eq!(guest.spec.node.as_deref(), Some(next));
    }
    assert_eq!(cell.fabric.host_of(PORT).as_deref(), Some("node-b"));
    for _ in 0..4 {
        cell.bystander.agent.resync().await;
    }
    assert!(cell.bystander.vmm.is_running(GUEST));
    assert_eq!(cell.fabric.host_of(PORT).as_deref(), Some("node-c"));
}

/// While a node is only silent it keeps the port: it may still run the guest. Once
/// it was confirmed to be off and the port has moved, it does not get it back,
/// also if it was never off.
#[tokio::test]
async fn a_port_leaves_its_node_after_a_confirmed_fencing_and_for_good() {
    let mut cell = Cell::with_a_guest_on("node-b").await;
    cell.register_nodes().await;
    cell.dark = Some(Actor::Destination);
    for _ in 0..4 {
        cell.controllers().await;
        cell.recover_on("node-a").await;
        cell.source.agent.resync().await;
        cell.bystander.agent.resync().await;
        assert_eq!(cell.fabric.host_of(PORT).as_deref(), Some("node-b"));
    }
    assert!(!cell.source.vmm.is_running(GUEST));

    cell.confirm_fencing(Actor::Destination).await;
    for _ in 0..4 {
        cell.controllers().await;
        cell.recover_on("node-a").await;
        cell.source.agent.resync().await;
    }
    assert!(cell.source.vmm.is_running(GUEST));
    assert_eq!(cell.fabric.host_of(PORT).as_deref(), Some("node-a"));
    let rules = cell.fabric.rules_of(PORT);

    assert!(cell.destination.vmm.is_running(GUEST), "it was never off");
    cell.dark = None;
    cell.destination.replace_agent();
    for _ in 0..6 {
        cell.destination.agent.resync().await;
        cell.source.agent.resync().await;
        assert_eq!(cell.fabric.host_of(PORT).as_deref(), Some("node-a"));
        assert_eq!(cell.fabric.rules_of(PORT), rules);
    }
    assert!(!cell.destination.vmm.is_running(GUEST));
    assert!(
        !cell.destination.datapath.is_programmed(PORT),
        "its wire is in the way of the next guest with this address"
    );
    assert!(cell.source.vmm.is_running(GUEST));
    assert!(cell.source.datapath.is_programmed(PORT));
}

/// Volumes are attached and detached while the guest is on its way, and somebody
/// fails as well or the migration is deleted. The guest ends up with what it is to
/// have, and what was detached is written to by nobody any more.
#[tokio::test(flavor = "multi_thread")]
async fn volumes_attached_or_detached_at_any_moment_end_up_where_the_guest_is() {
    const CHANGES: [&[&str]; 4] = [&[DATA], &[], &[DATA, LOGS, MORE], &[MORE, LOGS]];
    let disturbances = || {
        let failures = FAILURES.map(Some).into_iter();
        failures.chain([None]).flat_map(|f| [(f, false), (f, true)])
    };
    let steps = length().await;
    all((0..=steps)
        .flat_map(|at| CHANGES.map(|volumes| (at, volumes)))
        .flat_map(|(at, volumes)| disturbances().map(move |d| (at, volumes, d)))
        .flat_map(|(at, volumes, d)| [0, 2, 5].map(|later| (at, volumes, d, later)))
        // All of them take some minutes: `ALL_OF_THEM=1`.
        .enumerate()
        .filter(|(i, _)| i % 7 == 0 || std::env::var_os("ALL_OF_THEM").is_some())
        .map(|(_, scenario)| scenario)
        .map(|(at, volumes, (failure, deleted), later)| {
            let also = if deleted { ", and is deleted" } else { "" };
            let what = format!("{volumes:?} after step {at}, {failure:?} {later} later{also}");
            (what, async move {
                let mut cell = Cell::moving().await;
                for _ in 0..at {
                    cell.take_step().await;
                }
                cell.attach(volumes).await;
                for _ in 0..later {
                    cell.take_step().await;
                }
                if let Some(failure) = failure {
                    cell.fail(failure);
                }
                if deleted {
                    cell.cancel().await;
                }
                cell.come_to_rest().await;
                cell.check_the_end(deleted).await;
            })
        })
        .collect())
    .await;
}

/// Detached and attached again: the same volume by another attachment.
#[tokio::test(flavor = "multi_thread")]
async fn a_volume_attached_anew_on_the_way_is_not_taken_for_the_old_one() {
    let steps = length().await;
    all((0..=steps)
        .flat_map(|at| (1..12).map(move |later| (at, later)))
        .map(|(at, later)| {
            let what = format!("detached after step {at}, attached again {later} later");
            (what, async move {
                let mut cell = Cell::moving().await;
                for _ in 0..at {
                    cell.take_step().await;
                }
                cell.attach(&[DATA]).await;
                for _ in 0..later {
                    cell.take_step().await;
                }
                cell.attach(&[LOGS, DATA]).await;
                cell.come_to_rest().await;
                cell.check_the_end(false).await;
                let story = cell.said.join("\n");
                assert!(cell.destination.vmm.is_running(GUEST), "{story}");
            })
        })
        .collect())
    .await;
}

/// How long a guest may be without its network after it moved. Whoever writes
/// down that it did takes longer.
const WITHOUT_NETWORK: std::time::Duration = std::time::Duration::from_secs(1);

/// The guest runs on its new node, and nobody has looked since: no agent has had
/// a turn, and no controller.
#[tokio::test]
async fn a_guest_has_its_network_when_it_arrives_and_not_when_that_is_written_down() {
    let mut cell = Cell::moving().await;
    while !cell.has_landed() {
        assert_eq!(cell.fabric.host_of(PORT).as_deref(), Some("node-a"));
        cell.take_step().await;
        assert!(cell.step < 100, "{}", cell.said.join("\n"));
    }
    let landed = std::time::Instant::now();
    while cell.fabric.host_of(PORT).as_deref() != Some("node-b") {
        assert!(
            landed.elapsed() < WITHOUT_NETWORK,
            "its traffic goes to the old node"
        );
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    // And it stays there while the two nodes agree.
    while !cell.is_over().await {
        cell.take_step().await;
        assert_eq!(cell.fabric.host_of(PORT).as_deref(), Some("node-b"));
        assert!(cell.step < 100, "{}", cell.said.join("\n"));
    }
    // What is attached follows a turn later.
    cell.come_to_rest().await;
    assert_eq!(cell.fabric.host_of(PORT).as_deref(), Some("node-b"));
    cell.check_the_end(false).await;
}

/// The guest has arrived and its port with it, and then the machine it came to is
/// switched off and on again, before it had said that it has the guest. Nothing is
/// left there that could give the port back. The guest is started on the source,
/// also when the move was cancelled and nobody can read any more where it went.
#[tokio::test]
async fn a_guest_that_is_started_again_on_the_source_has_its_network_there() {
    for (cancelled, unheard) in [(false, false), (true, false), (true, true)] {
        let mut cell = Cell::moving().await;
        // The source ends its copy, or resumes it because it never hears of it. If
        // nobody cancels, it sends that one again.
        cell.lose_acknowledgement = unheard;
        while !cell.has_landed() {
            cell.take_step().await;
            assert!(cell.step < 100, "{}", cell.said.join("\n"));
        }
        while cell.fabric.host_of(PORT).as_deref() != Some("node-b") {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        cell.wire();
        assert!(!cell.source.vmm.is_sending(GUEST));
        cell.lose_power(Actor::Destination);
        cell.destination.datapath.lose_the_wires();
        if cancelled {
            cell.cancel().await;
        }
        // The source asks where the guest is, and is answered that it is nowhere.
        cell.source.agent.resync().await;
        cell.destination.replace_agent();
        cell.dark = None;
        // As long as the fabric does not answer, the source does not say that the
        // guest stayed. The name of the other node would be gone with the move.
        cell.source
            .datapath
            .fail(PORT, "the fabric does not answer");
        for _ in 0..TURN.len() * 6 {
            cell.take_step().await;
        }
        assert!(cell.migrations.get(MOVE).await.unwrap().is_some());
        assert_eq!(cell.fabric.host_of(PORT).as_deref(), Some("node-b"));
        cell.source.datapath.heal(PORT);
        cell.come_to_rest().await;
        cell.check_the_end(cancelled).await;
        let story = cell.said.join("\n");
        assert!(cell.source.vmm.is_running(GUEST), "{story}");
    }
}

/// A move that fails costs the guest nothing, its network included.
#[tokio::test]
async fn a_guest_that_does_not_arrive_keeps_its_network() {
    for cancelled in [true, false] {
        let mut cell = Cell::moving().await;
        while !cell.source.vmm.is_sending(GUEST) {
            cell.take_step().await;
            assert!(cell.step < 100, "{}", cell.said.join("\n"));
        }
        if cancelled {
            cell.cancel().await;
        } else {
            cell.destination.vmm.kill_hypervisor(GUEST);
        }
        for _ in 0..TURN.len() * 4 {
            if !cell.has_landed() {
                assert_eq!(cell.fabric.host_of(PORT).as_deref(), Some("node-a"));
            }
            if TURN[cell.step % TURN.len()] == Actor::Wire {
                cell.step += 1;
                continue;
            }
            cell.take_step().await;
            tokio::time::sleep(std::time::Duration::from_millis(60)).await;
        }
        assert!(
            cell.source.vmm.is_running(GUEST),
            "cancelled: {cancelled}\n{}",
            cell.said.join("\n")
        );
        assert_eq!(cell.fabric.host_of(PORT).as_deref(), Some("node-a"));
    }
}
