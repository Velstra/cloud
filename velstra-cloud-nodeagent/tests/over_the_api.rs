//! An agent that is told its share of the cell does what one does that reads all
//! of it.
//!
//! The same scene twice, over HTTP from the real API with the node's own token and
//! straight from the store: a guest with rules, behind a balancer, with a public
//! address, and beside it a node and a project that are none of its business.

mod common;

use std::time::Duration;

use common::{scene::*, *};
use velstra_cloud_model::{
    access::Writer,
    ha,
    migration::{MigrationMode, MigrationStatus},
    pci::{DeviceClassSpec, PciDevice},
    resources::{DeviceClass, DeviceClassStatus, InstanceState},
};
use velstra_cloud_nodeagent::{Agent, FakeDatapath, FakeVmm, Fault, cell::CellReader};
use velstra_cloud_store::TypedStore;

const ELSEWHERE: &str = "node-b";

/// The scene, with another node and what it has.
async fn cell_with_others() -> Cell {
    let cell = Cell::new().await;
    create_node(&cell.store, ELSEWHERE).await;
    let (guest, port) = ("projects/p2/instances/else", "projects/p2/ports/else");
    let group = "projects/p2/security-groups/else";
    create_security_group(&cell.store, group, vec![]).await;
    create_port_in_groups(&cell.store, port, "10.0.0.9/24", ELSEWHERE, &[group]).await;
    create_instance(
        &cell.store,
        guest,
        Some(ELSEWHERE),
        Some(ELSEWHERE),
        &[port],
    )
    .await;
    cell
}

#[tokio::test]
async fn a_node_that_is_told_its_share_does_what_one_does_that_reads_everything() {
    let mut did = Vec::new();
    for (name, over_the_api) in [
        ("direct", None),
        ("told", Some(false)),
        ("copies", Some(true)),
    ] {
        let cell = cell_with_others().await;
        let machine = Machine::new(&format!("share-{name}"));
        let agent = match over_the_api {
            None => cell.agent(),
            Some(has_copies) => {
                let client = api::client(&cell.store, NODE, has_copies).await;
                api::agent(client, NODE, &cell.vmm, &cell.datapath)
            }
        };
        let agent = agent.with_first_hop(machine.first_hop());
        agent.resync().await;
        cell.add_second_guest().await;
        // The copy in memory is an event behind.
        tokio::time::sleep(Duration::from_millis(300)).await;
        machine.done();
        for _ in 0..3 {
            agent.resync().await;
        }
        assert!(
            cell.vmm.is_running(GUEST) && cell.vmm.is_running(OTHER),
            "{name}"
        );
        let node = read_node(&cell.store, NODE).await;
        assert!(node.status.last_heartbeat.0 > 0, "{name} did not report");
        did.push((name, cell.seen(&agent), machine.done()));
    }
    let (_, seen, done) = &did[0];
    assert!(done.contains("443") && done.contains("203.0.113.7"));
    for (name, also_seen, also_done) in &did[1..] {
        assert_eq!(also_seen, seen, "{name}");
        let lines = |text: &str| -> Vec<String> { text.lines().map(String::from).collect() };
        let (also_done, done) = (lines(also_done), lines(done));
        for (n, line) in done.iter().enumerate() {
            assert_eq!(also_done.get(n), Some(line), "{name}, line {n}");
        }
        assert_eq!(also_done.len(), done.len(), "{name}");
    }
}

/// The guest is another node's by now, and this one was not there when it left.
#[tokio::test]
async fn a_guest_that_went_elsewhere_is_told_from_one_that_is_gone() {
    let cell = cell_with_others().await;
    let client = api::client(&cell.store, NODE, false).await;
    let theirs = client.instance("projects/p2/instances/else").await.unwrap();
    let theirs = theirs.expect("it is there");
    assert_eq!(theirs.status.node.as_deref(), Some(ELSEWHERE));
    assert!(theirs.spec.ports.is_empty() && theirs.spec.user_data.is_none());
    let port = client.port("projects/p2/ports/else").await.unwrap();
    assert_eq!(port.expect("it is there").spec.address, None);
    let gone = client.instance("projects/p2/instances/gone").await.unwrap();
    assert!(gone.is_none());
}

