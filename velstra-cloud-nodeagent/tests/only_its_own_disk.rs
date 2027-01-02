//! A guest starts only from its own root disk. Another file may have that name: the disk of
//! an earlier guest, or an old copy of this one that a move has left behind. Such a file is
//! neither started from, nor replaced, nor deleted.

mod common;

use std::{path::Path, sync::Arc, time::Duration};

use common::{
    transfer::{copies_to, stand_ins_once},
    *,
};
use velstra_cloud_model::{
    Writer,
    disk_id::{self, Said, given_by},
    meta::{ConditionStatus, Timestamp},
    migration::{MigrationMode, MigrationStatus},
    resources::{DesiredState, Instance},
};
use velstra_cloud_nodeagent::{
    Agent, AgentConfig, FakeDatapath, FakeNetwork, FakeVmm, Vmm, fake::Fault, hostfs::slug,
};

const A: &str = "node-a";
const B: &str = "node-b";
const GUEST: &str = "projects/p1/instances/i1";
const MOVE: &str = "projects/p1/migrations/m1";

struct Machine {
    agent: Agent,
    vmm: FakeVmm,
}

impl Machine {
    async fn has_a_disk(&self) -> bool {
        self.vmm.root_disk_gib(GUEST).await.unwrap().is_some()
    }

    /// Something called like the disk of the guest, with this beside it.
    async fn has_a_file(&self, id: Option<&str>) {
        let made = self.vmm.create_disk(GUEST, 20, "", Default::default());
        made.await.unwrap();
        self.vmm.has_the_id(GUEST, id);
    }

    async fn passes(&self) {
        for _ in 0..3 {
            self.agent.resync().await;
        }
    }
}

/// Two machines with disks of their own, and a guest that the first is given.
struct Cell {
    store: Arc<dyn velstra_cloud_store::Store>,
    a: Machine,
    b: Machine,
    dir: tempfile::TempDir,
}

/// An agent that copies the root disk of a guest that leaves to the other node.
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

impl Cell {
    async fn new() -> Self {
        stand_ins_once();
        let (store, dir) = (store(), tempfile::tempdir().unwrap());
        let network = FakeNetwork::new();
        let machine = |id| {
            let vmm = network.host(id);
            vmm.loses_the_shared_storage();
            let of_the_guest = dir.path().join(id).join(slug(GUEST));
            std::fs::create_dir_all(&of_the_guest).unwrap();
            let disk = of_the_guest.join("root.raw");
            if id == A {
                std::fs::write(&disk, "a disk").unwrap();
            }
            vmm.with_disk_file(GUEST, disk);
            let agent = copying(&store, id, &vmm, dir.path());
            Machine { agent, vmm }
        };
        let (a, b) = (machine(A), machine(B));
        create_instance(&store, GUEST, Some(A), None, &[]).await;
        create_node(&store, A).await;
        create_node(&store, B).await;
        Self { store, a, b, dir }
    }

    async fn with_a_guest_that_runs() -> Self {
        let cell = Self::new().await;
        cell.a.passes().await;
        assert!(cell.a.vmm.is_running(GUEST));
        cell
    }

    async fn guest(&self) -> Instance {
        read_instance(&self.store, GUEST).await
    }

    async fn id(&self) -> String {
        match disk_id::said(&self.guest().await.status) {
            Said::Id(id) => id.to_string(),
            other => panic!("{other:?}"),
        }
    }

    /// It is down on this node, which says what to do and has touched nothing.
    async fn is_kept_down(&self, node: &str, case: &str) {
        let machine = self.on(node);
        let (made, ended) = (
            machine.vmm.count(Fault::Disk, GUEST),
            machine.vmm.count(Fault::Delete, GUEST),
        );
        machine.passes().await;
        assert!(!machine.vmm.is_running(GUEST), "{case}");
        assert_eq!(machine.vmm.count(Fault::Disk, GUEST), made, "{case}");
        assert_eq!(machine.vmm.count(Fault::Delete, GUEST), ended, "{case}");
        let guest = self.guest().await;
        let said = condition(&guest.status.conditions, "HostActions");
        assert_eq!(said.status, ConditionStatus::False, "{case}: {said:?}");
        let path = machine.vmm.disk_path(GUEST).unwrap();
        for part in [node, "operator", path.to_str().unwrap()] {
            assert!(said.message.contains(part), "{case}: {said:?}");
        }
        let named = read_node(&self.store, node).await.status.old_disks;
        assert_eq!(named, Some(vec![GUEST.to_string()]), "{case}");
    }

