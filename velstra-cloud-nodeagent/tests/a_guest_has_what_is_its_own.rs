//! A node gives a guest what is its own, whatever the objects it reads say.
//!
//! The API judges what is written. This is the same judgement where it counts:
//! at the disk that is opened, the wire that is made and the disk that is copied.

mod common;

use std::sync::Arc;

use common::*;
use velstra_cloud_model::{
    Writer,
    meta::ConditionStatus,
    resources::{DesiredState, NetworkSpec, NetworkStatus, PortSpec, Resource},
};
use velstra_cloud_nodeagent::{Agent, FakeDatapath, FakeVmm, Fault, OpenDisk, hostfs::slug};
use velstra_cloud_store::{Store, TypedStore};

const NODE: &str = "node-a";
const GUEST: &str = "projects/p1/instances/i1";
const VOLUME: &str = "projects/p1/volumes/a";
const ATTACHMENT: &str = "projects/p1/attachments/a1";
/// Another volume of the project, whose name begins like that of `VOLUME`.
const LONGER: &str = "projects/p1/volumes/a-b";
const THEIRS: &str = "projects/p2/volumes/a";

fn place(volume: &str) -> String {
    format!("/srv/velstra/pool/{}.qcow2", slug(volume))
}

/// How the agent reads the cell. Through the API it is told its share of it, and
/// what it is not told must not change the answer.
#[derive(Clone, Copy)]
enum Way {
    Store,
    Api,
}

macro_rules! both_ways {
    ($($test:ident),* $(,)?) => {$(
        mod $test {
            #[tokio::test]
            async fn from_the_store() {
                super::$test(super::Way::Store).await;
            }

            #[tokio::test]
            async fn through_the_api() {
                super::$test(super::Way::Api).await;
            }
        }
    )*};
}

both_ways!(
    a_volume_is_opened_at_its_own_place_and_at_no_other,
    a_volume_is_opened_for_a_guest_of_its_own_project,
    a_guest_boots_from_its_own_volume_only,
    a_disk_that_is_open_at_another_place_is_left_and_said,
    a_disk_nobody_can_ask_about_is_not_called_right,
    a_guest_that_had_such_a_disk_stays_down_with_its_machine,
    a_disk_at_another_place_goes_when_the_volume_is_detached,
    a_volume_is_not_released_while_the_hypervisor_does_not_answer,
    a_moved_attachment_stays_here_while_the_hypervisor_does_not_answer,
    a_volume_of_a_guest_that_has_failed_is_free,
    a_volume_of_the_same_project_that_nobody_knows_yet_is_not_called_wrong,
    a_port_on_a_network_with_anothers_number_gets_no_wire,
    a_wire_on_a_network_with_anothers_number_is_taken_out,
    a_number_belongs_to_the_older_network_wherever_its_guests_are,
    a_network_nobody_can_read_takes_no_wire_that_is_there,
    a_port_that_names_something_of_another_project_has_no_wire,
    a_guest_is_not_started_with_the_port_of_another_project,
    a_guest_of_another_project_is_not_captured,
);

struct Cell {
    store: Arc<dyn Store>,
    vmm: FakeVmm,
    datapath: FakeDatapath,
    agent: Agent,
}

impl Cell {
    async fn new(way: Way) -> Self {
        let (store, vmm, datapath) = (store(), FakeVmm::new(), FakeDatapath::new());
        create_node(&store, NODE).await;
        let agent = match way {
            Way::Store => node_agent(store.clone(), NODE, &vmm, &datapath),
            Way::Api => {
                let client = api::client(&store, NODE, false).await;
                api::agent(client, NODE, &vmm, &datapath)
            }
        };
        Self {
            store,
            vmm,
            datapath,
            agent,
        }
    }

    /// A guest that runs here, with a volume attached and nothing opened yet.
    async fn with_a_guest(way: Way) -> Self {
        let cell = Self::new(way).await;
        create_instance(&cell.store, GUEST, Some(NODE), Some(NODE), &[]).await;
        cell.settle().await;
        assert!(cell.vmm.is_running(GUEST));
        create_attachment(&cell.store, ATTACHMENT, VOLUME, GUEST, NODE).await;
        cell
    }

    async fn settle(&self) {
        for _ in 0..3 {
            self.agent.resync().await;
        }
    }