const VOLUME: &str = "projects/p1/volumes/data";
const ATTACHMENT: &str = "projects/p1/attachments/running-data";

/// What the controllers write when `NODE` is lost and its guest recovered.
async fn recovered_elsewhere(cell: &Cell) {
    let test = Writer::controller("test");
    let mut guest = read_instance(&cell.store, GUEST).await;
    guest.spec.node = Some(ELSEWHERE.into());
    guest.meta.generation += 1;
    ha::mark_fenced_from(&mut guest.meta.labels, NODE);
    instances(&cell.store).update(&guest, &test).await.unwrap();
}

/// The same for its port and its disk, once the guest is the other node's.
async fn port_and_disk_follow(cell: &Cell) {
    let test = Writer::controller("test");
    let mut port = read_port(&cell.store, PORT).await;
    assert_eq!(port.status.node.as_deref(), Some(NODE));
    port.spec.node = Some(ELSEWHERE.into());
    port.meta.generation += 1;
    ports(&cell.store).update(&port, &test).await.unwrap();
    let mut disk = read_attachment(&cell.store, ATTACHMENT).await;
    disk.spec.node = ELSEWHERE.into();
    disk.meta.generation += 1;
    ha::mark_fenced_from(&mut disk.meta.labels, NODE);
    attachments(&cell.store).update(&disk, &test).await.unwrap();
}

/// A node that was fenced and still runs the guest is told enough to end it: also
/// when the guest is another one's by now, and only little is said of it.
#[tokio::test]
async fn a_node_that_was_fenced_is_told_that_its_guest_was_given_away() {
    for has_copies in [false, true] {
        for claimed in [false, true] {
            let what = format!("copies: {has_copies}, claimed: {claimed}");
            let cell = cell_with_others().await;
            cell.add_second_guest().await;
            let earlier = cell.agent();
            for _ in 0..3 {
                earlier.resync().await;
            }
            assert!(cell.vmm.is_running(GUEST) && cell.vmm.is_running(OTHER));
            recovered_elsewhere(&cell).await;
            if claimed {
                let mut held = read_instance(&cell.store, GUEST).await;
                held.status.node = Some(ELSEWHERE.into());
                let there = Writer::agent(ELSEWHERE);
                instances(&cell.store).update(&held, &there).await.unwrap();
            }

            let starts = cell.vmm.count(Fault::Start, GUEST);
            let client = api::client(&cell.store, NODE, has_copies).await;
            let agent = api::agent(client, NODE, &cell.vmm, &cell.datapath);
            for _ in 0..3 {
                agent.resync().await;
            }
            assert!(!cell.vmm.is_running(GUEST), "two copies; {what}");
            assert_eq!(cell.vmm.count(Fault::Start, GUEST), starts, "{what}");
            assert!(cell.vmm.is_running(OTHER), "{what}");
        }
    }
}

