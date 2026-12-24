//! An object nobody can read is there.
//!
//! A controller takes things away: a wire no guest uses any more, a volume no
//! copy hangs from, an image nothing was built from. "No object asks for it" is
//! what it goes by, and an object in a shape this build does not understand may
//! be the one that asks.

mod common;

use std::sync::Arc;

use common::{CELL, Cell, GUEST, meta};
use velstra_cloud_controller::{
    Reconciler,
    address::AddressController,
    attachment::AttachmentController,
    imagesource::{Fetch, ImageSourceController},
    network::NetworkController,
    port::PortController,
    scheduler::Scheduler,
    status::StatusWriter,
    volume::VolumeController,
};
use velstra_cloud_model::{
    access::Writer,
    images::{ImageSourceSpec, ImageSourceStatus},
    loadbalancer::{LoadBalancerSpec, LoadBalancerStatus},
    resources::*,
};
use velstra_cloud_store::{Cached, TypedStore, prefix_for};

const PORT: &str = "projects/p1/ports/w1";

/// What the port tests ask of a cell.
trait Wires {
    fn port_controller(&self) -> PortController;
    async fn port(&self) -> Option<Port>;
}

impl Wires for Cell {
    fn port_controller(&self) -> PortController {
        PortController::new(
            self.of("ports"),
            Cached::start(
                self.of("instances"),
                self.0.clone(),
                prefix_for(CELL, "instances"),
            ),
            self.of("instances"),
            CELL,
        )
    }

    async fn port(&self) -> Option<Port> {
        self.of::<PortSpec, PortStatus>("ports")
            .get(PORT)
            .await
            .unwrap()
    }
}

/// A guest on a node with one port, minted for it by the platform and old
/// enough to be judged.
async fn a_guest_with_its_own_port(cell: &Cell) {
    cell.put(
        "instances",
        GUEST,
        InstanceSpec {
            ports: vec![PORT.into()],
            ..Default::default()
        },
        InstanceStatus {
            node: Some("node-a".into()),
            ..Default::default()
        },
    )
    .await;
    let mut port: Port = Resource::new(
        meta(PORT),
        PortSpec {
            node: Some("node-a".into()),
            ..Default::default()
        },
        PortStatus::default(),
    );
    port.meta.labels.insert(MINTED_FOR.into(), GUEST.into());
    port.meta.created_at.0 -= 3_600_000;
    port.meta.finalizers = vec![NODE_RELEASE_FINALIZER.into()];
    cell.of::<PortSpec, PortStatus>("ports")
        .create(&port, &Writer::controller("test"))
        .await
        .unwrap();
}

#[tokio::test]
async fn the_wire_of_a_guest_nobody_can_read_is_neither_deleted_nor_unassigned() {
    let cell = Cell::new();
    a_guest_with_its_own_port(&cell).await;
    cell.garble("instances", GUEST).await;
    let controller = cell.port_controller();
    for _ in 0..3 {
        let port = cell.port().await.expect("the port was deleted");
        let _ = controller.reconcile(PORT, Some(&port)).await;
        let port = cell.port().await.expect("the port was deleted");
        assert!(!port.meta.is_deleting(), "the port is being deleted");
        assert_eq!(port.spec.node.as_deref(), Some("node-a"));
    }

    // Without the label nothing is deleted, and it is the assignment that has
    // to stand still.
    let mut port = cell.port().await.unwrap();
    port.meta.labels.clear();
    cell.of::<PortSpec, PortStatus>("ports")
        .update(&port, &Writer::controller("test"))
        .await
        .unwrap();
    let port = cell.port().await.unwrap();
    controller.reconcile(PORT, Some(&port)).await.unwrap();
    assert_eq!(
        cell.port().await.unwrap().spec.node.as_deref(),
        Some("node-a")
    );
}

/// The other side of it: a guest that is gone lets go, whatever else in another
/// project cannot be read.
#[tokio::test]
async fn a_guest_that_is_gone_still_lets_its_wire_go() {
    let cell = Cell::new();
    cell.put(
        "ports",
        PORT,
        PortSpec {
            node: Some("node-a".into()),
            ..Default::default()
        },
        PortStatus::default(),
    )
    .await;
    cell.garble("instances", "projects/p2/instances/other")
        .await;
    let controller = cell.port_controller();
    for _ in 0..2 {
        let port = cell.port().await.unwrap();
        controller.reconcile(PORT, Some(&port)).await.unwrap();
    }
    assert_eq!(cell.port().await.unwrap().spec.node, None);
}

#[tokio::test]
async fn a_volume_keeps_its_guard_for_a_copy_nobody_can_read() {
    let cell = Cell::new();
    let name = "projects/p1/volumes/data";
    cell.put(
        "volumes",
        name,
        VolumeSpec::default(),
        VolumeStatus::default(),
    )
    .await;
    cell.garble("snapshots", &format!("{name}/snapshots/nightly"))
        .await;
    let volumes: TypedStore<VolumeSpec, VolumeStatus> = cell.of("volumes");
    let controller = VolumeController::new(volumes.clone(), cell.of("snapshots"), CELL);
    let volume = volumes.get(name).await.unwrap().unwrap();
    controller.reconcile(name, Some(&volume)).await.unwrap();
    let volume = volumes.get(name).await.unwrap().unwrap();
    assert!(volume.meta.has_finalizer(SNAPSHOT_SOURCE_FINALIZER));
}

