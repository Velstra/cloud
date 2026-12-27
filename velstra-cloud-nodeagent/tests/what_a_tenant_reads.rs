//! What the status of a guest that waits says, and what it leaves out.
//!
//! Its project reads it. That something is taken may be said, and what of another
//! project has it may not: neither the name nor that there is such a thing.

mod common;

use common::{scene::*, *};
use velstra_cloud_model::{
    access::Writer,
    meta::Timestamp,
    pci::{DeviceClassSpec, PciDevice},
    resources::{DeviceClass, DeviceClassStatus, NetworkSpec, NetworkStatus},
};
use velstra_cloud_nodeagent::{Agent, DevicesShown, FakeVmm, Fault};
use velstra_cloud_store::TypedStore;

/// Of another project than [`GUEST`].
const TENANT: &str = "projects/p2/instances/waits";
const TENANT_PORT: &str = "projects/p2/ports/waits";
const ADDRESS: &str = "0000:41:00.0";
const BESIDE: &str = "0000:41:00.1";

async fn add_the_tenant(cell: &Cell, classes: &[&str]) {
    create_port(&cell.store, TENANT_PORT, "10.0.0.7/24", NODE).await;
    create_instance(&cell.store, TENANT, Some(NODE), Some(NODE), &[TENANT_PORT]).await;
    if !classes.is_empty() {
        asks_for(cell, TENANT, classes).await;
    }
}

async fn asks_for(cell: &Cell, guest: &str, classes: &[&str]) {
    edit_instance(&cell.store, guest, |spec| {
        spec.devices = classes.iter().map(|class| class.to_string()).collect();
    })
    .await;
}

async fn create_class(cell: &Cell, name: &str, card: &str) {
    let classes: TypedStore<DeviceClassSpec, DeviceClassStatus> =
        TypedStore::new(cell.store.clone(), CELL, "device-classes");
    let spec = DeviceClassSpec {
        matches: vec![card.into()],
        ..Default::default()
    };
    let class = DeviceClass::new(meta(name), spec, DeviceClassStatus::default());
    let writer = Writer::controller("test");
    classes.create(&class, &writer).await.unwrap();
}

/// One card with two functions, and the guest of the other project has the first.
async fn with_a_card() -> Cell {
    let mut cell = Cell::new().await;
    let function = |(address, vendor_device): (&str, &str)| PciDevice {
        address: address.into(),
        vendor_device: vendor_device.into(),
        iommu_group: Some(17),
        ..Default::default()
    };
    let card = [(ADDRESS, "10de:20b0"), (BESIDE, "10de:1aef")];
    cell.vmm = FakeVmm::new().with_pci_devices(card.into_iter().map(function).collect());
    create_class(&cell, "device-classes/gpu", "10de:20b0").await;
    create_class(&cell, "device-classes/sound", "10de:1aef").await;
    asks_for(&cell, GUEST, &["gpu"]).await;
    cell.agent().resync().await;
    assert_eq!(cell.vmm.devices_held(GUEST), [ADDRESS]);
    cell
}

/// The tenant's guest waits. This is all that its project can read of it.
async fn what_it_reads(cell: &Cell, agent: &Agent) -> String {
    for _ in 0..3 {
        agent.resync().await;
    }
    assert_eq!(cell.vmm.count(Fault::Start, TENANT), 0, "it does not wait");
    let guest = read_instance(&cell.store, TENANT).await.status;
    let port = read_port(&cell.store, TENANT_PORT).await.status;
    let why = condition(&guest.conditions, "HostActions").message.clone();
    assert!(!why.is_empty(), "it does not say why: {guest:?}");
    format!(
        "{} {}",
        serde_json::to_string(&guest).unwrap(),
        serde_json::to_string(&port).unwrap()
    )
}

/// The image is one that it names itself.
fn names_nothing_of_the_other_project(said: &str) {
    let said = said.replace(IMAGE, "");
    assert!(!said.contains("projects/p1"), "{said}");
}

#[tokio::test]
async fn a_device_somebody_has_is_taken_and_no_more() {
    for (class, part) in [("gpu", "another guest"), ("sound", ADDRESS)] {
        let cell = with_a_card().await;
        add_the_tenant(&cell, &[class]).await;
        let said = what_it_reads(&cell, &cell.agent()).await;
        assert!(said.contains(part), "{class}: {said}");
        names_nothing_of_the_other_project(&said);
    }
}

#[tokio::test]
async fn a_guest_that_does_not_say_what_it_holds_is_not_named() {
    let cell = with_a_card().await;
    cell.vmm
        .shows_its_devices(GUEST, Some(DevicesShown::Silent));
    let mut guest = read_instance(&cell.store, GUEST).await;
    guest.status.devices.clear();
    let writer = Writer::agent(NODE);
    let stored = instances(&cell.store);
    stored.update(&guest, &writer).await.unwrap();
    add_the_tenant(&cell, &["gpu"]).await;
    let said = what_it_reads(&cell, &cell.agent()).await;
    assert!(said.contains("which devices are free"), "{said}");
    names_nothing_of_the_other_project(&said);
}

/// No agent has recorded yet what is in force, and the rules of the other guest cannot
/// be read.
#[tokio::test]
async fn a_port_that_cannot_be_judged_is_not_named_to_others() {
    let cell = Cell::new().await;
    cell.agent().resync().await;
    assert!(cell.vmm.is_running(GUEST));
    cell.garble("security-groups", GROUP).await;
    add_the_tenant(&cell, &[]).await;
    let machine = Machine::new("not-named-to-others");
    let said = what_it_reads(&cell, &first_hop_agent(&cell, &machine)).await;
    assert!(said.contains("gets no wire yet"), "{said}");
    names_nothing_of_the_other_project(&said);
}

/// The guest it is about is told which port it is.
#[tokio::test]
async fn a_port_that_cannot_be_judged_is_named_in_its_own_project() {
    let cell = Cell::new().await;
    cell.agent().resync().await;
    cell.garble("security-groups", GROUP).await;
    create_port(&cell.store, OTHER_PORT, "10.0.0.6/24", NODE).await;
    create_instance(&cell.store, OTHER, Some(NODE), Some(NODE), &[OTHER_PORT]).await;
    let machine = Machine::new("named-in-its-own");
    let agent = first_hop_agent(&cell, &machine);
    agent.resync().await;
    let guest = read_instance(&cell.store, OTHER).await;
    let why = &condition(&guest.status.conditions, "HostActions").message;
    assert!(why.contains(PORT), "{why}");
}

/// The other network is the older one, so the number is its own.
#[tokio::test]
async fn a_network_number_somebody_has_is_taken_and_no_more() {
    let cell = Cell::new().await;
    add_the_tenant(&cell, &[]).await;
    let networks: TypedStore<NetworkSpec, NetworkStatus> =
        TypedStore::new(cell.store.clone(), CELL, "networks");
    let own = read_port(&cell.store, TENANT_PORT).await.spec.network;
    let mut older = networks.get(&own).await.unwrap().unwrap();
    older.meta = meta("projects/p1/networks/older");
    older.meta.created_at = Timestamp(0);
    let writer = Writer::controller("test");
    networks.create(&older, &writer).await.unwrap();
    let said = what_it_reads(&cell, &cell.agent()).await;
    assert!(said.contains("NumberTaken"), "{said}");
    names_nothing_of_the_other_project(&said);
}
