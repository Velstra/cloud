//! What is stored is asked about again before anybody acts on it: a name of
//! another project is not attached, routed, placed or copied, and nothing is
//! deleted on its word.

mod common;

use common::{CELL, Cell, GUEST, meta};
use velstra_cloud_controller::{
    Reconciler, address::AddressController, attachment::AttachmentController,
    backup_schedule::BackupScheduleController, disk::DiskController,
    floating_ip::FloatingIpController, load_balancer::LoadBalancerController,
    migration::MigrationController, port::PortController, router::RouterController, runner::sweep,
    scheduler::Scheduler, status::StatusWriter,
};
use velstra_cloud_model::{
    access::Writer,
    backup::{BackupScheduleSpec, BackupScheduleStatus, BackupSpec, BackupStatus},
    loadbalancer::{Listener, LoadBalancerSpec, LoadBalancerStatus, Protocol},
    meta::{Condition, Timestamp, set_condition},
    migration::{MigrationMode, MigrationSpec, MigrationStatus},
    resources::*,
};
use velstra_cloud_store::{Cached, prefix_for};

const PORT: &str = "projects/p1/ports/a";
const DISK: &str = "projects/p1/volumes/data";
const THEIR_GUEST: &str = "projects/p2/instances/x";

async fn a_network(cell: &Cell, project: &str) {
    let on = |rest: &str| format!("{project}/{rest}");
    let spec = NetworkSpec {
        vni: 5001,
        ..Default::default()
    };
    cell.put(
        "networks",
        &on("networks/n"),
        spec,
        NetworkStatus::default(),
    )
    .await;
    let spec = SubnetSpec {
        network: on("networks/n"),
        cidr: "10.0.0.0/24".into(),
        gateway: "10.0.0.1".into(),
        ..Default::default()
    };
    cell.put("subnets", &on("subnets/s"), spec, SubnetStatus::default())
        .await;
}

async fn a_port(cell: &Cell, name: &str, network: &str) {
    let spec = PortSpec {
        network: format!("{network}/networks/n"),
        subnet: format!("{network}/subnets/s"),
        ..Default::default()
    };
    let mut port = Port::new(meta(name), spec, PortStatus::default());
    port.meta.finalizers = vec![NODE_RELEASE_FINALIZER.into()];
    cell.of::<PortSpec, PortStatus>("ports")
        .create(&port, &Writer::controller("test"))
        .await
        .unwrap();
}

async fn a_guest(cell: &Cell, name: &str, node: Option<&str>, ports: &[&str]) {
    let spec = InstanceSpec {
        vcpus: 1,
        memory_mib: 512,
        node: node.map(str::to_string),
        ports: ports.iter().map(|p| p.to_string()).collect(),
        ..Default::default()
    };
    let status = InstanceStatus {
        node: node.map(str::to_string),
        ..Default::default()
    };
    cell.put("instances", name, spec, status).await;
}

async fn an_attachment(cell: &Cell, name: &str, instance: &str, volume: &str, label: Option<&str>) {
    let spec = AttachmentSpec {
        instance: instance.into(),
        volume: volume.into(),
        node: "node-a".into(),
        ..Default::default()
    };
    let mut one = Attachment::new(meta(name), spec, AttachmentStatus::default());
    if let Some(guest) = label {
        one.meta.labels.insert(MINTED_FOR.into(), guest.into());
    }
    cell.of::<AttachmentSpec, AttachmentStatus>("attachments")
        .create(&one, &Writer::controller("test"))
        .await
        .unwrap();
}

fn ports_of(cell: &Cell) -> PortController {
    let instances = cell.of("instances");
    let seen = Cached::start(
        cell.of("instances"),
        cell.0.clone(),
        prefix_for(CELL, "instances"),
    );
    PortController::new(cell.of("ports"), seen, instances, CELL)
}

async fn port(cell: &Cell, name: &str) -> Port {
    cell.read("ports", name).await
}