#[tokio::test]
async fn a_network_whose_subnet_cannot_be_read_is_not_taken_off_the_fabric() {
    let cell = Cell::new();
    let name = "projects/p1/networks/n1";
    cell.put(
        "networks",
        name,
        NetworkSpec::default(),
        NetworkStatus::default(),
    )
    .await;
    cell.garble("subnets", "projects/p1/subnets/s1").await;
    // Nothing listens there. A pass that got as far as asking for the removal
    // ends well, with "cannot reach the fabric"; this one has to end before.
    let controller = NetworkController::new(
        cell.0.clone(),
        CELL,
        cell.of("subnets"),
        Some("http://127.0.0.1:1".into()),
    );
    let networks: TypedStore<NetworkSpec, NetworkStatus> = cell.of("networks");
    let network = networks.get(name).await.unwrap().unwrap();
    controller.reconcile(name, Some(&network)).await.unwrap();
    let network = networks.get(name).await.unwrap().unwrap();
    let stopped = controller.reconcile(name, Some(&network)).await;
    let why = stopped.expect_err("the pass went on").to_string();
    assert!(why.contains("projects/p1/subnets/s1"), "{why}");

    // A network of another project has nothing to do with it.
    let other = "projects/p2/networks/n1";
    cell.put(
        "networks",
        other,
        NetworkSpec::default(),
        NetworkStatus::default(),
    )
    .await;
    for _ in 0..2 {
        let network = networks.get(other).await.unwrap().unwrap();
        controller.reconcile(other, Some(&network)).await.unwrap();
    }
}

#[tokio::test]
async fn an_address_held_by_a_port_nobody_can_read_is_not_given_out_again() {
    let cell = Cell::new();
    let subnet = "projects/p1/subnets/s1";
    cell.put(
        "subnets",
        subnet,
        SubnetSpec {
            network: "projects/p1/networks/n1".into(),
            cidr: "10.0.0.0/24".into(),
            gateway: "10.0.0.1".into(),
            ..Default::default()
        },
        SubnetStatus::default(),
    )
    .await;
    cell.put(
        "ports",
        PORT,
        PortSpec {
            subnet: subnet.into(),
            ..Default::default()
        },
        PortStatus::default(),
    )
    .await;
    cell.garble("ports", "projects/p1/ports/holder").await;
    let controller = AddressController::new(
        cell.of("ports"),
        cell.of("subnets"),
        cell.of::<FloatingIpSpec, FloatingIpStatus>("floatingips"),
        cell.of::<LoadBalancerSpec, LoadBalancerStatus>("load-balancers"),
        StatusWriter::new(cell.0.clone(), CELL, "ports", "address"),
        CELL,
    );
    let port = cell.port().await.unwrap();
    assert!(controller.reconcile(PORT, Some(&port)).await.is_err());
    assert_eq!(cell.port().await.unwrap().spec.address, None);

    // Told which one it holds, that one is taken and the next is given out.
    let holder = PortSpec {
        subnet: subnet.into(),
        address: Some("10.0.0.2".into()),
        ..Default::default()
    };
    let held = "projects/p1/ports/told";
    cell.put("ports", held, holder, PortStatus::default()).await;
    cell.spoil("ports", held, serde_json::json!({ "mac": 7 }))
        .await;
    let store = cell.of::<PortSpec, PortStatus>("ports");
    store
        .delete_unreadable("projects/p1/ports/holder")
        .await
        .unwrap();
    controller.reconcile(PORT, Some(&port)).await.unwrap();
    assert_eq!(
        cell.port().await.unwrap().spec.address.as_deref(),
        Some("10.0.0.3")
    );
}

/// The disk of a running guest has the same ceiling before, during and after.
#[tokio::test]
async fn a_disk_keeps_its_ceiling_while_its_pool_cannot_be_read() {
    let cell = Cell::new();
    let name = "projects/p1/attachments/a1";
    let volume = "projects/p1/volumes/data";
    let ceiling = velstra_cloud_model::throttle::Limits {
        iops: 500,
        ..Default::default()
    };
    cell.put(
        "pools",
        "pools/fast",
        PoolSpec {
            volume_ceiling: ceiling,
            ..Default::default()
        },
        PoolStatus::default(),
    )
    .await;
    cell.put(
        "volumes",
        volume,
        VolumeSpec {
            pool: "fast".into(),
            ..Default::default()
        },
        VolumeStatus::default(),
    )
    .await;
    cell.put(
        "attachments",
        name,
        AttachmentSpec {
            volume: volume.into(),
            instance: GUEST.into(),
            ..Default::default()
        },
        AttachmentStatus::default(),
    )
    .await;
    let attachments: TypedStore<AttachmentSpec, AttachmentStatus> = cell.of("attachments");
    let controller = AttachmentController::new(attachments.clone(), cell.of("volumes"))
        .with_pools(cell.of("pools"));
    let read = || async { attachments.get(name).await.unwrap().unwrap() };
    for _ in 0..3 {
        controller
            .reconcile(name, Some(&read().await))
            .await
            .unwrap();
    }
    assert_eq!(read().await.spec.limits, ceiling);

    cell.garble("pools", "pools/fast").await;
    for _ in 0..3 {
        let _ = controller.reconcile(name, Some(&read().await)).await;
    }
    assert_eq!(read().await.spec.limits, ceiling);
}