    /// As the handbook says: the guest is asked to stop, and then to run again.
    async fn is_settled(&self) {
        for state in [DesiredState::Stopped, DesiredState::Running] {
            edit_instance(&self.store, GUEST, |s| s.desired_state = state).await;
            self.settle().await;
        }
    }

    async fn place_is(&self, at: &str) {
        let mut stored = read_attachment(&self.store, ATTACHMENT).await;
        if stored.spec.at == at {
            return;
        }
        stored.spec.at = at.to_string();
        stored.meta.generation += 1;
        let writer = Writer::controller("test");
        let all = attachments(&self.store);
        all.update(&stored, &writer).await.unwrap();
    }

    /// What is said about the disks of the guest, `None` when nothing is.
    async fn said_of_disks(&self) -> Option<(ConditionStatus, String)> {
        let guest = read_instance(&self.store, GUEST).await;
        let mut said = guest.status.conditions.into_iter();
        said.find(|c| c.kind == "DisksInPlace")
            .map(|c| (c.status, c.message))
    }
}

fn open(volume: Option<&str>, place: String) -> OpenDisk {
    let volume = volume.map(str::to_string);
    OpenDisk { volume, place }
}

async fn a_volume_is_opened_at_its_own_place_and_at_no_other(way: Way) {
    let cell = Cell::with_a_guest(way).await;
    let others = [
        place(LONGER),
        place(THEIRS),
        "/dev/vg0/velstra+projects+p2+volumes+a".to_string(),
        "/dev/vg0/root".to_string(),
        "rbd:volumes/projects~p1~volumes~a-b".to_string(),
        "/var/lib/other.qcow2".to_string(),
    ];
    for other in &others {
        cell.place_is(other).await;
        cell.settle().await;
        assert_eq!(cell.vmm.open_places(GUEST), Vec::<String>::new());
        let said = read_attachment(&cell.store, ATTACHMENT).await.status;
        let why = condition(&said.conditions, "HostActions");
        assert_eq!(why.status, ConditionStatus::False);
        assert!(!said.attached && why.message.contains(VOLUME), "{why:?}");
        assert!(!why.message.contains(other), "{why:?}");
    }
    assert_eq!(cell.vmm.count(Fault::OpenVolume, VOLUME), 0);

    for own in [
        place(VOLUME),
        "/dev/vg0/velstra+projects+p1+volumes+a".to_string(),
        "rbd:volumes/projects~p1~volumes~a".to_string(),
    ] {
        let cell = Cell::with_a_guest(way).await;
        cell.place_is(&own).await;
        cell.settle().await;
        assert_eq!(cell.vmm.open_places(GUEST), [own]);
        assert_eq!(cell.said_of_disks().await, None);
    }
}

/// Each of the three names is right by itself, and they are not of one project.
async fn a_volume_is_opened_for_a_guest_of_its_own_project(way: Way) {
    for (attachment, volume) in [
        ("projects/p1/attachments/a2", THEIRS),
        ("projects/p2/attachments/a2", THEIRS),
        ("projects/p2/attachments/a2", LONGER),
    ] {
        let cell = Cell::with_a_guest(way).await;
        create_attachment(&cell.store, attachment, volume, GUEST, NODE).await;
        cell.settle().await;
        assert_eq!(cell.vmm.open_places(GUEST), [place(VOLUME)], "{attachment}");
        let said = read_attachment(&cell.store, attachment).await.status;
        let why = condition(&said.conditions, "HostActions");
        assert_eq!(why.status, ConditionStatus::False, "{attachment}");
    }
}

async fn a_guest_boots_from_its_own_volume_only(way: Way) {
    for (at, is_its_own) in [
        (place(VOLUME), true),
        ("rbd:volumes/projects~p1~volumes~a".into(), true),
        (place(LONGER), false),
        (place(THEIRS), false),
        ("rbd:volumes/projects~p1~volumes~a-b".into(), false),
        ("/dev/vg0/root".into(), false),
    ] {
        let cell = Cell::new(way).await;
        create_instance(&cell.store, GUEST, Some(NODE), Some(NODE), &[]).await;
        edit_instance(&cell.store, GUEST, |s| s.boot_volume = VOLUME.into()).await;
        create_attachment(&cell.store, ATTACHMENT, VOLUME, GUEST, NODE).await;
        cell.place_is(&at).await;
        cell.settle().await;
        let guest = read_instance(&cell.store, GUEST).await;
        let why = condition(&guest.status.conditions, "HostActions");
        assert_eq!(cell.vmm.is_running(GUEST), is_its_own, "{at}: {why:?}");
        if !is_its_own {
            assert!(why.message.contains(VOLUME), "{why:?}");
        }
    }
}

