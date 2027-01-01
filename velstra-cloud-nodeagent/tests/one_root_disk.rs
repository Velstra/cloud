//! A guest has one root disk. A node that is given a guest which had one, and does not
//! find it, makes none: the guest stays down and its condition says why.

mod common;

use std::{io::Read, sync::Arc};

use common::*;
use velstra_cloud_model::{
    ConditionStatus, Writer,
    disk_id::{self, Said},
    meta::Timestamp,
    migration::{MigrationMode, MigrationStatus},
    resources::{DesiredState, ImageFormat},
    root_disk::{ROOT_DISK, Seen, note},
};
use velstra_cloud_nodeagent::{
    Agent, AgentConfig, FakeDatapath, FakeVmm, Vmm,
    fake::Fault,
    hostfs::{Layout, create_disk, root_disk_gib},
};

const A: &str = "node-a";
const B: &str = "node-b";
const GUEST: &str = "projects/p1/instances/i1";
const PORT: &str = "projects/p1/ports/a";
const MOVE: &str = "projects/p1/migrations/m1";

/// How far the move has come that there is a record of.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Record {
    Completed,
    Open,
    /// Deleted before it was over, and not gone yet.
    Deleted,
}

const RECORDS: [Record; 3] = [Record::Completed, Record::Open, Record::Deleted];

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

    /// A move to the second one.
    async fn has_a_record_of_its_move(&self, how: Record) {
        let status = MigrationStatus {
            node: Some(B.into()),
            completed_at: (how == Record::Completed).then(Timestamp::now),
            ..Default::default()
        };
        let mode = MigrationMode::Reboot;
        create_migration(&self.store, MOVE, GUEST, A, B, mode, status).await;
        if how == Record::Deleted {
            request_delete_migration(&self.store, MOVE).await;
        }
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
    for _ in 0..3 {
        cell.b.1.resync().await;
        assert!(
            !cell.b.0.is_running(GUEST),
            "nobody has said which one it is"
        );
    }
    let guest = read_instance(&cell.store, GUEST).await;
    let Said::Id(its) = disk_id::said(&guest.status) else {
        panic!("{:?}", guest.status.conditions);
    };
    let said = condition(&guest.status.conditions, "HostActions");
    assert!(
        said.message.contains(its) && said.message.contains(B),
        "{said:?}"
    );
    cell.b.0.has_the_id(GUEST, Some(its));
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
            cell.has_a_record_of_its_move(Record::Completed).await;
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
    for how in RECORDS {
        let mut cell = Cell::new().await;
        cell.has_a_record_of_its_move(how).await;
        cell.is_given_to_b().await;
        cell.stays_down_on_b().await;

        let record = read_migration(&cell.store, MOVE).await;
        let who = Writer::controller("test");
        let all = migrations(&cell.store);
        all.delete(MOVE, record.meta.revision, &who).await.unwrap();
        cell.b.1 = agent(&cell.store, B, &cell.b.0);
        cell.stays_down_on_b().await;
    }
}

/// The record of the move is of the guest that had this name before. The new one has never
/// had a disk, and its node makes it one.
#[tokio::test]
async fn a_new_guest_with_the_name_of_one_that_was_moved_gets_its_disk() {
    for how in RECORDS {
        let cell = Cell::new().await;
        cell.has_a_record_of_its_move(how).await;
        let earlier = read_instance(&cell.store, GUEST).await;
        let who = Writer::controller("test");
        let all = instances(&cell.store);
        all.delete(GUEST, earlier.meta.revision, &who)
            .await
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        let new = create_instance(&cell.store, GUEST, Some(B), Some(B), &[]).await;
        assert_ne!(new.meta.uid, earlier.meta.uid);

        for _ in 0..3 {
            cell.b.1.resync().await;
        }
        assert!(cell.b.0.is_running(GUEST), "{how:?}");
        let guest = read_instance(&cell.store, GUEST).await;
        let said = condition(&guest.status.conditions, ROOT_DISK);
        assert_eq!(said.status, ConditionStatus::True, "{said:?}");
    }
}

