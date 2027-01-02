//! What a move with a restart leaves of a guest's root disk on a machine that does not
//! have the guest: when it is deleted, and what is said while it is there.

mod common;

use std::{path::Path, sync::Arc, time::Duration};

use common::{
    transfer::{copies_to, stand_ins_once},
    *,
};
use velstra_cloud_model::{
    Writer,
    disk_id::given_by,
    handover::is_accepted,
    meta::{ConditionStatus, Timestamp},
    migration::{MigrationMode, MigrationStatus},
    migration_record::{COPY_GONE, SETTLES_MS, waits_for_a_disk},
    resources::InstanceState,
};
use velstra_cloud_nodeagent::{
    Agent, AgentConfig, FakeDatapath, FakeNetwork, FakeVmm, Vmm, fake::Fault, hostfs::slug,
};

const A: &str = "node-a";
const B: &str = "node-b";
const GUEST: &str = "projects/p1/instances/i1";
const PORT: &str = "projects/p1/ports/a";
const MOVE: &str = "projects/p1/migrations/m1";
const THERE: &str = "projects/p1/migrations/there";
const BACK: &str = "projects/p1/migrations/back";
const COLD: MigrationMode = MigrationMode::Reboot;

struct Machine {
    store: Arc<dyn velstra_cloud_store::Store>,
    agent: Agent,
    vmm: FakeVmm,
}

impl Machine {
    async fn has_a_disk(&self) -> bool {
        self.vmm.root_disk_gib(GUEST).await.unwrap().is_some()
    }

    /// As a copy that has come to its end.
    async fn gets_a_disk(&self, by: &str) {
        let migration = read_migration(&self.store, by).await;
        self.vmm.has_a_copy(GUEST, &migration.meta.uid);
    }

    async fn gets_a_disk_nobody_marked(&self) {
        let made = self.vmm.create_disk(GUEST, 20, "", Default::default());
        made.await.unwrap();
    }

    /// As the source of a copy that has come to its end.
    async fn has_sent_its_disk(&self, by: &str) {
        let migration = read_migration(&self.store, by).await;
        self.vmm.has_sent(GUEST, &migration.meta.uid);
    }
}

/// An agent that was told whether its storage is that of others as well.
fn told(
    store: &Arc<dyn velstra_cloud_store::Store>,
    id: &str,
    vmm: &FakeVmm,
    is_shared: bool,
) -> Agent {
    let mut config = AgentConfig::new(id, REGION, CELL);
    config.shared_state = is_shared;
    let hypervisor = Arc::new(vmm.clone());
    let wires = Arc::new(FakeDatapath::new());
    Agent::new(store.clone(), config, hypervisor, wires).pretend_no_networks()
}

/// An agent whose guests are in a directory of its own below `dir`, and that copies the
/// root disk of one that leaves to the other node.
fn copying(
    store: &Arc<dyn velstra_cloud_store::Store>,
    id: &str,
    vmm: &FakeVmm,
    dir: &Path,
) -> Agent {
    let mut config = AgentConfig::new(id, REGION, CELL);
    let other = if id == A { B } else { A };
    config.disk_transfer = Some(copies_to(other, dir.join(other)));
    let wires = Arc::new(FakeDatapath::new());
    Agent::new(store.clone(), config, Arc::new(vmm.clone()), wires).pretend_no_networks()
}

/// Two machines and a guest that runs on the first.
struct Cell {
    store: Arc<dyn velstra_cloud_store::Store>,
    a: Machine,
    b: Machine,
    /// Where each has disks of its own, so that a move has to copy one.
    own: Option<tempfile::TempDir>,
    /// Whether it is said beside a disk that a move has copied it from there.
    marks: bool,
}

impl Cell {
    async fn new() -> Self {
        Self::on(store()).await
    }

    async fn on(store: Arc<dyn velstra_cloud_store::Store>) -> Self {
        stand_ins_once();
        let dir = tempfile::tempdir().unwrap();
        let network = FakeNetwork::new();
        let machine = |id| {
            let vmm = network.host(id);
            vmm.loses_the_shared_storage();
            let of_the_guest = dir.path().join(id).join(slug(GUEST));
            std::fs::create_dir_all(&of_the_guest).unwrap();
            let disk = of_the_guest.join("root.raw");
            std::fs::write(&disk, "a disk").unwrap();
            vmm.with_disk_file(GUEST, disk);
            let agent = copying(&store, id, &vmm, dir.path());
            let store = store.clone();
            Machine { store, agent, vmm }
        };
        let (a, b) = (machine(A), machine(B));
        let cell = Self {
            store,
            a,
            b,
            own: Some(dir),
            marks: true,
        };
        let cell = cell.with_a_guest().await;
        cell.the_files_are_the_guests().await;
        cell
    }