/// Which schedule made a copy is written on the copy.
#[tokio::test]
async fn a_schedule_expires_the_copies_of_its_own_project_only() {
    let cell = Cell::new();
    let schedule = "projects/p1/backup-schedules/daily";
    let spec = VolumeSpec {
        size_gib: 1,
        pool: "a".into(),
        ..Default::default()
    };
    cell.put("volumes", DISK, spec, VolumeStatus::default())
        .await;
    let spec = BackupScheduleSpec {
        volume: DISK.into(),
        target: "backup-targets/t".into(),
        every_hours: 1,
        keep: 1,
    };
    cell.put(
        "backup-schedules",
        schedule,
        spec,
        BackupScheduleStatus::default(),
    )
    .await;
    let stored: BackupSchedule = cell.read("backup-schedules", schedule).await;
    let now = Timestamp::now();
    for project in ["projects/p1", "projects/p2"] {
        for age in 0..3 {
            let spec = BackupSpec {
                volume: DISK.into(),
                target: "backup-targets/t".into(),
                pool: "a".into(),
                schedule: Some(schedule.into()),
                schedule_uid: Some(stored.meta.uid.clone()),
            };
            let at = Timestamp(now.0 - age * 60_000);
            let status = BackupStatus {
                taken: true,
                taken_at: Some(at),
                ..Default::default()
            };
            let mut copy = Backup::new(meta(&format!("{project}/backups/b{age}")), spec, status);
            copy.meta.created_at = at;
            cell.of::<BackupSpec, BackupStatus>("backups")
                .create(&copy, &Writer::controller("test"))
                .await
                .unwrap();
        }
    }
    let controller = BackupScheduleController::new(
        cell.of("backups"),
        cell.of("volumes"),
        StatusWriter::new(cell.0.clone(), CELL, "backup-schedules", "backup-schedule"),
    );
    controller.reconcile(schedule, Some(&stored)).await.unwrap();

    let left = cell.of::<BackupSpec, BackupStatus>("backups").list().await;
    let left: Vec<String> = left
        .unwrap()
        .into_iter()
        .filter(|b| !b.meta.is_deleting())
        .map(|b| b.meta.name.to_string())
        .collect();
    assert_eq!(
        left,
        [
            "projects/p1/backups/b0",
            "projects/p2/backups/b0",
            "projects/p2/backups/b1",
            "projects/p2/backups/b2"
        ]
    );
}

#[tokio::test]
async fn a_port_goes_to_the_guest_of_its_own_project() {
    let cell = Cell::new();
    a_network(&cell, "projects/p1").await;
    a_port(&cell, PORT, "projects/p1").await;
    a_guest(&cell, THEIR_GUEST, Some("node-b"), &[PORT]).await;
    let controller = ports_of(&cell);
    let now = port(&cell, PORT).await;
    controller.reconcile(PORT, Some(&now)).await.unwrap();
    assert_eq!(port(&cell, PORT).await.spec.node, None);

    a_guest(&cell, GUEST, Some("node-a"), &[PORT]).await;
    let controller = ports_of(&cell);
    let now = port(&cell, PORT).await;
    controller.reconcile(PORT, Some(&now)).await.unwrap();
    assert_eq!(port(&cell, PORT).await.spec.node.as_deref(), Some("node-a"));
}

#[tokio::test]
async fn a_port_on_a_network_of_another_project_is_given_to_nobody() {
    let cell = Cell::new();
    a_network(&cell, "projects/p2").await;
    a_port(&cell, PORT, "projects/p2").await;
    a_guest(&cell, GUEST, Some("node-a"), &[PORT]).await;
    sweep(&ports_of(&cell), &cell.of("ports")).await.unwrap();
    let addresses = AddressController::new(
        cell.of("ports"),
        cell.of("subnets"),
        cell.of("floatingips"),
        cell.of("load-balancers"),
        StatusWriter::new(cell.0.clone(), CELL, "ports", "address"),
        CELL,
    );
    sweep(&addresses, &cell.of("ports")).await.unwrap();
    let port = port(&cell, PORT).await;
    assert_eq!((port.spec.node, port.spec.address), (None, None));
}

