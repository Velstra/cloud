//! A port whose filter Fabric's agent does not confirm stays closed. What that means for
//! a guest that is to arrive on it, and for one that is to start with it.

mod common;

use common::*;
use velstra_cloud_model::{
    Condition,
    handover::{FILTER_CONFIRMED_WITHIN_MS, PORT_NOT_FILTERED, PORTS_FILTERED_CONDITION},
    meta::{ConditionStatus, Timestamp},
    migration::{MigrationMode, MigrationStatus, migration_condition},
    resources::InstanceState,
};
use velstra_cloud_nodeagent::{Agent, FakeDatapath, FakeNetwork, FakeVmm, Fault};

const I1: &str = "projects/p1/instances/i1";
const I2: &str = "projects/p1/instances/i2";
const M1: &str = "projects/p1/migrations/m1";
const PORT_A: &str = "projects/p1/ports/port-a";
const PORT_B: &str = "projects/p1/ports/port-b";
const PORT_C: &str = "projects/p1/ports/port-c";
const SOURCE: &str = "node-a";
const DESTINATION: &str = "node-b";
const SILENT: &str = "Fabric's agent does not answer";

type Store = std::sync::Arc<dyn velstra_cloud_store::Store>;

/// A guest that runs on the source and is to move to a node where nobody confirms the
/// filter of its port.
struct Move {
    store: Store,
    source: Agent,
    source_vmm: FakeVmm,
    destination: Agent,
    destination_vmm: FakeVmm,
    closed: FakeDatapath,
}

impl Move {
    async fn begun() -> Self {
        let store = store();
        create_port(&store, PORT_A, "10.0.0.5/24", SOURCE).await;
        create_instance(&store, I1, Some(SOURCE), Some(SOURCE), &[PORT_A]).await;
        let wire = FakeNetwork::new();
        let (source_vmm, destination_vmm) = (wire.host(SOURCE), wire.host(DESTINATION));
        let closed = FakeDatapath::new();
        closed.leave_closed(PORT_A, SILENT);
        let source = node_agent(store.clone(), SOURCE, &source_vmm, &FakeDatapath::new());
        let destination = node_agent(store.clone(), DESTINATION, &destination_vmm, &closed);
        source.resync().await;
        assert!(source_vmm.is_running(I1), "the guest never started");
        let status = MigrationStatus::default();
        let live = MigrationMode::Live;
        create_migration(&store, M1, I1, SOURCE, DESTINATION, live, status).await;
        let this = Self {
            store,
            source,
            source_vmm,
            destination,
            destination_vmm,
            closed,
        };
        this.passes().await;
        this.passes().await;
        this
    }

    async fn passes(&self) {
        self.destination.resync().await;
        self.source.resync().await;
    }

    async fn moved(&self) -> Condition {
        let migration = read_migration(&self.store, M1).await;
        let guest = read_instance(&self.store, I1).await;
        migration_condition(&migration, Some(&guest), 1)
    }

    /// Put the beginning of the wait into the past.
    async fn has_waited(&self, ms: u64) {
        let mut migration = read_migration(&self.store, M1).await;
        let wait = migration.status.conditions.iter_mut();
        let wait = wait.filter(|c| c.kind == PORTS_FILTERED_CONDITION).last();
        wait.expect("it waits").last_transition = Timestamp(Timestamp::now().0 - ms);
        let node = velstra_cloud_model::Writer::agent(DESTINATION);
        let stored = migrations(&self.store);
        stored.update(&migration, &node).await.unwrap();
    }

    /// Nothing was sent, or even announced, so the guest has not been paused.
    async fn guest_was_left_alone(&self) {
        assert!(self.source_vmm.is_running(I1));
        assert_eq!(self.source_vmm.count(Fault::Send, I1), 0);
        assert_eq!(self.destination_vmm.count(Fault::PrepareReceiver, I1), 0);
        let guest = read_instance(&self.store, I1).await;
        assert_eq!(guest.status.node.as_deref(), Some(SOURCE));
        assert_eq!(guest.status.transfer, None);
    }
}

#[tokio::test]
async fn a_move_waits_for_the_filter_and_then_goes_on() {
    let cell = Move::begun().await;
    let said = cell.moved().await;
    assert_eq!(
        (said.status, said.reason.as_str()),
        (ConditionStatus::Unknown, PORT_NOT_FILTERED)
    );
    let cause = format!("Fabric's agent on {DESTINATION} has not confirmed the filter of {PORT_A}")
        .replace("of projects", "of port projects");
    assert!(said.message.contains(&cause), "{}", said.message);
    cell.guest_was_left_alone().await;

    cell.closed.open(PORT_A);
    for _ in 0..4 {
        cell.passes().await;
    }
    assert!(cell.destination_vmm.is_running(I1));
    assert!(!cell.source_vmm.is_running(I1));
    let done = read_migration(&cell.store, M1).await;
    let left = done.status.conditions.iter();
    assert_eq!(
        left.filter(|c| c.kind == PORTS_FILTERED_CONDITION).count(),
        0
    );
}

