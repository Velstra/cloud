//! A guest has one root disk. A node that is given a guest which had one, and does not
//! find it, makes none: the guest stays down and its condition says why.

mod common;

use std::sync::Arc;

use common::*;
use velstra_cloud_model::{
    ConditionStatus, Writer,
    meta::Timestamp,
    migration::{MigrationMode, MigrationStatus},
    resources::DesiredState,
};
use velstra_cloud_nodeagent::{Agent, AgentConfig, FakeDatapath, FakeVmm, Vmm, fake::Fault};

const A: &str = "node-a";
const B: &str = "node-b";
const GUEST: &str = "projects/p1/instances/i1";
const PORT: &str = "projects/p1/ports/a";
const MOVE: &str = "projects/p1/migrations/m1";

/// Two machines, each with disks of its own.
struct Cell {
    store: Arc<dyn velstra_cloud_store::Store>,
    a: (FakeVmm, Agent),
    b: (FakeVmm, Agent),
}

fn machine(store: &Arc<dyn velstra_cloud_store::Store>, id: &str) -> (FakeVmm, Agent) {
    let vmm = FakeVmm::new();
    let agent = agent(store, id, &vmm);
    (vmm, agent)
}

fn agent(store: &Arc<dyn velstra_cloud_store::Store>, id: &str, vmm: &FakeVmm) -> Agent {
    let config = AgentConfig::new(id, REGION, CELL);
    let wires = Arc::new(FakeDatapath::new());
    Agent::new(store.clone(), config, Arc::new(vmm.clone()), wires).pretend_no_networks()
}

impl Cell {
    async fn new() -> Self {
        let store = store();
        create_port(&store, PORT, "10.0.0.5/24", A).await;
        create_instance(&store, GUEST, Some(A), Some(A), &[PORT]).await;
        create_node(&store, A).await;
        create_node(&store, B).await;
        let (a, b) = (machine(&store, A), machine(&store, B));
        Self { store, a, b }
    }

    /// The guest is another node's, and nobody has brought its disk there.
    async fn is_given_to_b(&self) {
        let mut guest = read_instance(&self.store, GUEST).await;
        guest.status.node = None;
        let writer = Writer::agent(A);
        instances(&self.store)
            .update(&guest, &writer)
            .await
            .unwrap();
        reassign_instance(&self.store, GUEST, B).await;
    }

    /// A move to the second one that is over.
    async fn has_a_record_of_its_move(&self) {
        let status = MigrationStatus {
            node: Some(B.into()),
            completed_at: Some(Timestamp::now()),
            ..Default::default()
        };
        create_migration(
            &self.store,
            MOVE,
            GUEST,
            A,
            B,
            MigrationMode::Reboot,
            status,
        )
        .await;
    }

    async fn stays_down_on_b(&self) {
        for _ in 0..4 {
            self.b.1.resync().await;
            assert!(!self.b.0.is_running(GUEST));
            assert_eq!(self.b.0.root_disk_gib(GUEST).await.unwrap(), None);
        }
        assert_eq!(self.b.0.count(Fault::Disk, GUEST), 0);
        let guest = read_instance(&self.store, GUEST).await;
        for kind in ["HostActions", "Ready"] {
            let said = condition(&guest.status.conditions, kind);
            assert_eq!(said.status, ConditionStatus::False, "{said:?}");
            assert!(said.message.contains("root disk"), "{said:?}");
        }
    }
}

#[tokio::test]
async fn a_guest_that_comes_without_its_disk_gets_no_new_one() {
    let mut cell = Cell::new().await;
    cell.a.1.resync().await;
    assert!(cell.a.0.is_running(GUEST), "a new guest gets its disk");
    cell.a.0.vanish(GUEST);
    cell.is_given_to_b().await;
    cell.stays_down_on_b().await;

    // Nor by an agent that was started in between and remembers nothing.
    cell.b.1 = agent(&cell.store, B, &cell.b.0);
    cell.stays_down_on_b().await;

    // Somebody brings it.
    let brought = cell.b.0.create_disk(GUEST, 20, "", Default::default());
    brought.await.unwrap();
    cell.b.1.resync().await;
    assert!(cell.b.0.is_running(GUEST));
    assert_eq!(
        cell.b.0.count(Fault::Disk, GUEST),
        1,
        "only the one brought"
    );
}

/// It had a disk from the moment one was made, whether it has run or not.
#[tokio::test]
async fn a_guest_that_was_never_started_keeps_its_disk_too() {
    let cell = Cell::new().await;
    edit_instance(&cell.store, GUEST, |s| {
        s.desired_state = DesiredState::Stopped
    })
    .await;
    cell.a.1.resync().await;
    assert!(cell.a.0.root_disk_gib(GUEST).await.unwrap().is_some());
    cell.is_given_to_b().await;
    cell.stays_down_on_b().await;
}

/// A guest whose node could not make it a disk has lost nothing.
#[tokio::test]
async fn a_guest_that_never_had_a_disk_gets_one_wherever_it_comes() {
    for is_moved in [false, true] {
        let cell = Cell::new().await;
        cell.a.0.fail(Fault::Disk, GUEST, "no room");
        cell.a.1.resync().await;
        assert!(!cell.a.0.is_running(GUEST));
        if is_moved {
            cell.has_a_record_of_its_move().await;
        }
        cell.is_given_to_b().await;
        for _ in 0..3 {
            cell.b.1.resync().await;
        }
        assert!(cell.b.0.is_running(GUEST), "moved: {is_moved}");
    }
}

/// The agent it comes from is an older one: it has let the guest go without its disk, and
/// without a word about it. The record of the move does not have to stay.
#[tokio::test]
async fn a_guest_that_an_older_agent_gave_away_gets_no_new_one_either() {
    let mut cell = Cell::new().await;
    cell.has_a_record_of_its_move().await;
    cell.is_given_to_b().await;
    cell.stays_down_on_b().await;

    let record = read_migration(&cell.store, MOVE).await;
    let who = Writer::controller("test");
    let all = migrations(&cell.store);
    all.delete(MOVE, record.meta.revision, &who).await.unwrap();
    cell.b.1 = agent(&cell.store, B, &cell.b.0);
    cell.stays_down_on_b().await;
}