/// A label is written by whoever may write the port.
#[tokio::test]
async fn a_port_is_not_deleted_for_a_guest_of_another_project() {
    let cell = Cell::new();
    let mut port = Port::new(meta(PORT), PortSpec::default(), PortStatus::default());
    port.meta
        .labels
        .insert(MINTED_FOR.into(), THEIR_GUEST.into());
    port.meta.created_at.0 -= 3_600_000;
    cell.of::<PortSpec, PortStatus>("ports")
        .create(&port, &Writer::controller("test"))
        .await
        .unwrap();
    for _ in 0..3 {
        sweep(&ports_of(&cell), &cell.of("ports")).await.unwrap();
    }
    let port: Port = cell.read("ports", PORT).await;
    assert!(!port.meta.is_deleting());
}

#[tokio::test]
async fn a_disk_is_let_go_and_moved_by_the_guest_of_its_own_project() {
    let cell = Cell::new();
    a_guest(&cell, GUEST, Some("node-b"), &[]).await;
    let theirs = "projects/p2/attachments/x-data";
    let volume = "projects/p2/volumes/data";
    an_attachment(&cell, theirs, GUEST, volume, None).await;
    let labelled = "projects/p1/attachments/gone";
    an_attachment(&cell, labelled, GUEST, DISK, Some(THEIR_GUEST)).await;

    let disks = DiskController::new(cell.of("attachments"), cell.of("instances"));
    sweep(&disks, &cell.of("instances")).await.unwrap();
    disks.reconcile(THEIR_GUEST, None).await.unwrap();

    let after: Attachment = cell.read("attachments", theirs).await;
    assert_eq!(
        after.spec.node, "node-a",
        "moved with somebody else's guest"
    );
    let after: Attachment = cell.read("attachments", labelled).await;
    assert!(
        !after.meta.is_deleting(),
        "let go for somebody else's guest"
    );
    assert_eq!(after.spec.node, "node-b");
}

#[tokio::test]
async fn an_attachment_is_not_told_where_the_disk_of_another_project_is() {
    let cell = Cell::new();
    let volume = "projects/p2/volumes/data";
    let status = VolumeStatus {
        at: Some("/pool/theirs".into()),
        ..Default::default()
    };
    cell.put("volumes", volume, VolumeSpec::default(), status)
        .await;
    let name = "projects/p1/attachments/web-data";
    an_attachment(&cell, name, GUEST, volume, None).await;
    let controller = AttachmentController::new(cell.of("attachments"), cell.of("volumes"));
    for _ in 0..3 {
        sweep(&controller, &cell.of("attachments")).await.unwrap();
    }
    let after: Attachment = cell.read("attachments", name).await;
    assert_eq!(after.spec.at, "");
    assert!(
        after.meta.has_finalizer(NODE_RELEASE_FINALIZER),
        "unguarded"
    );
}

async fn a_node(cell: &Cell, id: &str) {
    let spec = NodeSpec {
        schedulable: true,
        ..Default::default()
    };
    let mut status = NodeStatus {
        last_heartbeat: Timestamp::now(),
        shared_state: true,
        shared_state_id: "one-directory".into(),
        vmm: "qemu".into(),
        capacity: Capacity {
            vcpus: 32,
            memory_mib: 65536,
            disk_gib: 1000,
            numa_free_mib: vec![65536],
            hugepages_1gi: 0,
        },
        ..Default::default()
    };
    set_condition(&mut status.conditions, Condition::ready(1));
    cell.put("nodes", &format!("nodes/{id}"), spec, status)
        .await;
}

fn scheduler(cell: &Cell) -> Scheduler {
    Scheduler::new(
        cell.of("instances"),
        cell.of("nodes"),
        StatusWriter::new(cell.0.clone(), CELL, "instances", "scheduler"),
        CELL,
    )
}

