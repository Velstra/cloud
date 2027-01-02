//! A guest is given to another node only together with its root disk: both nodes have it,
//! or the source copies it, or it is on a volume. An agent that is told none of that leaves
//! the guest where it is, and says what to set.

mod common;

use std::sync::Arc;

use common::{
    transfer::{copies_to, stand_ins_once},
    *,
};
use velstra_cloud_model::{
    Condition, ConditionStatus, Writer,
    handover::is_accepted,
    migration::{MigrationMode, MigrationStatus, migration_condition},
    root_disk::{ROOT_DISK, Seen, note},
};
use velstra_cloud_nodeagent::{
    Agent, AgentConfig, FakeDatapath, FakeNetwork, FakeVmm, fake::Fault,
};

const A: &str = "node-a";
const B: &str = "node-b";
const GUEST: &str = "projects/p1/instances/i1";
const PORT: &str = "projects/p1/ports/a";
const MOVE: &str = "projects/p1/migrations/m1";

/// What the agent of a node is told of its storage.
#[derive(Clone, Copy, Debug)]
enum Told {
    Nothing,
    Shares,
    CopiesTo(&'static str),
}

struct Machine {
    store: Arc<dyn velstra_cloud_store::Store>,
    id: &'static str,
    vmm: FakeVmm,
    agent: Agent,
}

impl Machine {
    fn new(
        store: &Arc<dyn velstra_cloud_store::Store>,
        network: &FakeNetwork,
        id: &'static str,
        told: Told,
    ) -> Self {
        let vmm = network.host(id);
        let agent = agent(store, id, &vmm, told);
        let store = store.clone();
        Self {
            store,
            id,
            vmm,
            agent,
        }
    }

    fn starts_again(&mut self, told: Told) {
        self.agent = agent(&self.store, self.id, &self.vmm, told);
    }
}

fn agent(
    store: &Arc<dyn velstra_cloud_store::Store>,
    id: &str,
    vmm: &FakeVmm,
    told: Told,
) -> Agent {
    let mut config = AgentConfig::new(id, REGION, CELL);
    match told {
        Told::Nothing => {}
        Told::Shares => config.shared_state = true,
        Told::CopiesTo(node) => config.disk_transfer = Some(copies_to(node, "/nowhere".into())),
    }
    let wires = Arc::new(FakeDatapath::new());
    Agent::new(store.clone(), config, Arc::new(vmm.clone()), wires).pretend_no_networks()
}

/// Two machines that have one directory, whatever they are told, and a guest on the first.
struct Cell {
    store: Arc<dyn velstra_cloud_store::Store>,
    a: Machine,
    b: Machine,
}

impl Cell {
    async fn new(a: Told, b: Told) -> Self {
        stand_ins_once();
        let store = store();
        create_port(&store, PORT, "10.0.0.5/24", A).await;
        create_instance(&store, GUEST, Some(A), Some(A), &[PORT]).await;
        create_node(&store, A).await;
        create_node(&store, B).await;
        let network = FakeNetwork::new();
        let a = Machine::new(&store, &network, A, a);
        let b = Machine::new(&store, &network, B, b);
        a.agent.resync().await;
        assert!(a.vmm.is_running(GUEST));
        Self { store, a, b }
    }

    async fn asks(&self, mode: MigrationMode) {
        let status = MigrationStatus::default();
        create_migration(&self.store, MOVE, GUEST, A, B, mode, status).await;
    }

    async fn is_accepted(&self) {
        for _ in 0..2 {
            self.b.agent.resync().await;
        }
        assert!(is_accepted(&read_migration(&self.store, MOVE).await));
    }

    async fn both(&self) {
        self.a.agent.resync().await;
        self.b.agent.resync().await;
    }

    async fn holder(&self) -> Option<String> {
        read_instance(&self.store, GUEST).await.status.node
    }

    /// The guest runs on the source, and its node says why it does not go.
    async fn stays_and_says_why(&self, case: &str) {
        for _ in 0..4 {
            self.both().await;
            assert!(!self.b.vmm.is_running(GUEST), "{case}");
            assert_eq!(self.holder().await.as_deref(), Some(A), "{case}");
        }
        assert!(self.a.vmm.is_running(GUEST), "{case}");
        for machine in [&self.a, &self.b] {
            assert_eq!(machine.vmm.count(Fault::Delete, GUEST), 0, "{case}");
        }
        let said = self.says().await;
        for setting in ["VELSTRA_SHARED_STATE=1", "VELSTRA_DISK_TRANSFER_CONFIG"] {
            assert!(said.message.contains(setting), "{case}: {said:?}");
        }
    }

