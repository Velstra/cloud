//! Guests that ask for a PCI device of the machine they run on.
//!
//! A device is one guest's from the moment it is given until its hypervisor has ended.
//! Whether the hypervisor says so late, or not at all, makes no difference.

mod common;

use common::{scene::*, *};
use velstra_cloud_model::{
    access::Writer,
    pci::{DeviceClassSpec, DeviceUse, PciDevice},
    resources::{DesiredState, DeviceClass, DeviceClassStatus},
};
use velstra_cloud_nodeagent::{Agent, DevicesShown, FakeVmm, Fault, Vmm};
use velstra_cloud_store::TypedStore;

const CLASS: &str = "device-classes/gpu";
const ADDRESS: &str = "0000:41:00.0";
const SECOND: &str = "0000:81:00.0";

/// The guest wants a device of a class, and this machine has these.
async fn cell_with_devices(addresses: &[&str]) -> Cell {
    let mut cell = Cell::new().await;
    let device = |(group, address): (usize, &&str)| PciDevice {
        address: address.to_string(),
        vendor_device: "10de:20b0".into(),
        iommu_group: Some(group as u32),
        ..Default::default()
    };
    let devices = addresses.iter().enumerate().map(device).collect();
    cell.vmm = FakeVmm::new().with_pci_devices(devices);
    asks_for(&cell, GUEST, &["gpu"]).await;
    cell
}

async fn asks_for(cell: &Cell, guest: &str, classes: &[&str]) {
    edit_instance(&cell.store, guest, |spec| {
        spec.devices = classes.iter().map(|class| class.to_string()).collect();
    })
    .await;
}

async fn add_another_that_asks(cell: &Cell) {
    cell.add_second_guest().await;
    asks_for(cell, OTHER, &["gpu"]).await;
}

async fn is_wanted(cell: &Cell, guest: &str, state: DesiredState) {
    edit_instance(&cell.store, guest, |spec| spec.desired_state = state).await;
}

async fn create_class(cell: &Cell) {
    create_class_of(cell, CLASS, "10de:20b0").await;
}