/// And the node it was given to is told enough to start it, with its port and its
/// disk, although both still name the lost node as the one that has them.
#[tokio::test]
async fn a_node_is_told_what_it_needs_to_recover_a_guest() {
    for has_copies in [false, true] {
        let cell = cell_with_others().await;
        create_attachment(&cell.store, ATTACHMENT, VOLUME, GUEST, NODE).await;
        let earlier = cell.agent();
        for _ in 0..4 {
            earlier.resync().await;
        }
        let disk = read_attachment(&cell.store, ATTACHMENT).await;
        assert_eq!(disk.status.node.as_deref(), Some(NODE));
        assert!(disk.status.attached);

        recovered_elsewhere(&cell).await;
        let (vmm, datapath) = (FakeVmm::new(), FakeDatapath::new());
        let client = api::client(&cell.store, ELSEWHERE, has_copies).await;
        let agent = api::agent(client, ELSEWHERE, &vmm, &datapath);
        for _ in 0..3 {
            agent.resync().await;
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let guest = read_instance(&cell.store, GUEST).await;
        assert_eq!(guest.status.node.as_deref(), Some(ELSEWHERE));
        port_and_disk_follow(&cell).await;
        for _ in 0..4 {
            tokio::time::sleep(Duration::from_millis(100)).await;
            agent.resync().await;
        }

        let guest = read_instance(&cell.store, GUEST).await;
        let said = &guest.status;
        assert_eq!(said.state, InstanceState::Running, "{has_copies}: {said:?}");
        assert!(vmm.is_running(GUEST) && datapath.is_programmed(PORT));
        let disk = read_attachment(&cell.store, ATTACHMENT).await;
        assert_eq!(disk.status.node.as_deref(), Some(ELSEWHERE));
        assert!(disk.status.attached, "{:?}", disk.status);
        assert_eq!(vmm.open_places(GUEST).len(), 1);
    }
}

/// What is attached to a guest on its way here is still the other node's, and may
/// have any name. Its receiver is told, and of no other guest's. The node's own
/// list stays as it is.
#[tokio::test]
async fn a_receiver_is_told_what_is_attached_to_the_guest_that_arrives() {
    let cell = Cell::new().await;
    create_node(&cell.store, ELSEWHERE).await;
    let [i1, i2] = ["i1", "i2"].map(|id| format!("projects/p2/instances/{id}"));
    for guest in [&i1, &i2] {
        create_instance(&cell.store, guest, Some(ELSEWHERE), Some(ELSEWHERE), &[]).await;
        let id = guest.rsplit('/').next().unwrap();
        let name = format!("projects/p2/attachments/by-hand-{id}");
        let volume = format!("projects/p2/volumes/{id}");
        create_attachment(&cell.store, &name, &volume, guest, ELSEWHERE).await;
    }
    let client = api::client(&cell.store, NODE, false).await;
    let own = client.attachments().await.unwrap().items;
    assert!(client.attachments_of(&i1).await.unwrap().is_empty());

    let (name, live) = ("projects/p2/migrations/m1", MigrationMode::Live);
    let begun = MigrationStatus::default();
    create_migration(&cell.store, name, &i1, ELSEWHERE, NODE, live, begun).await;
    let told = client.attachments_of(&i1).await.unwrap();
    let names: Vec<String> = told.iter().map(|a| a.meta.name.to_string()).collect();
    assert_eq!(names, ["projects/p2/attachments/by-hand-i1"]);
    assert!(client.attachments_of(&i2).await.unwrap().is_empty());
    assert_eq!(client.attachments().await.unwrap().items, own);
}

const CLASS: &str = "device-classes/gpu";
const ADDRESS: &str = "0000:41:00.0";

/// The guest wants a device of a class, and this machine has these.
async fn cell_with_devices(addresses: &[&str]) -> Cell {
    let mut cell = cell_with_others().await;
    let device = |(group, address): (usize, &&str)| PciDevice {
        address: address.to_string(),
        vendor_device: "10de:20b0".into(),
        iommu_group: Some(group as u32),
        ..Default::default()
    };
    let devices = addresses.iter().enumerate().map(device).collect();
    cell.vmm = FakeVmm::new().with_pci_devices(devices);
    edit_instance(&cell.store, GUEST, |spec| {
        spec.devices = vec!["gpu".into()];
    })
    .await;
    cell
}

async fn create_class(cell: &Cell) {
    let classes: TypedStore<DeviceClassSpec, DeviceClassStatus> =
        TypedStore::new(cell.store.clone(), CELL, "device-classes");
    let spec = DeviceClassSpec {
        matches: vec!["10de:20b0".into()],
        ..Default::default()
    };
    let class = DeviceClass::new(meta(CLASS), spec, DeviceClassStatus::default());
    classes
        .create(&class, &Writer::controller("test"))
        .await
        .unwrap();
}

/// An agent on this node that reads the store, and one that asks the API.
async fn both_agents(cell: &Cell) -> [(&'static str, Agent); 2] {
    let client = api::client(&cell.store, NODE, false).await;
    let told = api::agent(client, NODE, &cell.vmm, &cell.datapath);
    [("direct", cell.agent()), ("told", told)]
}

async fn why_it_does_not_run(cell: &Cell) -> String {
    let guest = read_instance(&cell.store, GUEST).await;
    condition(&guest.status.conditions, "HostActions")
        .message
        .clone()
}

#[tokio::test]
async fn a_guest_gets_the_device_of_the_class_it_asks_for() {
    for which in 0..2 {
        let cell = cell_with_devices(&[ADDRESS]).await;
        create_class(&cell).await;
        let (name, agent) = &both_agents(&cell).await[which];
        for _ in 0..3 {
            agent.resync().await;
        }
        assert!(cell.vmm.is_running(GUEST), "{name}");
        let guest = read_instance(&cell.store, GUEST).await;
        assert_eq!(guest.status.devices, [ADDRESS], "{name}");
    }
}

/// Both start in the same pass, before either has said what it holds.
#[tokio::test]
async fn two_guests_that_start_at_once_get_a_device_each() {
    let cell = cell_with_devices(&[ADDRESS, "0000:81:00.0"]).await;
    create_class(&cell).await;
    cell.add_second_guest().await;
    edit_instance(&cell.store, OTHER, |spec| {
        spec.devices = vec!["gpu".into()];
    })
    .await;
    let agent = cell.agent();
    let first = agent.resync().await;
    assert_eq!(first.failures, 0, "{first:?}");
    agent.resync().await;
    let mut held = Vec::new();
    for guest in [GUEST, OTHER] {
        assert!(cell.vmm.is_running(guest), "{guest}");
        held.extend(read_instance(&cell.store, guest).await.status.devices);
    }
    held.sort();
    assert_eq!(held, [ADDRESS, "0000:81:00.0"]);
}

/// That there is no such class is said when it was looked for, and only then.
#[tokio::test]
async fn a_class_that_cannot_be_read_is_not_a_class_that_is_missing() {
    for which in 0..2 {
        let cell = cell_with_devices(&[ADDRESS]).await;
        let (name, agent) = &both_agents(&cell).await[which];
        agent.resync().await;
        let said = why_it_does_not_run(&cell).await;
        assert!(
            said.contains("there is no device class gpu"),
            "{name}: {said}"
        );

        create_class(&cell).await;
        let whole = cell.garble("device-classes", CLASS).await;
        agent.resync().await;
        let said = why_it_does_not_run(&cell).await;
        assert!(said.contains("could not read"), "{name}: {said}");
        assert!(!cell.vmm.is_running(GUEST), "{name}");

        cell.overwrite("device-classes", CLASS, whole).await;
        agent.resync().await;
        assert!(cell.vmm.is_running(GUEST), "{name}");
    }
}

/// A name goes into the path of a request, and most come out of a spec.
#[tokio::test]
async fn what_is_no_name_is_not_asked_for() {
    let cell = Cell::new().await;
    let client = api::client(&cell.store, NODE, false).await;
    for name in ["projects/p1/instances/..", "instances", "", "nodes/a?x=1"] {
        let answer = client.instance(name).await.map_err(|e| e.to_string());
        let why = answer.expect_err(name);
        assert!(!why.contains("/api/v1"), "it was asked for: {why}");
        assert!(client.port(name).await.is_err(), "{name}");
    }
    for id in ["..", "a/instances/b", "node-b?x=1"] {
        assert!(client.node(id).await.is_err(), "{id}");
    }
    assert!(client.node(NODE).await.unwrap().is_some());
}