/// It is left open, and everybody who can do something about it is told: the
/// owner on the guest and the attachment, the operator on the node.
async fn a_disk_that_is_open_at_another_place_is_left_and_said(way: Way) {
    // One hypervisor says which volume a disk was opened as, the other does not.
    for opened_as in [Some(VOLUME), None] {
        let cell = Cell::with_a_guest(way).await;
        cell.vmm.has_open(GUEST, open(opened_as, place(THEIRS)));
        cell.settle().await;

        assert_eq!(cell.vmm.open_places(GUEST), [place(THEIRS)]);
        assert_eq!(cell.vmm.count(Fault::OpenVolume, VOLUME), 0);
        assert_eq!(cell.vmm.count(Fault::CloseVolume, VOLUME), 0);
        assert!(cell.vmm.is_running(GUEST));
        let (status, message) = cell.said_of_disks().await.expect("the guest says nothing");
        assert_eq!(status, ConditionStatus::False);
        assert!(message.contains(VOLUME), "{message}");
        assert!(
            !message.contains("p2") && !message.contains("/srv"),
            "{message}"
        );
        let attachment = read_attachment(&cell.store, ATTACHMENT).await;
        let ready = condition(&attachment.status.conditions, "Ready");
        assert_eq!(ready.reason, "WrongPlace", "{ready:?}");
        let node = read_node(&cell.store, NODE).await;
        let said = condition(&node.status.conditions, "DisksInPlace");
        assert_eq!(said.status, ConditionStatus::False);
        for part in [GUEST, VOLUME, &place(THEIRS)] {
            assert!(said.message.contains(part), "{said:?}");
        }

        // It goes down by itself, and is not started without what it wrote there.
        cell.vmm.vanish(GUEST);
        cell.settle().await;
        assert!(!cell.vmm.is_running(GUEST));
        let (status, message) = cell.said_of_disks().await.unwrap();
        assert_eq!(status, ConditionStatus::False);
        assert!(message.contains("desiredState to Stopped"), "{message}");
        assert!(!message.contains("/srv"), "{message}");
        let guest = read_instance(&cell.store, GUEST).await;
        let why = condition(&guest.status.conditions, "HostActions");
        assert_eq!(why.status, ConditionStatus::False, "{why:?}");
        let node = read_node(&cell.store, NODE).await;
        let said = condition(&node.status.conditions, "DisksInPlace");
        assert_eq!(said.status, ConditionStatus::False);
        for part in [GUEST, VOLUME, &place(THEIRS)] {
            assert!(said.message.contains(part), "{said:?}");
        }

        // Somebody has settled it. It has its own disk now, and that is said too.
        cell.is_settled().await;
        assert!(cell.vmm.is_running(GUEST));
        assert_eq!(
            cell.said_of_disks().await.map(|(status, _)| status),
            Some(ConditionStatus::True)
        );
        let node = read_node(&cell.store, NODE).await;
        let said = condition(&node.status.conditions, "DisksInPlace");
        assert_eq!(said.status, ConditionStatus::True);
    }
}

/// A hypervisor that does not answer says nothing about the disks of its guest, and
/// that is not the same as having none.
async fn a_disk_nobody_can_ask_about_is_not_called_right(way: Way) {
    let cell = Cell::with_a_guest(way).await;
    cell.vmm.has_open(GUEST, open(Some(VOLUME), place(THEIRS)));
    cell.settle().await;
    let on_the_node = async || {
        let node = read_node(&cell.store, NODE).await;
        condition(&node.status.conditions, "DisksInPlace").status
    };
    assert_eq!(on_the_node().await, ConditionStatus::False);

    cell.vmm.does_not_say_its_disks(GUEST, true);
    cell.settle().await;
    assert_eq!(on_the_node().await, ConditionStatus::False);
    let on_the_guest = cell.said_of_disks().await.map(|(status, _)| status);
    assert_eq!(on_the_guest, Some(ConditionStatus::False));

    cell.vmm.does_not_say_its_disks(GUEST, false);
    cell.vmm.vanish(GUEST);
    cell.settle().await;
    assert_eq!(on_the_node().await, ConditionStatus::False);
    cell.is_settled().await;
    assert_eq!(on_the_node().await, ConditionStatus::True);
}