/// Making it broke off, and it broke off again. The next pass begins anew, and until one
/// has come to its end the guest counts as one without a disk.
#[tokio::test]
async fn a_disk_that_was_not_finished_is_made_again() {
    let cell = Cell::new().await;
    cell.a.0.fail(Fault::Disk, GUEST, "no space left on device");
    for _ in 0..2 {
        cell.a.1.resync().await;
        let guest = read_instance(&cell.store, GUEST).await;
        let said = condition(&guest.status.conditions, ROOT_DISK);
        assert_eq!(said.status, ConditionStatus::Unknown, "{said:?}");
    }
    cell.a.0.heal(Fault::Disk, GUEST);
    cell.a.1.resync().await;
    assert!(cell.a.0.is_running(GUEST));
    let guest = read_instance(&cell.store, GUEST).await;
    let said = condition(&guest.status.conditions, ROOT_DISK);
    assert_eq!(said.status, ConditionStatus::True, "{said:?}");
}

/// The same on a real directory: what is not whole does not have the name of the disk.
#[tokio::test]
async fn what_is_left_of_an_unfinished_disk_is_not_a_disk() {
    const MIB: usize = 1024 * 1024;
    let dir = tempfile::tempdir().unwrap();
    let layout = Layout {
        run_dir: dir.path().join("run"),
        ..Default::default()
    };
    let disk = layout.disk(GUEST);
    let (image, gone) = (dir.path().join("image"), dir.path().join("gone"));
    std::fs::write(&image, vec![7; MIB]).unwrap();
    let make = |image, gib| create_disk(&layout, GUEST, gib, Some(image), ImageFormat::Raw);

    // The image is not there, and the disk cannot become as large as it has to be.
    let too_large = u64::MAX;
    for (image, gib) in [(&gone, 1), (&image, too_large)] {
        make(image, gib).await.unwrap_err();
        assert_eq!(root_disk_gib(&disk).await.unwrap(), None, "{gib}");
    }
    // The agent was killed while it copied.
    let copied = layout.dir(GUEST).join("root.raw.partial");
    std::fs::write(&copied, vec![9; 2 * MIB]).unwrap();
    assert_eq!(root_disk_gib(&disk).await.unwrap(), None);

    make(&image, 1).await.unwrap();
    assert_eq!(root_disk_gib(&disk).await.unwrap(), Some(1));
    let mut start = vec![0; 2 * MIB];
    std::fs::File::open(&disk)
        .and_then(|mut file| file.read_exact(&mut start))
        .unwrap();
    assert!(start[..MIB].iter().all(|byte| *byte == 7));
    assert!(start[MIB..].iter().all(|byte| *byte == 0));
}

/// The file was removed under it. It is not stopped, and its node says not to do that. So
/// does one that has not seen the disk before, or to which the hypervisor does not answer.
#[tokio::test]
async fn a_guest_that_runs_without_its_disk_runs_on() {
    for (is_noted, answers) in [(true, true), (false, true), (false, false)] {
        let case = format!("noted: {is_noted}, answers: {answers}");
        let cell = Cell::new().await;
        cell.a.1.resync().await;
        cell.a.0.start_detached_elsewhere(GUEST);
        if !is_noted {
            let mut guest = read_instance(&cell.store, GUEST).await;
            guest.status.conditions.retain(|c| c.kind != ROOT_DISK);
            note(&mut guest, Seen::Not);
            let all = instances(&cell.store);
            all.update(&guest, &Writer::agent(A)).await.unwrap();
        }
        if !answers {
            cell.a.0.answers_unclearly(GUEST, true);
        }
        for _ in 0..2 {
            cell.a.1.resync().await;
        }
        assert_eq!(cell.a.0.count(Fault::Disk, GUEST), 1, "{case}");
        assert_eq!(cell.a.0.count(Fault::Stop, GUEST), 0, "{case}");
        let guest = read_instance(&cell.store, GUEST).await;
        let said = condition(&guest.status.conditions, "HostActions");
        assert!(said.message.contains("do not stop"), "{case}: {said:?}");
    }
}