    /// What lies there is an older copy of its disk, which the next one replaces.
    async fn the_files_are_the_guests(&self) {
        let uid = read_instance(&self.store, GUEST).await.meta.uid;
        let run_dir = self.own.as_ref().expect("each has its own").path();
        for id in [A, B] {
            let beside = run_dir.join(id).join(slug(GUEST)).join("root.id");
            std::fs::write(beside, format!("{uid}.{id}")).unwrap();
        }
    }

    /// Two that have one directory, and were told so or not.
    async fn with_one_directory(is_told: bool) -> Self {
        stand_ins_once();
        let store = store();
        let network = FakeNetwork::new();
        let machine = |id| {
            let vmm = network.host(id);
            let agent = told(&store, id, &vmm, is_told);
            let store = store.clone();
            Machine { store, agent, vmm }
        };
        let (a, b) = (machine(A), machine(B));
        let cell = Self {
            store,
            a,
            b,
            own: None,
            marks: false,
        };
        cell.with_a_guest().await
    }

    async fn with_a_guest(self) -> Self {
        create_port(&self.store, PORT, "10.0.0.5/24", A).await;
        create_instance(&self.store, GUEST, Some(A), Some(A), &[PORT]).await;
        create_node(&self.store, A).await;
        create_node(&self.store, B).await;
        self.a.agent.resync().await;
        assert!(self.a.vmm.is_running(GUEST));
        self
    }

    /// The agent of the first one, started again.
    fn a_again(&self) -> Agent {
        let dir = self.own.as_ref().unwrap();
        copying(&self.store, A, &self.a.vmm, dir.path())
    }

    /// The first one starts again and has lost what it was told about its storage.
    fn a_forgets(&mut self) {
        self.a.agent = told(&self.store, A, &self.a.vmm, false);
    }

    /// The guest runs on the second one, and the first has not touched its disk.
    async fn stays_on_b(&self) {
        for _ in 0..3 {
            self.both().await;
            assert!(self.b.has_a_disk().await);
        }
        assert_eq!(self.a.vmm.count(Fault::Delete, GUEST), 0);
        assert!(self.b.vmm.is_running(GUEST));
        assert_eq!(self.named_by(A).await, just(GUEST), "it says what is there");
    }

    async fn asks(&self, name: &str, from: &str, to: &str) {
        let status = MigrationStatus::default();
        create_migration(&self.store, name, GUEST, from, to, COLD, status).await;
    }