/// An agent that starts after the machine did knows of it only what the cell says. The
/// guest waits, one that is to start after it does not, and a delete is not held up.
async fn a_guest_that_had_such_a_disk_stays_down_with_its_machine(way: Way) {
    const LATER: &str = "projects/p1/instances/i2";
    let cell = Cell::with_a_guest(way).await;
    edit_instance(&cell.store, GUEST, |s| s.start_order = 1).await;
    let wrong = [
        (VOLUME, place(THEIRS)),
        ("projects/p1/volumes/b", place(LONGER)),
    ];
    for (volume, at) in &wrong {
        cell.vmm.has_open(GUEST, open(Some(volume), at.clone()));
    }
    cell.settle().await;
    create_instance(&cell.store, LATER, Some(NODE), Some(NODE), &[]).await;
    edit_instance(&cell.store, LATER, |s| s.start_order = 2).await;
    cell.vmm.vanish(GUEST);

    let next = node_agent(cell.store.clone(), NODE, &cell.vmm, &cell.datapath);
    for _ in 0..3 {
        next.resync().await;
    }
    assert!(!cell.vmm.is_running(GUEST));
    assert!(cell.vmm.is_running(LATER));
    let node = read_node(&cell.store, NODE).await;
    let said = condition(&node.status.conditions, "DisksInPlace");
    for (volume, at) in &wrong {
        assert!(said.message.contains(volume), "{said:?}");
        assert!(said.message.contains(at), "{said:?}");
    }
    let (_, message) = cell.said_of_disks().await.unwrap();
    assert!(message.contains("Ask the operator"), "{message}");

    request_delete_instance(&cell.store, GUEST).await;
    for _ in 0..3 {
        next.resync().await;
    }
    let guest = read_instance(&cell.store, GUEST).await;
    let said = condition(&guest.status.conditions, "Released");
    assert_eq!(said.status, ConditionStatus::True, "{said:?}");
}

async fn a_disk_at_another_place_goes_when_the_volume_is_detached(way: Way) {
    let cell = Cell::with_a_guest(way).await;
    cell.vmm.has_open(GUEST, open(Some(VOLUME), place(LONGER)));
    cell.settle().await;
    assert_eq!(cell.vmm.open_places(GUEST), [place(LONGER)]);
    request_delete_attachment(&cell.store, ATTACHMENT).await;
    cell.settle().await;
    assert_eq!(cell.vmm.open_places(GUEST), Vec::<String>::new());
}

/// A volume is let go of when the hypervisor says that the guest has it no longer. No
/// answer means not yet, and nobody else gets the volume meanwhile.
async fn a_volume_is_not_released_while_the_hypervisor_does_not_answer(way: Way) {
    let cell = Cell::with_a_guest(way).await;
    cell.place_is(&place(VOLUME)).await;
    cell.settle().await;
    assert!(
        read_attachment(&cell.store, ATTACHMENT)
            .await
            .status
            .attached
    );

    cell.vmm.does_not_say_its_disks(GUEST, true);
    request_delete_attachment(&cell.store, ATTACHMENT).await;
    cell.settle().await;
    let stored = read_attachment(&cell.store, ATTACHMENT).await;
    let released = condition(&stored.status.conditions, "Released");
    assert_ne!(released.status, ConditionStatus::True, "{released:?}");
    assert!(stored.status.attached, "nobody said that it is closed");
    let said = condition(&stored.status.conditions, "HostActions");
    assert!(said.message.contains("does not answer"), "{said:?}");

    cell.vmm.does_not_say_its_disks(GUEST, false);
    cell.settle().await;
    let stored = read_attachment(&cell.store, ATTACHMENT).await;
    assert!(!stored.status.attached);
    let released = condition(&stored.status.conditions, "Released");
    assert_eq!(released.status, ConditionStatus::True, "{released:?}");
}

/// A guest whose hypervisor has ended has nothing open, however long it stays failed.
async fn a_volume_of_a_guest_that_has_failed_is_free(way: Way) {
    let cell = Cell::with_a_guest(way).await;
    cell.place_is(&place(VOLUME)).await;
    cell.settle().await;
    let stored = read_attachment(&cell.store, ATTACHMENT).await;
    assert!(stored.status.attached);

    cell.vmm.fail(Fault::Start, GUEST, "it ends at once");
    cell.vmm.crash(GUEST);
    request_delete_attachment(&cell.store, ATTACHMENT).await;
    cell.settle().await;
    assert!(!cell.vmm.is_running(GUEST));
    let stored = read_attachment(&cell.store, ATTACHMENT).await;
    let released = condition(&stored.status.conditions, "Released");
    assert_eq!(released.status, ConditionStatus::True, "{released:?}");
}