async fn create_class_of(cell: &Cell, name: &str, card: &str) {
    let classes: TypedStore<DeviceClassSpec, DeviceClassStatus> =
        TypedStore::new(cell.store.clone(), CELL, "device-classes");
    let spec = DeviceClassSpec {
        matches: vec![card.into()],
        ..Default::default()
    };
    let class = DeviceClass::new(meta(name), spec, DeviceClassStatus::default());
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

async fn why_it_does_not_run(cell: &Cell, guest: &str) -> String {
    let guest = read_instance(&cell.store, guest).await;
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
    for shown in HOW {
        let cell = cell_with_devices(&[ADDRESS, SECOND]).await;
        create_class(&cell).await;
        add_another_that_asks(&cell).await;
        for guest in [GUEST, OTHER] {
            cell.vmm.shows_its_devices(guest, shown);
        }
        let agent = cell.agent();
        for _ in 0..3 {
            agent.resync().await;
        }
        let (mut held, mut said) = (Vec::new(), Vec::new());
        for guest in [GUEST, OTHER] {
            held.extend(cell.vmm.devices_held(guest));
            said.extend(read_instance(&cell.store, guest).await.status.devices);
        }
        for mut devices in [held, said] {
            devices.sort();
            assert_eq!(devices, [ADDRESS, SECOND], "{shown:?}");
        }
    }
}

/// Every way a hypervisor has not to name the devices of a guest, and naming them.
const HOW: [Option<DevicesShown>; 4] = [
    None,
    Some(DevicesShown::Late),
    Some(DevicesShown::Silent),
    Some(DevicesShown::Unlisted),
];

/// From the moment it was given, and until the hypervisor has ended.
#[tokio::test]
async fn a_device_is_given_to_nobody_else_until_its_guest_has_ended() {
    for shown in HOW {
        let cell = cell_with_devices(&[ADDRESS]).await;
        create_class(&cell).await;
        add_another_that_asks(&cell).await;
        cell.vmm.shows_its_devices(GUEST, shown);
        let agent = cell.agent();
        for _ in 0..3 {
            agent.resync().await;
            assert_eq!(cell.vmm.devices_held(GUEST), [ADDRESS], "{shown:?}");
            assert_eq!(cell.vmm.count(Fault::Start, OTHER), 0, "{shown:?}");
            let guest = read_instance(&cell.store, GUEST).await;
            assert_eq!(guest.status.devices, [ADDRESS], "{shown:?}");
            assert_eq!(who_has_it(&cell).await, held_by(GUEST), "{shown:?}");
        }
        let said = why_it_does_not_run(&cell, OTHER).await;
        assert!(said.contains(ADDRESS), "{shown:?}: {said}");

        cell.vmm.kill(GUEST).await.unwrap();
        is_wanted(&cell, GUEST, DesiredState::Stopped).await;
        for _ in 0..2 {
            agent.resync().await;
        }
        assert_eq!(cell.vmm.devices_held(OTHER), [ADDRESS], "{shown:?}");
        assert_eq!(who_has_it(&cell).await, held_by(OTHER), "{shown:?}");
        let guest = read_instance(&cell.store, GUEST).await;
        assert!(guest.status.devices.is_empty(), "{shown:?}");
    }
}

/// What the node says of its first device.
async fn who_has_it(cell: &Cell) -> DeviceUse {
    let node = read_node(&cell.store, NODE).await;
    node.status.pci_devices[0].state.clone()
}

fn held_by(guest: &str) -> DeviceUse {
    DeviceUse::Guest {
        instance: guest.into(),
    }
}

/// The agent that gave it may be gone by the time the hypervisor falls silent, and
/// nobody may want the guest to run any more.
#[tokio::test]
async fn a_guest_that_falls_silent_keeps_its_device() {
    for shown in [DevicesShown::Silent, DevicesShown::Unlisted] {
        for wanted in [DesiredState::Running, DesiredState::Stopped] {
            let cell = cell_with_devices(&[ADDRESS]).await;
            create_class(&cell).await;
            for _ in 0..2 {
                cell.agent().resync().await;
            }
            cell.vmm.shows_its_devices(GUEST, Some(shown));
            if wanted != DesiredState::Running {
                is_wanted(&cell, GUEST, wanted).await;
            }
            add_another_that_asks(&cell).await;
            for _ in 0..3 {
                cell.agent().resync().await;
                assert_eq!(cell.vmm.count(Fault::Start, OTHER), 0, "{shown:?}");
                assert_eq!(who_has_it(&cell).await, held_by(GUEST), "{shown:?}");
                let guest = read_instance(&cell.store, GUEST).await;
                assert_eq!(guest.status.devices, [ADDRESS], "{shown:?}");
                assert_eq!(cell.vmm.devices_held(GUEST), [ADDRESS], "{shown:?}");
            }
        }
    }
}

/// Neither its object nor its hypervisor names them, so it may be any of them.
#[tokio::test]
async fn nothing_is_given_while_nobody_knows_what_a_silent_guest_holds() {
    let cell = cell_with_devices(&[ADDRESS, SECOND]).await;
    create_class(&cell).await;
    cell.agent().resync().await;
    cell.vmm
        .shows_its_devices(GUEST, Some(DevicesShown::Silent));
    let mut guest = read_instance(&cell.store, GUEST).await;
    guest.status.devices.clear();
    instances(&cell.store)
        .update(&guest, &Writer::agent(NODE))
        .await
        .unwrap();
    add_another_that_asks(&cell).await;
    let agent = cell.agent();
    // The silent one is wanted as well, and gets nothing anew: what was chosen now
    // would pass for what it holds.
    for _ in 0..3 {
        agent.resync().await;
        for guest in [GUEST, OTHER] {
            let said = why_it_does_not_run(&cell, guest).await;
            assert!(said.contains("which devices are free"), "{guest}: {said}");
            assert!(!said.contains(GUEST), "{guest}: {said}");
            let guest = read_instance(&cell.store, guest).await;
            assert!(guest.status.devices.is_empty(), "{:?}", guest.status);
        }
        assert_eq!(cell.vmm.count(Fault::Start, OTHER), 0);
    }

    cell.vmm.shows_its_devices(GUEST, None);
    for _ in 0..2 {
        agent.resync().await;
    }
    assert_eq!(cell.vmm.count(Fault::Start, OTHER), 1);
}

#[tokio::test]
async fn nothing_is_given_while_the_machine_does_not_say_who_runs() {
    let cell = cell_with_devices(&[ADDRESS, SECOND]).await;
    create_class(&cell).await;
    cell.vmm.may_run_others(true);
    let agent = cell.agent();
    agent.resync().await;
    assert_eq!(cell.vmm.count(Fault::Start, GUEST), 0);
    let said = why_it_does_not_run(&cell, GUEST).await;
    assert!(said.contains("which devices are free"), "{said}");
    cell.vmm.may_run_others(false);
    agent.resync().await;
    assert_eq!(cell.vmm.devices_held(GUEST), [ADDRESS]);
}

/// A start that came to nothing holds nothing.
#[tokio::test]
async fn a_guest_that_could_not_be_started_holds_no_device() {
    let cell = cell_with_devices(&[ADDRESS]).await;
    create_class(&cell).await;
    add_another_that_asks(&cell).await;
    cell.vmm.fail(Fault::Start, GUEST, "no");
    let agent = cell.agent();
    for _ in 0..2 {
        agent.resync().await;
    }
    assert_eq!(cell.vmm.devices_held(OTHER), [ADDRESS]);
    assert_eq!(who_has_it(&cell).await, held_by(OTHER));
}

/// The guest runs with the second device, and the first is free.
async fn with_the_second_device() -> Cell {
    let cell = cell_with_devices(&[ADDRESS, SECOND]).await;
    create_class(&cell).await;
    let mut guest = read_instance(&cell.store, GUEST).await;
    guest.status.devices = vec![SECOND.into()];
    instances(&cell.store)
        .update(&guest, &Writer::agent(NODE))
        .await
        .unwrap();
    cell.agent().resync().await;
    assert_eq!(cell.vmm.devices_held(GUEST), [SECOND]);
    cell.agent().resync().await;
    cell
}

#[tokio::test]
async fn a_guest_that_is_started_again_keeps_its_device() {
    let cell = with_the_second_device().await;
    cell.vmm.crash(GUEST);
    cell.agent().resync().await;
    assert_eq!(cell.vmm.count(Fault::Start, GUEST), 2);
    assert_eq!(cell.vmm.devices_held(GUEST), [SECOND]);
}

/// What was recorded is judged again before the next start.
#[tokio::test]
async fn a_recorded_device_is_given_only_while_it_still_fits() {
    let cell = with_the_second_device().await;
    create_class_of(&cell, "device-classes/nic", "8086:1572").await;
    asks_for(&cell, GUEST, &["nic"]).await;
    cell.vmm.crash(GUEST);
    let agent = cell.agent();
    agent.resync().await;
    assert_eq!(cell.vmm.count(Fault::Start, GUEST), 1, "of another class");
    let said = why_it_does_not_run(&cell, GUEST).await;
    assert!(said.contains("no nic here"), "{said}");

    // Another guest holds what the object of this one names.
    let cell = with_the_second_device().await;
    is_wanted(&cell, GUEST, DesiredState::Stopped).await;
    cell.vmm.kill(GUEST).await.unwrap();
    let agent = cell.agent();
    agent.resync().await;
    add_another_that_asks(&cell).await;
    agent.resync().await;
    let taken = cell.vmm.devices_held(OTHER);
    let mut guest = read_instance(&cell.store, GUEST).await;
    guest.status.devices = taken.clone();
    instances(&cell.store)
        .update(&guest, &Writer::agent(NODE))
        .await
        .unwrap();
    is_wanted(&cell, GUEST, DesiredState::Running).await;
    cell.agent().resync().await;
    assert_eq!(cell.vmm.devices_held(OTHER), taken);
    assert_eq!(cell.vmm.devices_held(GUEST), [SECOND]);
}

/// An id goes into the path of a request, and is one segment of it.
#[tokio::test]
async fn what_is_no_id_of_a_class_is_not_asked_for() {
    for id in ["../nodes/node-b", "gpu/x/y", "gpu?watch=true", "GPU"] {
        for which in 0..2 {
            let cell = cell_with_devices(&[ADDRESS]).await;
            create_class(&cell).await;
            asks_for(&cell, GUEST, &[id]).await;
            let (name, agent) = &both_agents(&cell).await[which];
            agent.resync().await;
            assert!(!cell.vmm.is_running(GUEST), "{name}: {id}");
            let said = why_it_does_not_run(&cell, GUEST).await;
            assert!(said.contains("is not an id of a device class"), "{said}");
        }
    }
}

/// That there is no such class is said when it was looked for, and only then.
#[tokio::test]
async fn a_class_that_cannot_be_read_is_not_a_class_that_is_missing() {
    for which in 0..2 {
        let cell = cell_with_devices(&[ADDRESS]).await;
        let (name, agent) = &both_agents(&cell).await[which];
        agent.resync().await;
        let said = why_it_does_not_run(&cell, GUEST).await;
        assert!(
            said.contains("there is no device class gpu"),
            "{name}: {said}"
        );

        create_class(&cell).await;
        let whole = cell.garble("device-classes", CLASS).await;
        agent.resync().await;
        let said = why_it_does_not_run(&cell, GUEST).await;
        assert!(said.contains("could not read"), "{name}: {said}");
        assert!(!cell.vmm.is_running(GUEST), "{name}");

        cell.overwrite("device-classes", CLASS, whole).await;
        agent.resync().await;
        assert!(cell.vmm.is_running(GUEST), "{name}");
    }
}