async fn node_of(cell: &Cell, name: &str) -> Option<String> {
    let guest: Instance = cell.read("instances", name).await;
    guest.spec.node
}

#[tokio::test]
async fn a_guest_with_a_port_of_another_project_is_not_placed() {
    let cell = Cell::new();
    a_node(&cell, "node-a").await;
    a_guest(&cell, GUEST, None, &["projects/p2/ports/a"]).await;
    let own = "projects/p1/instances/own";
    a_guest(&cell, own, None, &[PORT]).await;
    sweep(&scheduler(&cell), &cell.of("instances"))
        .await
        .unwrap();
    assert_eq!(node_of(&cell, GUEST).await, None);
    assert_eq!(node_of(&cell, own).await.as_deref(), Some("node-a"));
}

/// Two projects may use one word for a group.
#[tokio::test]
async fn guests_stand_apart_from_those_of_their_own_project() {
    let cell = Cell::new();
    a_node(&cell, "node-a").await;
    let in_group = |node: Option<&str>| InstanceSpec {
        vcpus: 1,
        memory_mib: 512,
        node: node.map(str::to_string),
        placement_policy: PlacementPolicy {
            anti_affinity_group: Some("db".into()),
            ..Default::default()
        },
        ..Default::default()
    };
    let there = InstanceStatus {
        node: Some("node-a".into()),
        ..Default::default()
    };
    cell.put("instances", THEIR_GUEST, in_group(Some("node-a")), there)
        .await;
    cell.put(
        "instances",
        GUEST,
        in_group(None),
        InstanceStatus::default(),
    )
    .await;
    sweep(&scheduler(&cell), &cell.of("instances"))
        .await
        .unwrap();
    assert_eq!(node_of(&cell, GUEST).await.as_deref(), Some("node-a"));

    let second = "projects/p1/instances/second";
    cell.put(
        "instances",
        second,
        in_group(None),
        InstanceStatus::default(),
    )
    .await;
    sweep(&scheduler(&cell), &cell.of("instances"))
        .await
        .unwrap();
    assert_eq!(node_of(&cell, second).await, None);
}

#[tokio::test]
async fn no_address_is_put_in_front_of_a_port_of_another_project() {
    let cell = Cell::new();
    a_network(&cell, "projects/p1").await;
    let fip = |port: &str| FloatingIpSpec {
        subnet: "projects/p1/subnets/s".into(),
        port: port.into(),
        ..Default::default()
    };
    let (own, foreign) = ("projects/p1/floatingips/a", "projects/p1/floatingips/b");
    cell.put("floatingips", own, fip(PORT), FloatingIpStatus::default())
        .await;
    let theirs = fip("projects/p2/ports/a");
    cell.put("floatingips", foreign, theirs, FloatingIpStatus::default())
        .await;
    let controller = FloatingIpController::new(
        cell.0.clone(),
        CELL,
        cell.of("floatingips"),
        cell.of("subnets"),
        cell.of("ports"),
        cell.of("load-balancers"),
        None,
    );
    for _ in 0..3 {
        sweep(&controller, &cell.of("floatingips")).await.unwrap();
    }
    let own: FloatingIp = cell.read("floatingips", own).await;
    assert!(own.spec.address.is_some(), "this one is in order");
    let foreign: FloatingIp = cell.read("floatingips", foreign).await;
    assert_eq!(foreign.spec.address, None);
}