    /// Do what the node says: write down that this is the disk.
    async fn is_decided_for(&self, node: &str) {
        let said = self.guest().await;
        let said = condition(&said.status.conditions, "HostActions");
        let rest = said.message.split_once("write ").unwrap().1;
        let id = rest.split_once(" to root.id").unwrap().0;
        self.on(node).vmm.has_the_id(GUEST, Some(id));
        self.on(node).passes().await;
    }

    fn on(&self, node: &str) -> &Machine {
        if node == A { &self.a } else { &self.b }
    }

    /// An agent from before ids lets it go, or its node is lost: nothing is said of a disk.
    async fn goes_without_a_word(&self, to: &str) {
        let mut guest = self.guest().await;
        let holder = guest.status.node.take().unwrap();
        let all = instances(&self.store);
        all.update(&guest, &Writer::agent(&holder)).await.unwrap();
        self.on(&holder).vmm.vanish(GUEST);
        reassign_instance(&self.store, GUEST, to).await;
    }

    async fn asks(&self) {
        let (mode, status) = (MigrationMode::Reboot, MigrationStatus::default());
        create_migration(&self.store, MOVE, GUEST, A, B, mode, status).await;
        for _ in 0..2 {
            self.b.agent.resync().await;
        }
    }

    /// The source has copied the disk, and lets the guest go in the same write that says so.
    async fn is_let_go(&self) -> String {
        let old = self.id().await;
        let uid = read_migration(&self.store, MOVE).await.meta.uid;
        for _ in 0..400 {
            self.a.agent.resync().await;
            let is_let_go = self.guest().await.status.node.is_none();
            let id = self.id().await;
            assert_eq!(id, if is_let_go { &uid } else { &old }.as_str());
            if is_let_go {
                self.a.vmm.has_sent(GUEST, &uid);
                return uid;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("it was not let go: {:?}", self.guest().await.status);
    }

    async fn the_move_is_deleted(&self) {
        request_delete_migration(&self.store, MOVE).await;
    }

    async fn the_record_is_gone(&self) {
        let record = read_migration(&self.store, MOVE).await;
        let who = Writer::controller("test");
        let all = migrations(&self.store);
        all.delete(MOVE, record.meta.revision, &who).await.unwrap();
    }
}

#[tokio::test]
async fn a_new_guest_does_not_start_from_a_disk_that_is_there() {
    for id in [None, Some("another-guest.node-a")] {
        let case = format!("{id:?}");
        let cell = Cell::new().await;
        cell.a.has_a_file(id).await;
        cell.is_kept_down(A, &case).await;
        cell.a.vmm.has_the_id(GUEST, None);
        cell.is_kept_down(A, &case).await;

        // An agent that was just started has no other opinion.
        let again = copying(&cell.store, A, &cell.a.vmm, cell.dir.path());
        again.resync().await;
        assert!(!cell.a.vmm.is_running(GUEST), "{case}");

        cell.is_decided_for(A).await;
        assert!(cell.a.vmm.is_running(GUEST), "{case}");
        assert_eq!(cell.a.vmm.count(Fault::Disk, GUEST), 1, "{case}");
        let named = read_node(&cell.store, A).await.status.old_disks;
        assert_eq!(named, Some(vec![]), "{case}");
    }
}

/// It never had one, so nothing is lost by making it one.
#[tokio::test]
async fn once_that_file_is_gone_the_guest_gets_its_own() {
    let cell = Cell::new().await;
    cell.a.has_a_file(None).await;
    cell.is_kept_down(A, "there").await;
    cell.a.vmm.delete(GUEST).await.unwrap();
    cell.a.passes().await;
    assert!(cell.a.vmm.is_running(GUEST));
    assert_eq!(cell.id().await, given_by(&cell.guest().await, A));
}

#[tokio::test]
async fn the_delete_of_a_guest_leaves_a_file_that_may_be_anothers() {
    let cell = Cell::new().await;
    cell.a.has_a_file(None).await;
    cell.is_kept_down(A, "before").await;
    let deleted = cell.a.vmm.count(Fault::Delete, GUEST);
    request_delete_instance(&cell.store, GUEST).await;
    cell.a.passes().await;
    assert!(cell.a.has_a_disk().await);
    assert_eq!(cell.a.vmm.count(Fault::Delete, GUEST), deleted);
    let guest = cell.guest().await;
    let said = condition(&guest.status.conditions, "Released");
    assert_eq!(said.status, ConditionStatus::True, "{said:?}");

    // Its own goes with it.
    let cell = Cell::with_a_guest_that_runs().await;
    request_delete_instance(&cell.store, GUEST).await;
    cell.a.passes().await;
    assert!(!cell.a.has_a_disk().await);
}

/// Such a guest never has a root disk of its own in its directory.
#[tokio::test]
async fn the_delete_of_a_guest_that_boots_from_a_volume_leaves_a_disk_that_is_there() {
    for (has_a_file, can_be_read) in [(true, true), (true, false), (false, true)] {
        let case = format!("there: {has_a_file}, readable: {can_be_read}");
        let cell = Cell::new().await;
        let volume = "projects/p1/volumes/root";
        edit_instance(&cell.store, GUEST, |s| s.boot_volume = volume.into()).await;
        if has_a_file {
            cell.a.has_a_file(Some("another-guest.node-a")).await;
        }
        cell.a.passes().await;
        cell.a.vmm.disk_answers(GUEST, can_be_read);
        request_delete_instance(&cell.store, GUEST).await;
        cell.a.passes().await;
        // Otherwise its directory goes.
        let is_deleted = cell.a.vmm.count(Fault::Delete, GUEST) > 0;
        assert_eq!(is_deleted, !has_a_file, "{case}");
        cell.a.vmm.disk_answers(GUEST, true);
        assert_eq!(cell.a.has_a_disk().await, has_a_file, "{case}");
        let guest = cell.guest().await;
        let said = condition(&guest.status.conditions, "Released");
        // What could not be looked at may be its own.
        let has_let_go = said.status == ConditionStatus::True;
        assert_eq!(has_let_go, can_be_read, "{case}: {said:?}");
        cell.a.passes().await;
        let guest = cell.guest().await;
        let said = condition(&guest.status.conditions, "Released");
        assert_eq!(said.status, ConditionStatus::True, "{case}: {said:?}");
    }
}

/// Storage that fails is no word about the disk.
#[tokio::test]
async fn an_id_that_cannot_be_read_now_is_read_again() {
    let cell = Cell::with_a_guest_that_runs().await;
    let id = cell.id().await;
    cell.a.vmm.has_a_stuck_id(GUEST, true);
    cell.a.passes().await;
    assert!(cell.a.vmm.is_running(GUEST), "it is not stopped for that");

    cell.a.vmm.vanish(GUEST);
    cell.a.passes().await;
    assert!(!cell.a.vmm.is_running(GUEST));
    let guest = cell.guest().await;
    let said = condition(&guest.status.conditions, "HostActions");
    assert!(said.message.contains("input/output error"), "{said:?}");
    assert_eq!(cell.id().await, id);

    cell.a.vmm.has_a_stuck_id(GUEST, false);
    cell.a.passes().await;
    assert!(cell.a.vmm.is_running(GUEST));
    assert_eq!(cell.a.vmm.count(Fault::Disk, GUEST), 1);
}

/// The agent was stopped after it had made the disk, and before it could say so.
#[tokio::test]
async fn a_disk_that_was_just_made_is_found_again() {
    let cell = Cell::new().await;
    let id = given_by(&cell.guest().await, A);
    cell.a.has_a_file(Some(&id)).await;
    cell.a.passes().await;
    assert!(cell.a.vmm.is_running(GUEST));
    assert_eq!(cell.a.vmm.count(Fault::Disk, GUEST), 1, "the one there");
    assert_eq!(cell.id().await, id);
}

/// The next node has a file of that name, and the guest comes without a copy: from an agent
/// that knows nothing of ids, with a record of the move or without, or out of a recovery.
#[tokio::test]
async fn a_guest_does_not_start_from_an_old_copy_of_itself() {
    for has_moved in [false, true] {
        for id in [
            None,
            Some("an-earlier-move"),
            Some("an-earlier-move.node-b"),
        ] {
            let case = format!("moved: {has_moved}, {id:?}");
            let cell = Cell::with_a_guest_that_runs().await;
            edit_instance(&cell.store, GUEST, |s| {
                s.desired_state = DesiredState::Stopped
            })
            .await;
            cell.b.has_a_file(id).await;
            if has_moved {
                let (mode, node) = (MigrationMode::Reboot, Some(B.to_string()));
                let status = MigrationStatus {
                    node,
                    ..Default::default()
                };
                create_migration(&cell.store, MOVE, GUEST, A, B, mode, status).await;
            }
            let its = cell.id().await;
            cell.goes_without_a_word(B).await;
            cell.b.passes().await;
            if has_moved {
                let record = read_migration(&cell.store, MOVE).await;
                assert_eq!(record.status.completed_at, None, "{case}: it has not come");
            }
            edit_instance(&cell.store, GUEST, |s| {
                s.desired_state = DesiredState::Running
            })
            .await;
            cell.is_kept_down(B, &case).await;
            assert_eq!(cell.id().await, its, "{case}");
            cell.is_decided_for(B).await;
            assert!(cell.b.vmm.is_running(GUEST), "{case}");
        }
    }
}

/// The disk is copied to its end, and the move ends before the source has let the guest go.
/// The guest writes on, and what is there is not its disk, however it gets there later.
#[tokio::test]
async fn a_copy_of_a_move_that_was_given_up_is_not_the_guests() {
    for is_record_there in [true, false] {
        let cell = Cell::with_a_guest_that_runs().await;
        cell.asks().await;
        let uid = read_migration(&cell.store, MOVE).await.meta.uid;
        cell.b.vmm.has_a_copy(GUEST, &uid);
        if !is_record_there {
            cell.the_move_is_deleted().await;
        }
        cell.goes_without_a_word(B).await;
        cell.is_kept_down(B, &format!("record: {is_record_there}"))
            .await;
    }
}

/// The source has let it go, and the move is given up before the destination has taken it.
/// Nothing has run since, so the disk here is as good as the copy.
#[tokio::test]
async fn a_guest_that_nobody_has_taken_starts_where_it_was() {
    let cell = Cell::with_a_guest_that_runs().await;
    cell.asks().await;
    let uid = cell.is_let_go().await;
    cell.b.vmm.has_a_copy(GUEST, &uid);
    give_up(&cell.store, MOVE, GUEST).await;
    for _ in 0..3 {
        cell.a.agent.resync().await;
        cell.b.agent.resync().await;
    }
    assert!(
        cell.a.vmm.is_running(GUEST),
        "{:?}",
        cell.guest().await.status
    );
    assert_eq!(cell.id().await, format!("{uid}.{A}"));

    cell.the_record_is_gone().await;

    // Another copy by that move is an old one from now on.
    cell.b.vmm.has_a_copy(GUEST, &uid);
    cell.goes_without_a_word(B).await;
    cell.is_kept_down(B, "the copy").await;
}

/// The destination has taken it. Whether it has started the guest is not known here.
#[tokio::test]
async fn a_guest_that_was_taken_does_not_go_back_to_its_old_disk() {
    for has_run in [false, true] {
        let cell = Cell::with_a_guest_that_runs().await;
        cell.asks().await;
        let uid = cell.is_let_go().await;
        cell.b.vmm.has_a_copy(GUEST, &uid);
        reassign_instance(&cell.store, GUEST, B).await;
        cell.b.agent.resync().await;
        let guest = cell.guest().await;
        assert_eq!(guest.status.node.as_deref(), Some(B));
        assert_eq!(cell.id().await, format!("{uid}.{B}"));
        if has_run {
            cell.b.passes().await;
            assert!(cell.b.vmm.is_running(GUEST));
        }
        cell.the_record_is_gone().await;
        cell.goes_without_a_word(A).await;
        cell.is_kept_down(A, &format!("has run: {has_run}")).await;
    }
}

/// An older agent writes `.copied` beside the copy, leaves the id of whatever was there, and
/// says nothing of the guest.
#[tokio::test]
async fn a_copy_by_an_older_agent_is_the_guests() {
    for id in [None, Some("an-earlier-move.node-b")] {
        let cell = Cell::with_a_guest_that_runs().await;
        cell.asks().await;
        let uid = read_migration(&cell.store, MOVE).await.meta.uid;
        cell.b.vmm.has_the_id(GUEST, id);
        cell.b.vmm.has_a_copy_by_an_older_agent(GUEST, &uid);
        cell.goes_without_a_word(B).await;
        cell.b.passes().await;
        assert!(cell.b.vmm.is_running(GUEST), "{id:?}");
        assert_eq!(cell.id().await, format!("{uid}.{B}"), "{id:?}");
        // Also after the record is over.
        cell.b.vmm.vanish(GUEST);
        let mut record = read_migration(&cell.store, MOVE).await;
        record.status.completed_at = Some(Timestamp::now());
        let all = migrations(&cell.store);
        all.update(&record, &Writer::agent(B)).await.unwrap();
        cell.b.passes().await;
        assert!(cell.b.vmm.is_running(GUEST), "{id:?}");
    }
}

/// Every node has the same file, so it keeps its id wherever the guest is.
#[tokio::test]
async fn on_storage_that_all_nodes_have_the_id_stays() {
    let store = store();
    let network = FakeNetwork::new();
    let machine = |id| {
        let mut config = AgentConfig::new(id, REGION, CELL);
        config.shared_state = true;
        let (vmm, wires) = (network.host(id), Arc::new(FakeDatapath::new()));
        let agent = Agent::new(store.clone(), config, Arc::new(vmm.clone()), wires);
        Machine {
            agent: agent.pretend_no_networks(),
            vmm,
        }
    };
    let dir = tempfile::tempdir().unwrap();
    let (a, b) = (machine(A), machine(B));
    create_instance(&store, GUEST, Some(A), None, &[]).await;
    create_node(&store, A).await;
    create_node(&store, B).await;
    let cell = Cell { store, a, b, dir };
    cell.a.passes().await;
    let id = cell.id().await;
    cell.asks().await;
    for _ in 0..6 {
        cell.a.agent.resync().await;
        cell.b.agent.resync().await;
    }
    assert_eq!(cell.guest().await.status.node, None, "it was let go");
    assert_eq!(cell.id().await, id);
    reassign_instance(&cell.store, GUEST, B).await;
    cell.b.passes().await;
    assert!(cell.b.vmm.is_running(GUEST));
    assert_eq!(cell.id().await, id);
}

#[tokio::test]
async fn no_image_is_made_of_a_file_that_may_be_anothers() {
    let cell = Cell::new().await;
    edit_instance(&cell.store, GUEST, |s| {
        s.desired_state = DesiredState::Stopped
    })
    .await;
    cell.a.has_a_file(None).await;
    let target = tempfile::tempdir().unwrap();
    create_target(&cell.store, "archive", target.path().to_str().unwrap()).await;
    create_capture(&cell.store, "golden", GUEST, A).await;
    for is_stuck in [false, true] {
        cell.a.vmm.has_a_stuck_id(GUEST, is_stuck);
        cell.a.passes().await;
        let capture = read_capture(&cell.store, "golden").await;
        assert_eq!(capture.status.digest, None, "stuck: {is_stuck}");
        let said = capture
            .status
            .conditions
            .iter()
            .find(|c| c.reason == "NoDisk");
        let said = &said.unwrap().message;
        // A project reads it as it is.
        for part in [A, "root.id", target.path().to_str().unwrap()] {
            assert!(!said.contains(part), "{said}");
        }
        assert_eq!(std::fs::read_dir(target.path()).unwrap().count(), 0);
    }
    let id = given_by(&cell.guest().await, A);
    cell.a.vmm.has_a_stuck_id(GUEST, false);
    cell.a.vmm.has_the_id(GUEST, Some(&id));
    cell.a.passes().await;
    let capture = read_capture(&cell.store, "golden").await;
    let guest = cell.guest().await.status;
    assert!(
        capture.status.digest.is_some(),
        "{:?} {guest:?}",
        capture.status
    );
}

/// A disk that is full does not keep the guest from being deleted, with its disk.
#[tokio::test]
async fn a_guest_is_deleted_without_an_id_beside_its_disk() {
    for is_stopped in [false, true] {
        let cell = Cell::with_a_guest_that_runs().await;
        if is_stopped {
            stop_instance(&cell.store, GUEST).await;
            cell.a.passes().await;
            assert!(!cell.a.vmm.is_running(GUEST));
        }
        // As an older agent leaves it.
        cell.a.vmm.has_the_id(GUEST, None);
        let mut guest = cell.guest().await;
        for said in &mut guest.status.conditions {
            if said.kind == "RootDisk" {
                said.message.clear();
            }
        }
        let all = instances(&cell.store);
        all.update(&guest, &Writer::agent(A)).await.unwrap();
        cell.a.vmm.cannot_write_ids(true);
        cell.a.passes().await;
        let guest = cell.guest().await;
        let said = condition(&guest.status.conditions, "HostActions");
        assert_eq!(
            said.status == ConditionStatus::True,
            !is_stopped,
            "{said:?}"
        );
        assert_eq!(
            cell.a.vmm.is_running(GUEST),
            !is_stopped,
            "it stays as it is"
        );

        // The first try does not get through.
        cell.a.vmm.fail(Fault::Delete, GUEST, "busy");
        request_delete_instance(&cell.store, GUEST).await;
        cell.a.passes().await;
        assert!(cell.a.has_a_disk().await);
        cell.a.vmm.heal(Fault::Delete, GUEST);
        cell.a.passes().await;
        assert!(!cell.a.has_a_disk().await, "stopped: {is_stopped}");
        let guest = cell.guest().await;
        let said = condition(&guest.status.conditions, "Released");
        assert_eq!(said.status, ConditionStatus::True, "{said:?}");
    }
}

/// Only a move with a restart copies a disk. A live one leaves it, and its id, alone.
#[tokio::test]
async fn a_live_move_copies_no_disk() {
    let cell = Cell::with_a_guest_that_runs().await;
    let id = cell.id().await;
    let (mode, status) = (MigrationMode::Live, MigrationStatus::default());
    create_migration(&cell.store, MOVE, GUEST, A, B, mode, status).await;
    for _ in 0..6 {
        cell.b.agent.resync().await;
        cell.a.agent.resync().await;
    }
    assert!(cell.a.vmm.is_running(GUEST));
    assert_eq!(cell.guest().await.status.node.as_deref(), Some(A));
    assert_eq!(cell.id().await, id);
    assert!(!cell.b.has_a_disk().await);
}

/// What is not known to be the disk of a guest does not follow it to another node.
#[tokio::test]
async fn a_guest_is_not_moved_with_a_file_that_may_be_anothers() {
    let cell = Cell::new().await;
    cell.a.has_a_file(None).await;
    cell.is_kept_down(A, "before").await;
    cell.asks().await;
    for _ in 0..4 {
        cell.a.agent.resync().await;
        cell.b.agent.resync().await;
    }
    assert_eq!(cell.guest().await.status.node.as_deref(), Some(A));
    let copy = cell.dir.path().join(B).join(slug(GUEST)).join("root.raw");
    assert!(!copy.exists(), "it was copied");
    cell.is_kept_down(A, "after").await;
}

/// The destination has a file of that name, which nobody knows. The move goes on, the guest
/// runs from its copy, and the file is kept and named for as long as it is there.
#[tokio::test]
async fn a_move_sets_aside_what_it_finds() {
    let cell = Cell::with_a_guest_that_runs().await;
    let dir = cell.dir.path().join(B).join(slug(GUEST));
    std::fs::write(dir.join("root.raw"), "somebody's").unwrap();
    cell.asks().await;
    let uid = cell.is_let_go().await;
    let kept = format!("set-aside.{uid}.0.raw");
    assert_eq!(
        std::fs::read_to_string(dir.join(&kept)).unwrap(),
        "somebody's"
    );

    cell.b.vmm.has_a_copy(GUEST, &uid);
    cell.b.passes().await;
    let named = async |node| read_node(&cell.store, node).await.status.old_disks;
    // Not under the name of the guest alone: no record of a move waits for it.
    assert_eq!(named(B).await, Some(vec![format!("{GUEST} ({kept})")]));
    request_delete_instance(&cell.store, GUEST).await;
    cell.b.passes().await;
    assert_eq!(named(B).await, Some(vec![format!("{GUEST} ({kept})")]));
    std::fs::remove_file(dir.join(&kept)).unwrap();
    cell.b.passes().await;
    assert_eq!(named(B).await, Some(vec![]));
}