    async fn says(&self) -> Condition {
        let guest = read_instance(&self.store, GUEST).await;
        condition(&guest.status.conditions, "HostActions").clone()
    }

    /// A live one has its limit. Ending a cold one is for the control plane.
    async fn the_move_says_why(&self, mode: MigrationMode) {
        let migration = read_migration(&self.store, MOVE).await;
        let guest = read_instance(&self.store, GUEST).await;
        let too_late = u64::from(migration.spec.timeout_s) + 1;
        for (age_s, reason) in [(0, "SourceError"), (too_late, "Timeout")] {
            let said = migration_condition(&migration, Some(&guest), age_s);
            assert_eq!(said.reason, reason, "{mode:?}: {said:?}");
            assert!(said.message.contains("VELSTRA_SHARED_STATE=1"), "{said:?}");
        }
    }

    /// Before every pass the word about the disk is gone, or is what it was before there
    /// was one.
    async fn is_let_go_by_an_agent_that_has_just_started(&self, said_before: bool) {
        for _ in 0..8 {
            let mut guest = read_instance(&self.store, GUEST).await;
            if guest.status.node.is_none() {
                return;
            }
            guest.status.conditions.retain(|c| c.kind != ROOT_DISK);
            if said_before {
                note(&mut guest, Seen::Not);
            }
            let all = instances(&self.store);
            all.update(&guest, &Writer::agent(A)).await.unwrap();
            self.both().await;
        }
        panic!("it was not let go");
    }