#[tokio::test]
async fn a_guest_is_not_told_its_hardware_does_not_exist_because_a_list_failed() {
    let cell = Cell::new();
    cell.put(
        "instances",
        GUEST,
        InstanceSpec {
            devices: vec!["a100".into()],
            ..Default::default()
        },
        InstanceStatus::default(),
    )
    .await;
    cell.garble("device-classes", "device-classes/a100").await;
    let instances: TypedStore<InstanceSpec, InstanceStatus> = cell.of("instances");
    let scheduler = Scheduler::new(
        instances.clone(),
        cell.of("nodes"),
        StatusWriter::new(cell.0.clone(), CELL, "instances", "scheduler"),
        CELL,
    )
    .with_device_classes(cell.of("device-classes"));
    let guest = instances.get(GUEST).await.unwrap().unwrap();
    assert!(scheduler.reconcile(GUEST, Some(&guest)).await.is_err());
    let after = instances.get(GUEST).await.unwrap().unwrap();
    assert_eq!(after.status, guest.status);
}

struct Sums(std::sync::Mutex<String>);

impl Fetch for Sums {
    fn text(&self, _url: &str) -> impl std::future::Future<Output = Result<String, String>> + Send {
        let body = self.0.lock().unwrap().clone();
        async move { Ok(body) }
    }
}

#[tokio::test]
async fn an_image_stays_while_a_guest_that_may_be_built_from_it_cannot_be_read() {
    let cell = Cell::new();
    let name = "image-sources/debian";
    cell.put(
        "image-sources",
        name,
        ImageSourceSpec {
            family: "debian-13".into(),
            url: "http://cloud.example/debian.qcow2".into(),
            checksums: "https://cloud.example/SHA256SUMS".into(),
            keep: 1,
            ..Default::default()
        },
        ImageSourceStatus::default(),
    )
    .await;
    let sums = Arc::new(Sums(Default::default()));
    let controller = ImageSourceController::new(
        cell.of("images"),
        cell.of("instances"),
        cell.of("volumes"),
        StatusWriter::new(cell.0.clone(), CELL, "image-sources", "image-source"),
        sums.clone(),
        "eu-central",
        CELL,
    );
    let sources: TypedStore<ImageSourceSpec, ImageSourceStatus> = cell.of("image-sources");
    let images: TypedStore<ImageSpec, ImageStatus> = cell.of("images");
    cell.garble("instances", GUEST).await;
    for digit in ["a", "b", "c"] {
        *sums.0.lock().unwrap() = format!("{}  debian.qcow2\n", digit.repeat(64));
        let mut source = sources.get(name).await.unwrap().unwrap();
        // Due again, whatever it looked at a moment ago.
        source.status.last_checked = Default::default();
        controller.reconcile(name, Some(&source)).await.unwrap();
    }
    assert_eq!(images.list().await.unwrap().len(), 3);
    let source = sources.get(name).await.unwrap().unwrap();
    assert_eq!(
        source.status.published,
        format!("images/sha256-{}", "c".repeat(64)),
        "and the new image is out all the same"
    );
}

/// Not served is not gone, and neither is what was made for it.
#[tokio::test]
async fn the_wire_of_a_guest_out_of_its_place_is_not_deleted() {
    let cell = Cell::new();
    a_guest_with_its_own_port(&cell).await;
    let elsewhere = "folders/f/instances/running";
    let ports = cell.of::<PortSpec, PortStatus>("ports");
    let mut port = cell.port().await.unwrap();
    port.meta.labels.insert(MINTED_FOR.into(), elsewhere.into());
    let writer = Writer::controller("test");
    ports.update(&port, &writer).await.unwrap();
    let controller = cell.port_controller();

    let key = velstra_cloud_store::key_for(CELL, "instances", elsewhere);
    let absent = velstra_cloud_store::Expect::Absent;
    cell.0.put(&key, b"{}".to_vec(), absent).await.unwrap();
    let port = cell.port().await.unwrap();
    controller.reconcile(PORT, Some(&port)).await.unwrap();
    let is_kept = |port: Option<Port>| port.is_some_and(|p| !p.meta.is_deleting());
    assert!(is_kept(cell.port().await), "the port was deleted");

    // With nothing stored there it is.
    let there = cell.0.get(&key).await.unwrap().unwrap().revision;
    let there = velstra_cloud_store::Expect::Revision(there);
    cell.0.delete(&key, there).await.unwrap();
    let port = cell.port().await.unwrap();
    controller.reconcile(PORT, Some(&port)).await.unwrap();
    assert!(!is_kept(cell.port().await));
}