    /// Until the source, one of the two, has let the guest go. A copy takes its time.
    async fn is_let_go(&self) {
        for _ in 0..400 {
            self.both().await;
            if read_instance(&self.store, GUEST)
                .await
                .status
                .node
                .is_none()
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let guest = read_instance(&self.store, GUEST).await;
        panic!("it was not let go: {:?}", guest.status.conditions);
    }

    /// Both nodes and the controller, until the guest runs on `to`.
    async fn arrives(&self, name: &str, to: &str) {
        self.is_let_go().await;
        let (source, destination) = match to {
            A => (&self.b, &self.a),
            _ => (&self.a, &self.b),
        };
        if self.marks {
            source.has_sent_its_disk(name).await;
            destination.gets_a_disk(name).await;
        } else if self.own.is_some() {
            destination.gets_a_disk_nobody_marked().await;
            let uid = read_migration(&self.store, name).await.meta.uid;
            destination.vmm.has_the_id(GUEST, Some(&uid));
        }
        reassign_instance(&self.store, GUEST, to).await;
        for _ in 0..4 {
            self.both().await;
        }
        let done = read_migration(&self.store, name).await;
        assert!(done.status.completed_at.is_some(), "{:?}", done.status);
    }

    async fn both(&self) {
        self.a.agent.resync().await;
        self.b.agent.resync().await;
    }

    async fn named_by(&self, node: &str) -> Option<Vec<String>> {
        read_node(&self.store, node).await.status.old_disks
    }

    async fn says_of_the_copy(&self) -> Option<ConditionStatus> {
        let migration = read_migration(&self.store, MOVE).await;
        let mut said = migration.status.conditions.iter();
        said.find(|c| c.kind == COPY_GONE).map(|c| c.status)
    }

    /// Deleted by its node, and then taken out of the cell.
    async fn guest_is_deleted_on(&self, machine: &Machine) {
        request_delete_instance(&self.store, GUEST).await;
        for _ in 0..3 {
            machine.agent.resync().await;
        }
        let guest = read_instance(&self.store, GUEST).await;
        let said = condition(&guest.status.conditions, "Released");
        assert_eq!(said.status, ConditionStatus::True, "{said:?}");
        self.guest_is_gone().await;
    }

    /// The guest has come to the second one, and the first has not looked since it let go.
    async fn arrives_unseen_by_a(&self) {
        self.asks(MOVE, A, B).await;
        self.is_let_go().await;
        self.a.has_sent_its_disk(MOVE).await;
        self.b.gets_a_disk(MOVE).await;
        reassign_instance(&self.store, GUEST, B).await;
        for _ in 0..4 {
            self.b.agent.resync().await;
        }
        let done = read_migration(&self.store, MOVE).await;
        assert!(done.status.completed_at.is_some(), "{:?}", done.status);
        assert!(self.a.has_a_disk().await, "nobody has looked");
    }

    /// For whom the record of the move stays, once what was on its way then has settled and
    /// the source has said again that it is there.
    async fn record_waits_for(&self) -> Option<String> {
        let mut done = read_migration(&self.store, MOVE).await;
        let over = done.status.completed_at.unwrap();
        done.status.completed_at = Some(Timestamp(over.0 - 2 * SETTLES_MS));
        let (a, b) = (
            read_node(&self.store, A).await,
            read_node(&self.store, B).await,
        );
        let guest = instances(&self.store).get(GUEST).await.unwrap();
        let now = Timestamp::now();
        waits_for_a_disk(&done, guest.as_ref(), Some(&a), Some(&b), now).map(Into::into)
    }

    async fn guest_is_gone(&self) {
        let revision = read_instance(&self.store, GUEST).await.meta.revision;
        let who = Writer::controller("test");
        let all = instances(&self.store);
        all.delete(GUEST, revision, &who).await.unwrap();
    }

    /// What its node reports of the guest.
    async fn guest_is_reported(&self, state: InstanceState, started_at: Option<Timestamp>) {
        let mut guest = read_instance(&self.store, GUEST).await;
        guest.status.state = state;
        guest.status.started_at = started_at;
        let holder = Writer::agent(guest.status.node.as_deref().unwrap());
        let all = instances(&self.store);
        all.update(&guest, &holder).await.unwrap();
    }
}

fn just(guest: &str) -> Option<Vec<String>> {
    Some(vec![guest.to_string()])
}

#[tokio::test]
async fn an_old_disk_that_cannot_be_deleted_is_named_until_it_is_gone() {
    for is_gone in [false, true] {
        let cell = Cell::new().await;
        assert_eq!(cell.named_by(A).await, Some(vec![]), "it is the guest's");
        cell.asks(MOVE, A, B).await;
        cell.a.vmm.fail(Fault::Delete, GUEST, "device is busy");
        cell.arrives(MOVE, B).await;
        if is_gone {
            cell.guest_is_gone().await;
        }
        for _ in 0..2 {
            assert!(cell.a.agent.resync().await.failures > 0);
            assert_eq!(cell.named_by(A).await, just(GUEST));
        }
        cell.a.vmm.heal(Fault::Delete, GUEST);
        cell.a.agent.resync().await;
        assert!(!cell.a.has_a_disk().await);
        assert_eq!(cell.named_by(A).await, Some(vec![]));
    }
}

/// While the guest is on its way back it is still the other node's, and its disk may be
/// here already. It is the only one there will be.
#[tokio::test]
async fn a_disk_that_comes_back_is_not_taken_for_the_one_that_was_left() {
    let cell = Cell::new().await;
    cell.asks(MOVE, A, B).await;
    cell.arrives(MOVE, B).await;
    assert!(!cell.a.has_a_disk().await);

    cell.asks(BACK, B, A).await;
    cell.a.gets_a_disk(BACK).await;
    for _ in 0..3 {
        cell.a.agent.resync().await;
        assert!(cell.a.has_a_disk().await);
        assert_eq!(cell.named_by(A).await, Some(vec![]));
    }
    cell.arrives(BACK, A).await;
    assert!(cell.a.vmm.is_running(GUEST));
    assert!(cell.a.has_a_disk().await);
    assert!(!cell.b.has_a_disk().await);
}

/// It came back, and another node has it now although no move took it there. What is
/// here is newer than what the first move left.
#[tokio::test]
async fn a_disk_is_not_old_because_the_guest_had_once_left() {
    let cell = Cell::new().await;
    cell.asks(MOVE, A, B).await;
    cell.arrives(MOVE, B).await;
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    cell.asks(BACK, B, A).await;
    cell.arrives(BACK, A).await;

    // Each step by who may write it: let go, assigned to another one, taken.
    let is_held_by = async |holder: Option<&str>, writer| {
        let mut guest = read_instance(&cell.store, GUEST).await;
        guest.status.node = holder.map(Into::into);
        let all = instances(&cell.store);
        all.update(&guest, &writer).await.unwrap();
    };
    is_held_by(None, Writer::agent(A)).await;
    reassign_instance(&cell.store, GUEST, "node-c").await;
    is_held_by(Some("node-c"), Writer::agent("node-c")).await;
    cell.a.vmm.vanish(GUEST);
    for _ in 0..3 {
        cell.a.agent.resync().await;
    }
    assert!(cell.a.has_a_disk().await);
    assert_eq!(cell.named_by(A).await, just(GUEST));
}

/// The copy of a move that was deleted stays until the guest has shown that it does
/// without: its node may be gone, and its disk with it.
#[tokio::test]
async fn a_copy_goes_once_the_guest_was_started_again_where_it_is() {
    let cell = Cell::new().await;
    cell.asks(MOVE, A, B).await;
    for _ in 0..2 {
        cell.b.agent.resync().await;
    }
    cell.b.gets_a_disk(MOVE).await;
    request_delete_migration(&cell.store, MOVE).await;

    // It is said to run, as before it went down for the move. Or to be down.
    let before = Some(Timestamp(1));
    for (state, since) in [
        (InstanceState::Running, before),
        (InstanceState::Stopped, None),
        (InstanceState::Unknown, None),
    ] {
        cell.guest_is_reported(state, since).await;
        cell.b.agent.resync().await;
        assert!(cell.b.has_a_disk().await, "{state:?}");
        assert_eq!(cell.named_by(B).await, just(GUEST), "{state:?}");
        assert_eq!(cell.says_of_the_copy().await, Some(ConditionStatus::False));
    }

    let after = Some(Timestamp(Timestamp::now().0 + 1));
    cell.guest_is_reported(InstanceState::Running, after).await;
    cell.b.vmm.fail(Fault::Delete, GUEST, "device is busy");
    cell.b.agent.resync().await;
    assert_eq!(cell.says_of_the_copy().await, Some(ConditionStatus::False));
    cell.b.vmm.heal(Fault::Delete, GUEST);
    cell.b.agent.resync().await;
    assert!(!cell.b.has_a_disk().await);
    assert_eq!(cell.named_by(B).await, Some(vec![]));
    assert_eq!(cell.says_of_the_copy().await, Some(ConditionStatus::True));
}

/// A node that was asked before anything was copied says so, and the source has the
/// guest as if nothing had been asked.
#[tokio::test]
async fn a_move_that_is_deleted_before_anything_was_copied_leaves_nothing() {
    let cell = Cell::new().await;
    cell.asks(MOVE, A, B).await;
    cell.b.agent.resync().await;
    request_delete_migration(&cell.store, MOVE).await;
    for _ in 0..3 {
        cell.both().await;
    }
    assert_eq!(cell.says_of_the_copy().await, Some(ConditionStatus::True));
    assert!(cell.a.vmm.is_running(GUEST));
    assert_eq!(cell.a.vmm.count(Fault::Stop, GUEST), 0);
}

/// A controller that leads no more may assign the guest to the destination from what it
/// has read before the move was deleted. Then the guest is there, and the move is over
/// like any other.
#[tokio::test]
async fn a_guest_that_is_assigned_although_the_move_was_deleted_leaves_nothing_behind() {
    let cell = Cell::new().await;
    cell.asks(MOVE, A, B).await;
    cell.is_let_go().await;
    cell.a.has_sent_its_disk(MOVE).await;
    cell.b.gets_a_disk(MOVE).await;

    request_delete_migration(&cell.store, MOVE).await;
    reassign_instance(&cell.store, GUEST, B).await;
    for _ in 0..4 {
        cell.both().await;
    }
    assert!(cell.b.vmm.is_running(GUEST));
    assert!(!cell.a.vmm.is_running(GUEST));
    let over = read_migration(&cell.store, MOVE).await.status.completed_at;
    assert!(over.is_some(), "the guest has arrived");
    assert!(cell.b.has_a_disk().await, "the only one there is");
    assert!(!cell.a.has_a_disk().await);
    assert_eq!(cell.named_by(A).await, Some(vec![]));
    assert_eq!(cell.named_by(B).await, Some(vec![]));
}

/// What cannot be read is no reason to delete anything, nor to say that it is gone.
#[tokio::test]
async fn a_disk_nobody_can_tell_about_is_named() {
    let cell = Cell::new().await;
    cell.asks(MOVE, A, B).await;
    cell.a.vmm.fail(Fault::Delete, GUEST, "device is busy");
    cell.arrives(MOVE, B).await;
    cell.a.vmm.heal(Fault::Delete, GUEST);

    // The first look of this agent already meets a disk that does not answer.
    let again = cell.a_again();
    cell.a.vmm.disk_answers(GUEST, false);
    again.resync().await;
    assert_eq!(cell.named_by(A).await, just(GUEST));
    cell.a.vmm.disk_answers(GUEST, true);

    // A move nobody can read, of this guest or of one it does not name.
    let key = format!("/{CELL}/migrations/{MOVE}");
    let stored = cell.store.get(&key).await.unwrap().unwrap().value;
    let spoiled = |instance: serde_json::Value| {
        let mut object: serde_json::Value = serde_json::from_slice(&stored).unwrap();
        object["spec"]["mode"] = "Teleport".into();
        object["spec"]["instance"] = instance;
        serde_json::to_vec(&object).unwrap()
    };
    let expect = velstra_cloud_store::Expect::Any;
    for (instance, named) in [(GUEST.into(), just(GUEST)), (7.into(), None)] {
        cell.store
            .put(&key, spoiled(instance), expect)
            .await
            .unwrap();
        let again = cell.a_again();
        again.resync().await;
        assert!(cell.a.has_a_disk().await);
        assert_eq!(cell.named_by(A).await, named);
    }
    cell.store.put(&key, stored, expect).await.unwrap();
    cell.a.agent.resync().await;
    assert!(!cell.a.has_a_disk().await);
    assert_eq!(cell.named_by(A).await, Some(vec![]));
}

/// A guest counts as deleted only if the cell says that there is none. Here the list of this
/// node does not have it, and asked for by its name it does not answer.
#[tokio::test]
async fn a_guest_that_cannot_be_read_is_not_one_that_was_deleted() {
    let brittle = Brittle::wrapping(store());
    let cell = Cell::on(brittle.clone()).await;
    cell.asks(MOVE, A, B).await;
    cell.a.vmm.fail(Fault::Delete, GUEST, "device is busy");
    cell.arrives(MOVE, B).await;
    cell.a.vmm.heal(Fault::Delete, GUEST);
    let tried = cell.a.vmm.count(Fault::Delete, GUEST);

    brittle.lag_behind_on(GUEST);
    brittle.refuse(GUEST);
    for agent in [&cell.a.agent, &cell.a_again()] {
        agent.resync().await;
        assert!(cell.a.has_a_disk().await);
        assert_eq!(cell.a.vmm.count(Fault::Delete, GUEST), tried);
        assert_eq!(cell.named_by(A).await, just(GUEST));
    }
    // That it is not in the list says nothing either.
    brittle.refuse_nothing();
    cell.guest_is_reported(InstanceState::Unknown, None).await;
    let mut guest = read_instance(&cell.store, GUEST).await;
    guest.status.node = None;
    let (all, holder) = (instances(&cell.store), Writer::agent(B));
    all.update(&guest, &holder).await.unwrap();
    cell.a.agent.resync().await;
    assert!(cell.a.has_a_disk().await, "nobody has it at the moment");

    brittle.catch_up();
    cell.guest_is_gone().await;
    cell.a.agent.resync().await;
    assert!(!cell.a.has_a_disk().await);
}

/// On storage both nodes have, what is beside the guest is the disk it runs from. Told of
/// it, a node names nothing. Not told, it names it, and deletes it just as little.
#[tokio::test]
async fn the_disk_of_a_guest_on_shared_storage_is_nobodys_to_clear_away() {
    for is_told in [true, false] {
        let cell = Cell::with_one_directory(is_told).await;

        // Deleted on the way, and the guest was started again since.
        cell.asks(MOVE, A, B).await;
        for _ in 0..3 {
            cell.b.agent.resync().await;
        }
        request_delete_migration(&cell.store, MOVE).await;
        let after = Some(Timestamp(Timestamp::now().0 + 1));
        cell.guest_is_reported(InstanceState::Running, after).await;
        // Nobody but the destination looks before it is gone.
        for _ in 0..3 {
            cell.b.agent.resync().await;
            assert!(cell.b.has_a_disk().await, "told: {is_told}");
        }
        cell.a.agent.resync().await;
        assert!(cell.a.vmm.is_running(GUEST));
        let named = if is_told { Some(vec![]) } else { just(GUEST) };
        assert_eq!(cell.named_by(B).await, named, "told: {is_told}");
        if !is_told {
            continue;
        }
        // And there and back.
        for (name, from, to) in [(THERE, A, B), (BACK, B, A)] {
            cell.asks(name, from, to).await;
            cell.arrives(name, to).await;
            for _ in 0..3 {
                cell.both().await;
            }
            assert!(cell.a.has_a_disk().await && cell.b.has_a_disk().await);
            assert_eq!(cell.named_by(A).await, Some(vec![]));
            assert_eq!(cell.named_by(B).await, Some(vec![]));
        }
        assert!(cell.a.vmm.is_running(GUEST));
    }
}

/// Whatever a node is told about its storage, it deletes the disk of a guest that has left
/// only if it has copied it itself. Here it is not told any more after the move.
#[tokio::test]
async fn a_source_that_forgets_that_it_shares_its_storage_deletes_nothing() {
    let mut cell = Cell::with_one_directory(true).await;
    cell.asks(MOVE, A, B).await;
    cell.arrives(MOVE, B).await;
    cell.a_forgets();
    cell.stays_on_b().await;
}

/// And here in the middle of the move, when it has let the guest go already.
#[tokio::test]
async fn a_source_that_forgets_it_during_the_move_deletes_nothing() {
    let mut cell = Cell::with_one_directory(true).await;
    cell.asks(MOVE, A, B).await;
    cell.is_let_go().await;
    cell.a_forgets();
    cell.arrives(MOVE, B).await;
    cell.stays_on_b().await;
}

/// That a move has copied the disk is said of that move alone. The guest goes, comes back
/// and goes again, and the last time nothing is copied.
#[tokio::test]
async fn a_disk_that_was_sent_once_is_not_old_after_every_move() {
    let mut cell = Cell::new().await;
    cell.a.vmm.fail(Fault::Delete, GUEST, "device is busy");
    cell.asks(MOVE, A, B).await;
    cell.arrives(MOVE, B).await;
    for (name, from, to) in [(BACK, B, A), (THERE, A, B)] {
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        cell.asks(name, from, to).await;
        if to == A {
            cell.a.gets_a_disk(name).await;
        } else {
            cell.marks = false;
            // As if its first start had left the mark there.
            cell.a.has_sent_its_disk(MOVE).await;
        }
        cell.arrives(name, to).await;
    }
    cell.a.vmm.heal(Fault::Delete, GUEST);
    for _ in 0..3 {
        cell.both().await;
    }
    assert!(cell.b.vmm.is_running(GUEST));
    assert!(cell.a.has_a_disk().await);
    assert_eq!(cell.named_by(A).await, just(GUEST));
}

/// The destination has said yes and gone silent, and the move was given up. When that
/// machine is back it takes nothing: not the guest, by its old yes, nor what was copied
/// to it. The guest runs where it was, and the copy is deleted once it does.
#[tokio::test]
async fn a_destination_that_comes_back_does_not_take_a_guest_that_stayed() {
    // Nothing is copied before the guest has stopped.
    for (has_let_go, has_a_copy) in [(false, false), (true, false), (true, true)] {
        let case = format!("let go: {has_let_go}, copied: {has_a_copy}");
        let cell = Cell::new().await;
        cell.asks(MOVE, A, B).await;
        cell.b.agent.resync().await;
        cell.b.agent.resync().await;
        assert!(is_accepted(&read_migration(&cell.store, MOVE).await));
        if has_let_go {
            cell.is_let_go().await;
            assert!(!cell.a.vmm.is_running(GUEST), "{case}");
            cell.a.has_sent_its_disk(MOVE).await;
        }
        if has_a_copy {
            cell.b.gets_a_disk(MOVE).await;
        }
        give_up(&cell.store, MOVE, GUEST).await;

        // Back before the source has seen any of it.
        for _ in 0..3 {
            cell.b.agent.resync().await;
            assert!(!cell.b.vmm.is_running(GUEST), "{case}");
        }
        assert_eq!(cell.b.has_a_disk().await, has_a_copy, "{case}: too early");
        for _ in 0..3 {
            cell.both().await;
        }
        assert!(cell.a.vmm.is_running(GUEST), "{case}");
        assert!(!cell.b.vmm.is_running(GUEST), "{case}");
        let guest = read_instance(&cell.store, GUEST).await;
        assert_eq!(guest.status.node.as_deref(), Some(A), "{case}");
        assert!(cell.a.has_a_disk().await, "{case}: the disk it runs from");
        assert!(!cell.b.has_a_disk().await, "{case}");
        assert_eq!(cell.named_by(B).await, Some(vec![]), "{case}");
    }
}

/// That the guest is gone says nothing about a file that is not known to have been its
/// disk. Its delete has left it, and so does the record of its move.
#[tokio::test]
async fn a_file_that_the_delete_of_a_moved_guest_has_left_stays() {
    for boots_from_a_volume in [false, true] {
        let case = format!("from a volume: {boots_from_a_volume}");
        let cell = Cell::new().await;
        cell.asks(MOVE, A, B).await;
        cell.arrives(MOVE, B).await;
        assert!(!cell.a.has_a_disk().await, "{case}");

        // Somebody has put another one in its place, on both.
        for machine in [&cell.a, &cell.b] {
            machine.vmm.delete(GUEST).await.unwrap();
            machine.gets_a_disk_nobody_marked().await;
            machine.vmm.has_the_id(GUEST, Some("another-guest.node-c"));
        }
        if boots_from_a_volume {
            let volume = "projects/p1/volumes/root";
            edit_instance(&cell.store, GUEST, |s| s.boot_volume = volume.into()).await;
        }
        let deleted = |m: &Machine| m.vmm.count(Fault::Delete, GUEST);
        let before = (deleted(&cell.a), deleted(&cell.b));
        cell.guest_is_deleted_on(&cell.b).await;
        for _ in 0..4 {
            cell.both().await;
            assert!(cell.a.has_a_disk().await, "{case}: on the source");
            assert!(cell.b.has_a_disk().await, "{case}: on the destination");
        }
        assert_eq!((deleted(&cell.a), deleted(&cell.b)), before, "{case}");
        assert_eq!(cell.named_by(A).await, just(GUEST), "{case}");
        assert_eq!(cell.named_by(B).await, just(GUEST), "{case}");
    }
}

/// The source has copied its disk, so what it still has is old, also when the guest was
/// deleted before it has looked, or while it was away.
#[tokio::test]
async fn the_source_deletes_its_old_disk_when_the_guest_is_gone_already() {
    for was_away in [false, true] {
        let case = format!("away: {was_away}");
        let cell = Cell::new().await;
        cell.arrives_unseen_by_a().await;
        cell.guest_is_deleted_on(&cell.b).await;
        assert!(!cell.b.has_a_disk().await, "{case}");
        assert!(cell.a.has_a_disk().await, "{case}");
        // Its last word is from before the move was over.
        let again = cell.a_again();
        let agent = if was_away { &again } else { &cell.a.agent };
        cell.a.vmm.fail(Fault::Delete, GUEST, "device is busy");
        agent.resync().await;
        assert_eq!(cell.named_by(A).await, just(GUEST), "{case}");
        assert_eq!(cell.record_waits_for().await.as_deref(), Some(A), "{case}");

        cell.a.vmm.heal(Fault::Delete, GUEST);
        agent.resync().await;
        assert!(!cell.a.has_a_disk().await, "{case}");
        assert_eq!(cell.named_by(A).await, Some(vec![]), "{case}");
        assert_eq!(cell.record_waits_for().await, None, "{case}");
    }
}

/// The guest was deleted although its move was still open. What the move has copied is then
/// old on both, and anything else stays.
#[tokio::test]
async fn what_a_move_has_copied_of_a_guest_that_went_on_its_way_is_deleted() {
    for (is_marked, is_deleted) in [(true, false), (true, true), (false, false), (false, true)] {
        let case = format!("marked: {is_marked}, move deleted: {is_deleted}");
        let cell = Cell::new().await;
        cell.asks(MOVE, A, B).await;
        cell.is_let_go().await;
        if is_marked {
            cell.a.has_sent_its_disk(MOVE).await;
            cell.b.gets_a_disk(MOVE).await;
        } else {
            cell.b.gets_a_disk_nobody_marked().await;
        }
        cell.guest_is_gone().await;
        if is_deleted {
            request_delete_migration(&cell.store, MOVE).await;
        }
        for _ in 0..3 {
            cell.both().await;
        }
        assert_eq!(cell.a.has_a_disk().await, !is_marked, "{case}");
        assert_eq!(cell.b.has_a_disk().await, !is_marked, "{case}");
    }
}

/// A new guest of the same name is put where the old one has left its disk. That one is
/// old, whoever has the name now. A file nobody has sent is not touched.
#[tokio::test]
async fn a_new_guest_does_not_keep_what_an_earlier_one_has_left() {
    for is_sent in [true, false] {
        let case = format!("sent: {is_sent}");
        let cell = Cell::new().await;
        cell.arrives_unseen_by_a().await;
        cell.guest_is_deleted_on(&cell.b).await;
        if !is_sent {
            cell.a.vmm.delete(GUEST).await.unwrap();
            cell.a.gets_a_disk_nobody_marked().await;
            cell.a.vmm.has_the_id(GUEST, Some("another-guest.node-a"));
        }
        let made = cell.a.vmm.count(Fault::Disk, GUEST);
        tokio::time::sleep(Duration::from_millis(5)).await;
        create_instance(&cell.store, GUEST, Some(A), None, &[]).await;
        for _ in 0..4 {
            cell.a.agent.resync().await;
        }
        assert_eq!(cell.a.vmm.is_running(GUEST), is_sent, "{case}");
        let made = cell.a.vmm.count(Fault::Disk, GUEST) - made;
        assert_eq!(made, usize::from(is_sent), "{case}");
        let named = if is_sent { Some(vec![]) } else { just(GUEST) };
        assert_eq!(cell.named_by(A).await, named, "{case}");
        // Its own disk stays with it.
        for _ in 0..3 {
            cell.a.agent.resync().await;
        }
        assert!(cell.a.has_a_disk().await, "{case}");
        assert_eq!(cell.a.vmm.is_running(GUEST), is_sent, "{case}");
    }
}

/// What was sent stays when the guest that is given to the old source is the same one, or has
/// been given that disk by an operator, or has other things in that directory.
#[tokio::test]
async fn a_disk_that_was_sent_is_kept_for_the_guest_that_may_need_it() {
    for case in ["the same guest", "an operator chose it", "from a volume"] {
        let cell = Cell::new().await;
        cell.arrives_unseen_by_a().await;
        if case == "the same guest" {
            // Its node is lost, and nobody has moved it back.
            let mut guest = read_instance(&cell.store, GUEST).await;
            guest.status.node = None;
            let all = instances(&cell.store);
            all.update(&guest, &Writer::agent(B)).await.unwrap();
            reassign_instance(&cell.store, GUEST, A).await;
        } else {
            cell.guest_is_deleted_on(&cell.b).await;
            tokio::time::sleep(Duration::from_millis(5)).await;
            let new = create_instance(&cell.store, GUEST, Some(A), None, &[]).await;
            if case == "from a volume" {
                let volume = "projects/p1/volumes/root";
                edit_instance(&cell.store, GUEST, |s| s.boot_volume = volume.into()).await;
            } else {
                cell.a.vmm.has_the_id(GUEST, Some(&given_by(&new, A)));
            }
        }
        for _ in 0..4 {
            cell.a.agent.resync().await;
        }
        assert!(cell.a.has_a_disk().await, "{case}");
        assert_eq!(cell.a.vmm.count(Fault::Delete, GUEST), 0, "{case}");
    }
}