/// Without an answer it stays also when the attachment has become another node's.
async fn a_moved_attachment_stays_here_while_the_hypervisor_does_not_answer(way: Way) {
    let cell = Cell::with_a_guest(way).await;
    cell.place_is(&place(VOLUME)).await;
    cell.settle().await;
    let mut stored = read_attachment(&cell.store, ATTACHMENT).await;
    assert_eq!(stored.status.node.as_deref(), Some(NODE));

    cell.vmm.does_not_say_its_disks(GUEST, true);
    stored.spec.node = "node-b".into();
    stored.meta.generation += 1;
    let writer = Writer::controller("test");
    attachments(&cell.store)
        .update(&stored, &writer)
        .await
        .unwrap();
    cell.settle().await;
    let stored = read_attachment(&cell.store, ATTACHMENT).await;
    assert_eq!(stored.status.node.as_deref(), Some(NODE));

    cell.vmm.does_not_say_its_disks(GUEST, false);
    cell.settle().await;
    let stored = read_attachment(&cell.store, ATTACHMENT).await;
    assert_eq!(stored.status.node, None);
}

/// A guest that has just arrived has its disks before the attachments are this
/// node's.
async fn a_volume_of_the_same_project_that_nobody_knows_yet_is_not_called_wrong(way: Way) {
    let cell = Cell::with_a_guest(way).await;
    cell.vmm.has_open(GUEST, open(None, place(LONGER)));
    cell.settle().await;
    assert_eq!(cell.said_of_disks().await, None);
}

async fn a_network(store: &Arc<dyn Store>, name: &str, since: u64, uid: &str) {
    let spec = NetworkSpec {
        vni: 5001,
        mtu: 1450,
        ..Default::default()
    };
    let mut network = Resource::new(meta(name), spec, NetworkStatus::default());
    network.meta.created_at = velstra_cloud_model::meta::Timestamp(since);
    network.meta.uid = uid.into();
    let networks: TypedStore<NetworkSpec, NetworkStatus> =
        TypedStore::new(store.clone(), CELL, "networks");
    let writer = Writer::controller("test");
    networks.create(&network, &writer).await.unwrap();
}

/// A change to a port, like one that is there from somewhere else.
async fn change_port(cell: &Cell, name: &str, change: impl FnOnce(&mut PortSpec)) {
    let mut port = read_port(&cell.store, name).await;
    change(&mut port.spec);
    port.meta.generation += 1;
    let writer = Writer::controller("test");
    ports(&cell.store).update(&port, &writer).await.unwrap();
}

async fn a_guest_on(cell: &Cell, project: &str, network: &str) -> (String, String) {
    let port = format!("projects/{project}/ports/on-it");
    let guest = format!("projects/{project}/instances/on-it");
    create_port(&cell.store, &port, "10.0.0.9", NODE).await;
    change_port(cell, &port, |spec| spec.network = network.into()).await;
    create_instance(&cell.store, &guest, Some(NODE), Some(NODE), &[&port]).await;
    (guest, port)
}

const FIRST: &str = "projects/p2/networks/z";
const SECOND: &str = "projects/p1/networks/a";

async fn a_port_on_a_network_with_anothers_number_gets_no_wire(way: Way) {
    // Made one after the other, and in the same millisecond.
    for (first, second) in [((1, "9"), (2, "1")), ((7, "1"), (7, "9"))] {
        let cell = Cell::new(way).await;
        a_network(&cell.store, SECOND, second.0, second.1).await;
        a_network(&cell.store, FIRST, first.0, first.1).await;
        let (theirs, their_port) = a_guest_on(&cell, "p2", FIRST).await;
        let (ours, our_port) = a_guest_on(&cell, "p1", SECOND).await;
        cell.settle().await;

        assert!(cell.vmm.is_running(&theirs) && cell.datapath.is_programmed(&their_port));
        assert!(!cell.vmm.is_running(&ours) && !cell.datapath.is_programmed(&our_port));
        let guest = read_instance(&cell.store, &ours).await;
        let why = condition(&guest.status.conditions, "HostActions");
        assert!(
            why.message.contains(SECOND) && !why.message.contains(FIRST),
            "{why:?}"
        );
        let port = read_port(&cell.store, &our_port).await;
        let ready = condition(&port.status.conditions, "Ready");
        assert_eq!(ready.reason, "NumberTaken", "{ready:?}");
        assert!(!ready.message.contains(FIRST), "{ready:?}");
    }
}