#[tokio::test]
async fn a_balancer_with_a_member_of_another_project_gets_no_address() {
    let cell = Cell::new();
    a_network(&cell, "projects/p1").await;
    let to = |member: &str| LoadBalancerSpec {
        network: "projects/p1/networks/n".into(),
        subnet: "projects/p1/subnets/s".into(),
        listeners: vec![Listener {
            protocol: Protocol::Tcp,
            port: 80,
            member_port: 80,
        }],
        members: vec![member.into()],
        ..Default::default()
    };
    let (own, foreign) = (
        "projects/p1/load-balancers/a",
        "projects/p1/load-balancers/b",
    );
    a_port(&cell, PORT, "projects/p1").await;
    for (name, member) in [(own, PORT), (foreign, "projects/p2/ports/a")] {
        let status = LoadBalancerStatus::default();
        cell.put("load-balancers", name, to(member), status).await;
    }
    let controller = LoadBalancerController::new(
        cell.0.clone(),
        CELL,
        cell.of("load-balancers"),
        cell.of("networks"),
        cell.of("subnets"),
        cell.of("ports"),
        cell.of("nodes"),
        cell.of("floatingips"),
        None,
    );
    for _ in 0..3 {
        sweep(&controller, &cell.of("load-balancers"))
            .await
            .unwrap();
    }
    let own: velstra_cloud_model::loadbalancer::LoadBalancer =
        cell.read("load-balancers", own).await;
    assert!(own.spec.vip.is_some(), "this one is in order");
    let foreign: velstra_cloud_model::loadbalancer::LoadBalancer =
        cell.read("load-balancers", foreign).await;
    assert_eq!(foreign.spec.vip, None);
}

/// Nothing is said by the controller either: it does not take the router up.
#[tokio::test]
async fn a_router_does_not_join_a_network_of_another_project() {
    let cell = Cell::new();
    for project in ["projects/p1", "projects/p2"] {
        a_network(&cell, project).await;
    }
    let router = |networks: &[&str]| RouterSpec {
        networks: networks.iter().map(|n| n.to_string()).collect(),
    };
    let (own, foreign) = ("projects/p1/routers/a", "projects/p1/routers/b");
    let theirs = ["projects/p1/networks/n", "projects/p2/networks/n"];
    cell.put(
        "routers",
        own,
        router(&theirs[..1]),
        RouterStatus::default(),
    )
    .await;
    cell.put("routers", foreign, router(&theirs), RouterStatus::default())
        .await;
    let controller = RouterController::new(cell.0.clone(), CELL, cell.of("networks"), None);
    sweep(&controller, &cell.of("routers")).await.unwrap();
    let own: Router = cell.read("routers", own).await;
    assert!(!own.status.conditions.is_empty(), "this one is taken up");
    let foreign: Router = cell.read("routers", foreign).await;
    let [said] = &foreign.status.conditions[..] else {
        panic!("{:?}", foreign.status);
    };
    assert_eq!(
        (said.kind.as_str(), &*said.reason),
        ("Routed", "NotOfThisProject")
    );
    assert_eq!(foreign.status.l3_vni, 0, "it is not taken up");
}

/// The source has let go, which is when the guest is handed over.
#[tokio::test]
async fn a_migration_hands_over_a_guest_of_its_own_project() {
    let moved = |project: &'static str| async move {
        let cell = Cell::new();
        let guest = InstanceSpec {
            node: Some("node-a".into()),
            ..Default::default()
        };
        cell.put("instances", GUEST, guest, InstanceStatus::default())
            .await;
        let spec = MigrationSpec {
            instance: GUEST.into(),
            from_node: "node-a".into(),
            to_node: "node-b".into(),
            mode: MigrationMode::Reboot,
            ..Default::default()
        };
        let name = format!("{project}/migrations/m");
        let status = MigrationStatus {
            node: Some("node-b".into()),
            ..Default::default()
        };
        cell.put("migrations", &name, spec, status).await;
        let controller = MigrationController::new(
            cell.of("instances"),
            cell.of("migrations"),
            cell.of("nodes"),
            CELL,
        );
        sweep(&controller, &cell.of("migrations")).await.unwrap();
        node_of(&cell, GUEST).await
    };
    assert_eq!(moved("projects/p1").await.as_deref(), Some("node-b"));
    assert_eq!(moved("projects/p2").await.as_deref(), Some("node-a"));
}