    async fn arrives(&self) {
        for _ in 0..8 {
            self.both().await;
            let guest = read_instance(&self.store, GUEST).await;
            if guest.status.node.is_none() && guest.spec.node.as_deref() == Some(A) {
                reassign_instance(&self.store, GUEST, B).await;
            }
        }
        assert!(self.b.vmm.is_running(GUEST), "{:?}", self.says().await);
        assert!(!self.a.vmm.is_running(GUEST));
    }
}

/// It is not stopped first: what is missing is known before.
#[tokio::test]
async fn a_guest_whose_disk_cannot_follow_runs_on() {
    for mode in [MigrationMode::Reboot, MigrationMode::Live] {
        for told in [Told::Nothing, Told::CopiesTo("node-c")] {
            let case = format!("{mode:?} {told:?}");
            let cell = Cell::new(told, Told::Nothing).await;
            cell.asks(mode).await;
            cell.stays_and_says_why(&case).await;
            cell.the_move_says_why(mode).await;
            assert_eq!(cell.a.vmm.count(Fault::Stop, GUEST), 0, "{case}");
            assert_eq!(cell.a.vmm.count(Fault::Send, GUEST), 0, "{case}");
        }
    }
    // A transfer copies for a cold move alone.
    let cell = Cell::new(Told::CopiesTo(B), Told::Nothing).await;
    cell.asks(MigrationMode::Live).await;
    cell.stays_and_says_why("a live one").await;
}

/// The setting is gone when the guest was already asked to stop, or is down. It is started
/// where it was. Once the setting is there again, so is the move.
#[tokio::test]
async fn a_guest_that_went_down_for_such_a_move_is_started_again() {
    for is_down in [false, true] {
        let case = format!("down: {is_down}");
        let mut cell = Cell::new(Told::Shares, Told::Shares).await;
        cell.a.vmm.deafen(GUEST);
        cell.asks(MigrationMode::Reboot).await;
        cell.is_accepted().await;
        cell.a.agent.resync().await;
        assert_eq!(cell.a.vmm.count(Fault::Stop, GUEST), 1, "{case}");
        if is_down {
            cell.a.vmm.vanish(GUEST);
        }
        cell.a.starts_again(Told::Nothing);
        cell.a.agent.resync().await;
        if !is_down {
            // It does what it was asked for after all.
            cell.a.vmm.vanish(GUEST);
        }
        cell.stays_and_says_why(&case).await;

        cell.a.starts_again(Told::Shares);
        cell.both().await;
        cell.a.vmm.vanish(GUEST);
        cell.arrives().await;
    }
}

/// What is on a volume is not on the node, and needs neither of the two.
#[tokio::test]
async fn a_guest_that_boots_from_a_volume_moves_all_the_same() {
    const ROOT: &str = "projects/p1/volumes/root";
    let cell = Cell::new(Told::Nothing, Told::Nothing).await;
    edit_instance(&cell.store, GUEST, |s| s.boot_volume = ROOT.into()).await;
    let attachment = "projects/p1/attachments/i1-root";
    create_attachment(&cell.store, attachment, ROOT, GUEST, A).await;
    cell.asks(MigrationMode::Reboot).await;
    for _ in 0..8 {
        cell.both().await;
        if cell.holder().await.is_none() {
            return;
        }
    }
    panic!("it was not let go: {:?}", cell.says().await);
}

/// The rule is about the root disk: other volumes of the guest do not stand in for it, and
/// a guest with some moves where its root disk can follow.
#[tokio::test]
async fn a_guest_moves_where_its_disk_can_follow() {
    let cell = Cell::new(Told::Shares, Told::Shares).await;
    cell.asks(MigrationMode::Reboot).await;
    cell.arrives().await;

    for (told, leaves) in [(Told::Shares, true), (Told::Nothing, false)] {
        let cell = Cell::new(told, told).await;
        let data = "projects/p1/volumes/data";
        create_attachment(&cell.store, "projects/p1/attachments/data", data, GUEST, A).await;
        cell.asks(MigrationMode::Reboot).await;
        for _ in 0..6 {
            cell.both().await;
        }
        assert_eq!(cell.holder().await.is_none(), leaves, "{told:?}");
    }
}

/// Its node says that it has one at the latest when it lets it go, also when its agent
/// was started only for the end of the move.
#[tokio::test]
async fn a_guest_is_not_handed_over_without_a_word_about_its_disk() {
    for said_before in [false, true] {
        let cell = Cell::new(Told::Shares, Told::Shares).await;
        cell.asks(MigrationMode::Reboot).await;
        cell.is_let_go_by_an_agent_that_has_just_started(said_before)
            .await;
        let guest = read_instance(&cell.store, GUEST).await;
        let said = condition(&guest.status.conditions, ROOT_DISK);
        assert_eq!(said.status, ConditionStatus::True, "{said:?}");
    }
}

/// Nor does it say that there never was one because it does not see it.
#[tokio::test]
async fn a_disk_that_is_not_seen_at_the_end_was_there_all_the_same() {
    let cell = Cell::new(Told::Shares, Told::Shares).await;
    cell.asks(MigrationMode::Reboot).await;
    cell.a.vmm.deafen(GUEST);
    cell.is_accepted().await;
    cell.a.agent.resync().await;
    // It is down for the move, and then its disk is gone.
    cell.a.vmm.start_detached_elsewhere(GUEST);
    cell.a.vmm.vanish(GUEST);
    cell.is_let_go_by_an_agent_that_has_just_started(false)
        .await;
    let guest = read_instance(&cell.store, GUEST).await;
    let mut said = guest.status.conditions.iter();
    assert_eq!(said.find(|c| c.kind == ROOT_DISK), None);
}

/// Somebody has removed it, and the guest that runs has the only copy open. To stop it
/// would be to lose that.
#[tokio::test]
async fn a_guest_whose_disk_was_removed_is_not_stopped_for_a_move() {
    for told in [Told::CopiesTo(B), Told::Shares] {
        let cell = Cell::new(told, told).await;
        cell.asks(MigrationMode::Reboot).await;
        cell.b.agent.resync().await;
        cell.a.vmm.start_detached_elsewhere(GUEST);
        for _ in 0..6 {
            cell.both().await;
            assert!(cell.a.vmm.is_running(GUEST), "{told:?}");
        }
        assert_eq!(cell.a.vmm.count(Fault::Stop, GUEST), 0, "{told:?}");
        assert_eq!(cell.holder().await.as_deref(), Some(A), "{told:?}");
        let said = cell.says().await;
        assert!(said.message.contains("do not stop"), "{told:?}: {said:?}");
    }
}