/// The wire was there before the other network was known.
async fn a_wire_on_a_network_with_anothers_number_is_taken_out(way: Way) {
    let cell = Cell::new(way).await;
    a_network(&cell.store, SECOND, 2, "2").await;
    let (ours, our_port) = a_guest_on(&cell, "p1", SECOND).await;
    cell.settle().await;
    assert!(cell.vmm.is_running(&ours) && cell.datapath.is_programmed(&our_port));

    a_network(&cell.store, FIRST, 1, "1").await;
    let (theirs, their_port) = a_guest_on(&cell, "p2", FIRST).await;
    cell.settle().await;
    assert!(cell.vmm.is_running(&theirs) && cell.datapath.is_programmed(&their_port));
    assert!(!cell.datapath.is_programmed(&our_port));
    assert!(cell.vmm.is_running(&ours), "the guest itself goes on");
    let port = read_port(&cell.store, &our_port).await;
    assert!(!port.status.programmed);
    let ready = condition(&port.status.conditions, "Ready");
    assert_eq!(ready.reason, "NumberTaken", "{ready:?}");
}

/// None of its guests is on this node, and it may have none at all.
async fn a_number_belongs_to_the_older_network_wherever_its_guests_are(way: Way) {
    for is_there_before in [true, false] {
        let cell = Cell::new(way).await;
        a_network(&cell.store, SECOND, 2, "2").await;
        let (_, port) = a_guest_on(&cell, "p1", SECOND).await;
        if is_there_before {
            cell.settle().await;
            assert!(cell.datapath.is_programmed(&port));
        }
        a_network(&cell.store, FIRST, 1, "1").await;
        cell.settle().await;
        assert!(!cell.datapath.is_programmed(&port));
        let stored = read_port(&cell.store, &port).await;
        let ready = condition(&stored.status.conditions, "Ready");
        assert_eq!(ready.reason, "NumberTaken", "{ready:?}");
        assert!(!ready.message.contains(FIRST), "{ready:?}");

        let key = velstra_cloud_store::key_for(CELL, "networks", FIRST);
        let any = velstra_cloud_store::Expect::Any;
        cell.store.delete(&key, any).await.unwrap();
        cell.settle().await;
        assert!(cell.datapath.is_programmed(&port), "the number is its own");
    }
}

/// It says the number and nothing else of the network, so nothing is made from it.
#[tokio::test]
async fn a_network_that_is_told_in_short_carries_no_wire() {
    let cell = Cell::new(Way::Store).await;
    let short = |name: &str| {
        let mut network = Resource::new(
            meta(name),
            NetworkSpec {
                vni: 5001,
                ..Default::default()
            },
            NetworkStatus::default(),
        );
        network.meta.generation = 0;
        serde_json::to_vec(&network).unwrap()
    };
    let key = velstra_cloud_store::key_for(CELL, "networks", SECOND);
    let absent = velstra_cloud_store::Expect::Absent;
    cell.store.put(&key, short(SECOND), absent).await.unwrap();
    let (guest, port) = a_guest_on(&cell, "p1", SECOND).await;
    cell.settle().await;
    assert!(!cell.vmm.is_running(&guest) && !cell.datapath.is_programmed(&port));
}