#[tokio::test]
async fn a_move_ends_when_the_filter_is_not_confirmed_in_time() {
    let cell = Move::begun().await;
    cell.has_waited(FILTER_CONFIRMED_WITHIN_MS - 5_000).await;
    cell.passes().await;
    assert_eq!(cell.moved().await.status, ConditionStatus::Unknown);

    // Another reason in between is another wait: only one without a break ends the move.
    cell.closed.fail(PORT_A, "the fabric is away");
    cell.passes().await;
    let conditions = read_migration(&cell.store, M1).await.status.conditions;
    assert!(
        conditions
            .iter()
            .all(|c| c.kind != PORTS_FILTERED_CONDITION)
    );
    cell.closed.heal(PORT_A);
    cell.passes().await;
    assert_eq!(cell.moved().await.status, ConditionStatus::Unknown);

    // An agent that was replaced goes on with the same wait.
    let destination = node_agent(
        cell.store.clone(),
        DESTINATION,
        &cell.destination_vmm,
        &cell.closed,
    );
    cell.has_waited(FILTER_CONFIRMED_WITHIN_MS).await;
    destination.resync().await;
    cell.source.resync().await;
    let said = cell.moved().await;
    assert_eq!(
        (said.status, said.reason.as_str()),
        (ConditionStatus::False, PORT_NOT_FILTERED)
    );
    for part in [DESTINATION, PORT_A, "the guest stays on node-a"] {
        assert!(said.message.contains(part), "{}", said.message);
    }
    cell.guest_was_left_alone().await;

    // It is over, also when the agent answers after all.
    cell.closed.open(PORT_A);
    for _ in 0..3 {
        cell.passes().await;
    }
    assert_eq!(cell.moved().await.status, ConditionStatus::False);
    cell.guest_was_left_alone().await;
}

/// One node that is to start a guest with two ports, one of which stays closed.
async fn a_new_guest(leaves_ports_down: bool) -> (Store, FakeVmm, FakeDatapath, Agent) {
    let store = store();
    create_port(&store, PORT_A, "10.0.0.5/24", SOURCE).await;
    create_port(&store, PORT_B, "10.0.0.6/24", SOURCE).await;
    create_instance(&store, I1, Some(SOURCE), Some(SOURCE), &[PORT_A, PORT_B]).await;
    let (vmm, datapath) = (FakeVmm::new(), FakeDatapath::new());
    vmm.leaves_ports_down(leaves_ports_down);
    datapath.leave_closed(PORT_A, SILENT);
    let agent = node_agent(store.clone(), SOURCE, &vmm, &datapath);
    agent.resync().await;
    agent.resync().await;
    (store, vmm, datapath, agent)
}

#[tokio::test]
async fn a_new_guest_starts_with_a_port_that_stays_closed() {
    let (store, vmm, datapath, agent) = a_new_guest(true).await;
    assert!(vmm.is_running(I1));
    assert!(!datapath.is_programmed(PORT_A) && datapath.is_programmed(PORT_B));
    assert!(agent.waits_for_a_filter(), "the next pass comes soon");

    let port = read_port(&store, PORT_A).await;
    let ready = condition(&port.status.conditions, "Ready");
    assert_eq!(
        (ready.status, ready.reason.as_str()),
        (ConditionStatus::False, PORT_NOT_FILTERED)
    );
    assert!(ready.message.contains(SILENT), "{}", ready.message);
    let guest = read_instance(&store, I1).await;
    assert_eq!(guest.status.state, InstanceState::Running);
    let ready = condition(&guest.status.conditions, "Ready");
    assert_eq!(ready.status, ConditionStatus::False);
    for part in [PORT_A, SILENT] {
        assert!(ready.message.contains(part), "{}", ready.message);
    }

    // There is no limit to it, and nothing is started twice.
    datapath.open(PORT_A);
    agent.resync().await;
    assert!(datapath.is_programmed(PORT_A) && !agent.waits_for_a_filter());
    assert_eq!(vmm.count(Fault::Start, I1), 1);
    let port = read_port(&store, PORT_A).await;
    let guest = read_instance(&store, I1).await;
    for conditions in [&port.status.conditions, &guest.status.conditions] {
        assert_eq!(condition(conditions, "Ready").status, ConditionStatus::True);
    }
}

/// Cloud Hypervisor sets the tap of a guest up when it starts, whoever left it down.
#[tokio::test]
async fn a_guest_waits_where_its_hypervisor_would_open_the_port() {
    let (store, vmm, datapath, agent) = a_new_guest(false).await;
    assert!(!vmm.is_running(I1));
    assert!(agent.waits_for_a_filter());
    let guest = read_instance(&store, I1).await;
    let ready = condition(&guest.status.conditions, "Ready");
    assert_eq!(ready.status, ConditionStatus::False);
    for part in [PORT_A, SILENT, "The guest waits for it, because fake opens"] {
        assert!(ready.message.contains(part), "{}", ready.message);
    }

    // Nobody else waits with it: neither one that comes, nor one that is here.
    create_port(&store, PORT_C, "10.0.0.7/24", SOURCE).await;
    create_instance(&store, I2, Some(SOURCE), Some(SOURCE), &[PORT_C]).await;
    agent.resync().await;
    assert!(vmm.is_running(I2) && !vmm.is_running(I1));
    let other = read_instance(&store, I2).await;
    let ready = condition(&other.status.conditions, "Ready");
    assert_eq!(ready.status, ConditionStatus::True);

    datapath.open(PORT_A);
    agent.resync().await;
    assert!(vmm.is_running(I1) && vmm.is_running(I2));
}