/// It may be the older one or not. No wire is made on its word, and none is taken
/// out; what may talk to the guest is still kept up to date.
async fn a_network_nobody_can_read_takes_no_wire_that_is_there(way: Way) {
    let cell = Cell::new(way).await;
    a_network(&cell.store, SECOND, 2, "2").await;
    let (ours, our_port) = a_guest_on(&cell, "p1", SECOND).await;
    cell.settle().await;
    assert!(cell.datapath.is_programmed(&our_port));

    let odd = serde_json::json!({ "spec": { "vni": 5001 } });
    let key = velstra_cloud_store::key_for(CELL, "networks", FIRST);
    let bytes = serde_json::to_vec(&odd).unwrap();
    let absent = velstra_cloud_store::Expect::Absent;
    cell.store.put(&key, bytes, absent).await.unwrap();
    const LATE: &str = "projects/p1/ports/late";
    create_port(&cell.store, LATE, "10.0.0.10", NODE).await;
    change_port(&cell, LATE, |spec| spec.network = SECOND.into()).await;
    let late = "projects/p1/instances/late";
    create_instance(&cell.store, late, Some(NODE), Some(NODE), &[LATE]).await;
    cell.settle().await;

    assert!(cell.vmm.is_running(&ours) && cell.datapath.is_programmed(&our_port));
    let port = read_port(&cell.store, &our_port).await;
    let ready = condition(&port.status.conditions, "Ready");
    assert_eq!(ready.status, ConditionStatus::True, "{ready:?}");
    assert!(!cell.vmm.is_running(late) && !cell.datapath.is_programmed(LATE));
    let port = read_port(&cell.store, LATE).await;
    let ready = condition(&port.status.conditions, "Ready");
    assert_eq!(ready.reason, "NumberTaken", "{ready:?}");
}

/// Whichever of the three it is, and whether the wire is there already or not.
async fn a_port_that_names_something_of_another_project_has_no_wire(way: Way) {
    let changes: [fn(&mut PortSpec); 3] = [
        |spec| spec.network = FIRST.into(),
        |spec| spec.subnet = "projects/p2/subnets/s".into(),
        |spec| spec.security_groups = vec!["projects/p2/security-groups/g".into()],
    ];
    for change in changes {
        for is_there_before in [true, false] {
            let cell = Cell::new(way).await;
            a_network(&cell.store, SECOND, 1, "1").await;
            let (ours, our_port) = a_guest_on(&cell, "p1", SECOND).await;
            if is_there_before {
                cell.settle().await;
                assert!(cell.datapath.is_programmed(&our_port));
            }
            change_port(&cell, &our_port, change).await;
            cell.settle().await;
            assert!(!cell.datapath.is_programmed(&our_port));
            assert_eq!(cell.vmm.is_running(&ours), is_there_before);
            let port = read_port(&cell.store, &our_port).await;
            let ready = condition(&port.status.conditions, "Ready");
            assert_eq!(ready.reason, "NotOfThisProject", "{ready:?}");
        }
    }
}

async fn a_guest_is_not_started_with_the_port_of_another_project(way: Way) {
    let cell = Cell::new(way).await;
    a_network(&cell.store, FIRST, 1, "1").await;
    let (_, their_port) = a_guest_on(&cell, "p2", FIRST).await;
    create_instance(&cell.store, GUEST, Some(NODE), Some(NODE), &[&their_port]).await;
    cell.settle().await;
    assert!(!cell.vmm.is_running(GUEST));
    let guest = read_instance(&cell.store, GUEST).await;
    let why = condition(&guest.status.conditions, "HostActions");
    assert!(why.message.contains(&their_port), "{why:?}");
}

async fn a_guest_of_another_project_is_not_captured(way: Way) {
    const THEIR_GUEST: &str = "projects/p2/instances/i1";
    let cell = Cell::new(way).await;
    let dir = tempfile::tempdir().unwrap();
    let disk = dir.path().join("root.raw");
    std::fs::write(&disk, b"a disk").unwrap();
    for guest in [GUEST, THEIR_GUEST] {
        create_instance(&cell.store, guest, Some(NODE), Some(NODE), &[]).await;
        cell.vmm.with_disk_file(guest, disk.clone());
        stop_instance(&cell.store, guest).await;
    }
    let archive = dir.path().join("archive");
    std::fs::create_dir(&archive).unwrap();
    create_target(&cell.store, "archive", archive.to_str().unwrap()).await;
    create_capture(&cell.store, "theirs", THEIR_GUEST, NODE).await;
    cell.settle().await;

    let refused = read_capture(&cell.store, "theirs").await.status;
    assert_eq!(refused.digest, None);
    assert_eq!(condition(&refused.conditions, "Ready").reason, "Refused");
    assert_eq!(std::fs::read_dir(&archive).unwrap().count(), 0);

    create_capture(&cell.store, "ours", GUEST, NODE).await;
    cell.settle().await;
    let done = read_capture(&cell.store, "ours").await.status;
    assert!(done.digest.is_some(), "{done:?}");
}
