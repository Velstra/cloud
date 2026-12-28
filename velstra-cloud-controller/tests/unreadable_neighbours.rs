//! What an object nobody can read holds stays held, and nobody else waits for it.
//!
//! The two halves of one rule. Such an object counts for the machine, the
//! place, the address and the bill it may stand for, and the disks, addresses
//! and networks of everybody else go on.

mod common;

use std::sync::Arc;

use common::{CELL, Cell, GUEST};
use serde_json::json;
use velstra_cloud_controller::{
    Reconciler,
    attachment::AttachmentController,
    disk::DiskController,
    evacuation::EvacuationController,
    floating_ip::FloatingIpController,
    imagesource::{Fetch, ImageSourceController},
    load_balancer::LoadBalancerController,
    operations::OperationsController,
    quota::QuotaController,
    rollout::RolloutController,
    scheduler::Scheduler,
    status::StatusWriter,
};
use velstra_cloud_model::{
    access::Writer,
    images::{ImageSourceSpec, ImageSourceStatus},
    installed::{InstallKind, Installed},
    loadbalancer::{Listener, LoadBalancerSpec, LoadBalancerStatus, Protocol},
    meta::{Condition, Timestamp, condition, set_condition},
    migration::{MigrationSpec, MigrationStatus},
    release::{Artefact, ReleaseSpec, ReleaseStatus},
    resources::*,
    rollout::{NodePhase, RolloutPhase, RolloutSpec, RolloutStatus},
    security::{SecurityGroupSpec, SecurityGroupStatus},
};
use velstra_cloud_store::{Cached, TypedStore, prefix_for};

const SUBNET: &str = "projects/p1/subnets/s1";
const RIVAL: &str = "projects/p1/instances/rival";

/// A machine that is up and has room.
async fn a_node(cell: &Cell, id: &str, memory_mib: u64, evacuate: bool) {
    let spec = NodeSpec {
        schedulable: !evacuate,
        evacuate,
        ..Default::default()
    };
    let mut status = NodeStatus {
        last_heartbeat: Timestamp::now(),
        shared_state: true,
        shared_state_id: "one-directory".into(),
        vmm: "qemu".into(),
        hypervisor: Some(velstra_cloud_model::hypervisor::NodeHypervisor {
            version: "11.1.2".into(),
            machine_types: vec!["pc-i440fx-11.1".into()],
            ..Default::default()
        }),
        capacity: Capacity {
            vcpus: 32,
            memory_mib,
            disk_gib: 1000,
            numa_free_mib: vec![memory_mib],
            hugepages_1gi: 0,
        },
        images: vec![format!("sha256-{}", "a".repeat(64))],
        cpu: Some(velstra_cloud_model::cpu::NodeCpu {
            arch: "x86_64".into(),
            flags: ["sse4_2".to_string()].into(),
            presents: "host".into(),
            presented_flags: ["sse4_2".to_string()].into(),
            can_mask: true,
            ..Default::default()
        }),
        installed: Installed {
            kind: InstallKind::Package,
            version: "0.1.0".into(),
            ..Default::default()
        },
        ..Default::default()
    };
    set_condition(&mut status.conditions, Condition::ready(1));
    cell.put("nodes", &format!("nodes/{id}"), spec, status)
        .await;
}

fn guest(node: Option<&str>) -> (InstanceSpec, InstanceStatus) {
    let spec = InstanceSpec {
        vcpus: 2,
        memory_mib: 1024,
        node: node.map(str::to_string),
        ..Default::default()
    };
    let state = match node {
        Some(_) => InstanceState::Running,
        None => InstanceState::default(),
    };
    let status = InstanceStatus {
        node: node.map(str::to_string),
        state,
        ..Default::default()
    };
    (spec, status)
}

async fn a_guest(cell: &Cell, name: &str, node: Option<&str>) {
    let (spec, status) = guest(node);
    cell.put("instances", name, spec, status).await;
}

async fn a_subnet(cell: &Cell) {
    let spec = SubnetSpec {
        network: "projects/p1/networks/n1".into(),
        cidr: "10.0.0.0/24".into(),
        gateway: "10.0.0.1".into(),
        ..Default::default()
    };
    cell.put("subnets", SUBNET, spec, SubnetStatus::default())
        .await;
}

async fn a_rollout(cell: &Cell) -> RolloutController {
    let artefact = |file: &str| Artefact {
        file: file.into(),
        sha256: "ab".repeat(32),
        fetched: true,
    };
    let status = ReleaseStatus {
        version: "0.2.0".into(),
        package: Some(artefact("velstra-cloud_0.2.0_amd64.deb")),
        conditions: vec![Condition::ready(1)],
        ..Default::default()
    };
    let url = "https://x.example/v0.2.0".into();
    cell.put("releases", "releases/new", ReleaseSpec { url }, status)
        .await;
    let spec = RolloutSpec {
        release: "releases/new".into(),
        evacuate: true,
        ..Default::default()
    };
    cell.put("rollouts", "rollouts/r", spec, RolloutStatus::default())
        .await;
    RolloutController::new(
        cell.of("nodes"),
        cell.of("instances"),
        cell.of("releases"),
        StatusWriter::new(cell.0.clone(), CELL, "rollouts", "rollout"),
        None,
        CELL,
    )
}

async fn pass(cell: &Cell, rollouts: &RolloutController) -> RolloutStatus {
    let rollout = cell.read("rollouts", "rollouts/r").await;
    rollouts
        .reconcile("rollouts/r", Some(&rollout))
        .await
        .unwrap();
    cell.read::<RolloutSpec, _>("rollouts", "rollouts/r")
        .await
        .status
}

#[tokio::test]
async fn a_machine_is_not_updated_under_a_guest_nobody_can_read() {
    let cell = Cell::new();
    a_node(&cell, "a", 65536, false).await;
    a_guest(&cell, GUEST, Some("a")).await;
    cell.spoil("instances", GUEST, json!({ "vcpus": "two" }))
        .await;
    let rollouts = a_rollout(&cell).await;
    for _ in 0..4 {
        pass(&cell, &rollouts).await;
    }
    let status = pass(&cell, &rollouts).await;
    let row = &status.nodes[0];
    assert_eq!(row.phase, NodePhase::Draining, "{row:?}");
    assert!(row.message.contains(GUEST), "{row:?}");
    let node: Node = cell.read("nodes", "nodes/a").await;
    assert_eq!(node.spec.wanted, None);
}

/// One on another machine is nobody this drain has to wait for.
#[tokio::test]
async fn a_drain_does_not_wait_for_an_unreadable_guest_somewhere_else() {
    let cell = Cell::new();
    a_node(&cell, "a", 65536, false).await;
    a_guest(&cell, GUEST, Some("elsewhere")).await;
    cell.spoil("instances", GUEST, json!({ "vcpus": "two" }))
        .await;
    let rollouts = a_rollout(&cell).await;
    for _ in 0..5 {
        pass(&cell, &rollouts).await;
    }
    let node: Node = cell.read("nodes", "nodes/a").await;
    assert!(node.spec.wanted.is_some(), "{:?}", node.spec);
}

#[tokio::test]
async fn a_machine_nobody_can_read_is_not_given_up_and_no_other_goes_down_for_it() {
    let cell = Cell::new();
    a_node(&cell, "a", 65536, false).await;
    a_node(&cell, "b", 65536, false).await;
    let rollouts = a_rollout(&cell).await;
    let first = pass(&cell, &rollouts).await;
    let begun: Vec<_> = first.nodes.iter().filter(|r| r.phase.in_flight()).collect();
    assert_eq!(begun.len(), 1);
    let node = format!("nodes/{}", begun[0].node);
    cell.spoil("nodes", &node, json!({ "labels": 7 })).await;
    for _ in 0..3 {
        let status = pass(&cell, &rollouts).await;
        assert_eq!(status.phase, RolloutPhase::Running);
        assert_eq!(status.nodes, first.nodes);
        assert!(status.message.contains(&node), "{}", status.message);
    }
}

fn scheduler(cell: &Cell) -> Scheduler {
    Scheduler::new(
        cell.of("instances"),
        cell.of("nodes"),
        StatusWriter::new(cell.0.clone(), CELL, "instances", "scheduler"),
        CELL,
    )
    .with_device_classes(cell.of("device-classes"))
}

async fn placed(cell: &Cell, name: &str) -> Option<String> {
    let guest: Instance = cell.read("instances", name).await;
    scheduler(cell).reconcile(name, Some(&guest)).await.unwrap();
    cell.read::<InstanceSpec, InstanceStatus>("instances", name)
        .await
        .spec
        .node
}

#[tokio::test]
async fn a_guest_nobody_can_read_still_keeps_its_rival_off_its_node() {
    let cell = Cell::new();
    a_node(&cell, "a", 65536, false).await;
    a_node(&cell, "b", 8192, false).await;
    for (name, node) in [(GUEST, Some("a")), (RIVAL, None)] {
        let (mut spec, status) = guest(node);
        spec.placement_policy.anti_affinity_group = Some("db".into());
        cell.put("instances", name, spec, status).await;
    }
    cell.spoil("instances", GUEST, json!({ "vcpus": "two" }))
        .await;
    assert_eq!(placed(&cell, RIVAL).await.as_deref(), Some("b"));
}

/// Its machine gets no new guest, and the other machines do.
#[tokio::test]
async fn a_maintenance_window_nobody_can_read_closes_the_node_it_names() {
    use velstra_cloud_model::maintenance::{MaintenanceWindowSpec, MaintenanceWindowStatus};
    let cell = Cell::new();
    a_node(&cell, "a", 65536, false).await;
    a_node(&cell, "b", 8192, false).await;
    a_guest(&cell, RIVAL, None).await;
    let window = "maintenance-windows/w";
    let spec = MaintenanceWindowSpec {
        node: "a".into(),
        ..Default::default()
    };
    let status = MaintenanceWindowStatus::default();
    cell.put("maintenance-windows", window, spec, status).await;
    let spoil = json!({ "minutes": "sixty" });
    cell.spoil("maintenance-windows", window, spoil).await;
    let guest: Instance = cell.read("instances", RIVAL).await;
    scheduler(&cell)
        .with_maintenance(cell.of("maintenance-windows"))
        .reconcile(RIVAL, Some(&guest))
        .await
        .unwrap();
    let placed: Instance = cell.read("instances", RIVAL).await;
    assert_eq!(placed.spec.node.as_deref(), Some("b"));
}

#[tokio::test]
async fn a_guest_nobody_can_read_still_keeps_its_range_on_its_node() {
    let cell = Cell::new();
    for (id, memory) in [("a", 65536), ("b", 8192)] {
        a_node(&cell, id, memory, false).await;
        let mut node: Node = cell.read("nodes", &format!("nodes/{id}")).await;
        node.status.datapath = velstra_cloud_model::reconcile::LOCAL_NETWORK_DATAPATH.into();
        cell.of::<NodeSpec, NodeStatus>("nodes")
            .update(&node, &Writer::agent(id))
            .await
            .unwrap();
    }
    for (project, node) in [("p1", Some("a")), ("p2", None)] {
        let subnet = format!("projects/{project}/subnets/s");
        let port = format!("projects/{project}/ports/w");
        let range = SubnetSpec {
            cidr: "10.0.0.0/24".into(),
            ..Default::default()
        };
        cell.put("subnets", &subnet, range, SubnetStatus::default())
            .await;
        let wire = PortSpec {
            subnet,
            ..Default::default()
        };
        cell.put("ports", &port, wire, PortStatus::default()).await;
        let (mut spec, status) = guest(node);
        spec.ports = vec![port];
        let name = format!("projects/{project}/instances/g");
        cell.put("instances", &name, spec, status).await;
    }
    cell.spoil(
        "instances",
        "projects/p1/instances/g",
        json!({ "vcpus": "two" }),
    )
    .await;
    let node = placed(&cell, "projects/p2/instances/g").await;
    assert_eq!(node.as_deref(), Some("b"));
}

/// A class nobody asks for is no reason to place nothing.
#[tokio::test]
async fn a_device_class_nobody_can_read_stops_only_who_asks_for_it() {
    let cell = Cell::new();
    a_node(&cell, "a", 65536, false).await;
    cell.garble("device-classes", "device-classes/a100").await;
    let (mut spec, status) = guest(None);
    spec.devices = vec!["l4".into()];
    cell.put("instances", RIVAL, spec, status).await;
    let guest: Instance = cell.read("instances", RIVAL).await;
    scheduler(&cell)
        .reconcile(RIVAL, Some(&guest))
        .await
        .unwrap();
}

/// A pooled volume and what binds it to the guest.
async fn a_disk(cell: &Cell, pool: &str) -> &'static str {
    let volume = "projects/p1/volumes/data";
    let spec = VolumeSpec {
        pool: pool.into(),
        ..Default::default()
    };
    cell.put("volumes", volume, spec, VolumeStatus::default())
        .await;
    let name = "projects/p1/attachments/a1";
    let spec = AttachmentSpec {
        volume: volume.into(),
        instance: GUEST.into(),
        ..Default::default()
    };
    cell.put("attachments", name, spec, AttachmentStatus::default())
        .await;
    name
}

#[tokio::test]
async fn a_disk_opens_whatever_other_pool_cannot_be_read() {
    let cell = Cell::new();
    let ceiling = velstra_cloud_model::throttle::Limits {
        iops: 500,
        ..Default::default()
    };
    let spec = PoolSpec {
        volume_ceiling: ceiling,
        ..Default::default()
    };
    cell.put("pools", "pools/fast", spec, PoolStatus::default())
        .await;
    cell.garble("pools", "pools/other").await;
    let name = a_disk(&cell, "fast").await;
    let controller = AttachmentController::new(cell.of("attachments"), cell.of("volumes"))
        .with_pools(cell.of("pools"));
    // And its own as well, as long as that one says its ceiling and its node.
    for spoiled in [false, true] {
        if spoiled {
            cell.spoil("pools", "pools/fast", json!({ "labels": 7 }))
                .await;
        }
        for _ in 0..3 {
            let attachment = cell.read("attachments", name).await;
            controller.reconcile(name, Some(&attachment)).await.unwrap();
        }
        let attachment: Attachment = cell.read("attachments", name).await;
        assert_eq!(attachment.spec.limits, ceiling);
    }
}

#[tokio::test]
async fn a_disk_that_is_not_open_waits_for_its_own_pool() {
    let cell = Cell::new();
    cell.garble("pools", "pools/fast").await;
    let name = a_disk(&cell, "fast").await;
    let controller = AttachmentController::new(cell.of("attachments"), cell.of("volumes"))
        .with_pools(cell.of("pools"));
    let mut stopped = Vec::new();
    for _ in 0..3 {
        let attachment: Attachment = cell.read("attachments", name).await;
        assert_eq!(attachment.spec.at, "", "opened without its ceiling");
        let done = controller.reconcile(name, Some(&attachment)).await;
        stopped.extend(done.err().map(|why| why.to_string()));
    }
    assert!(stopped.iter().any(|why| why.contains("pools/fast")));
}

/// Which node alone reaches the pool is as much a part of opening it. A disk that is
/// open keeps what was said of it.
#[tokio::test]
async fn a_disk_waits_while_its_pool_does_not_say_which_node_reaches_it() {
    for is_open in [false, true] {
        let cell = Cell::new();
        let spec = PoolSpec {
            node: "a".into(),
            ..Default::default()
        };
        cell.put("pools", "pools/fast", spec, PoolStatus::default())
            .await;
        let name = a_disk(&cell, "fast").await;
        let volumes: TypedStore<VolumeSpec, VolumeStatus> = cell.of("volumes");
        let volume = "projects/p1/volumes/data";
        let mut placed = volumes.get(volume).await.unwrap().unwrap();
        placed.status.at = Some("/pool/data".into());
        let agent = Writer::agent("fast");
        volumes.update(&placed, &agent).await.unwrap();
        let controller = AttachmentController::new(cell.of("attachments"), cell.of("volumes"))
            .with_pools(cell.of("pools"));
        let mut stopped = Vec::new();
        for spoiled in [!is_open, true] {
            if spoiled {
                cell.spoil("pools", "pools/fast", json!({ "node": 7 }))
                    .await;
            }
            for _ in 0..3 {
                let attachment: Attachment = cell.read("attachments", name).await;
                let done = controller.reconcile(name, Some(&attachment)).await;
                stopped.extend(done.err().map(|why| why.to_string()));
            }
        }
        let attachment: Attachment = cell.read("attachments", name).await;
        let only_on = attachment.spec.only_on.map(|only_on| only_on.node);
        assert_eq!(only_on.as_deref(), is_open.then_some("a"));
        assert_eq!(attachment.spec.at.is_empty(), !is_open);
        assert_eq!(stopped.is_empty(), is_open, "{stopped:?}");
        assert!(stopped.iter().all(|why| why.contains("pools/fast")));
    }
}

#[tokio::test]
async fn another_guest_nobody_can_read_stops_nobodys_disks_and_keeps_its_own() {
    let cell = Cell::new();
    a_guest(&cell, GUEST, Some("a")).await;
    cell.spoil("instances", GUEST, json!({ "vcpus": "two" }))
        .await;
    let name = a_disk(&cell, "").await;
    let attachments: TypedStore<AttachmentSpec, AttachmentStatus> = cell.of("attachments");
    let mut attachment = attachments.get(name).await.unwrap().unwrap();
    attachment
        .meta
        .labels
        .insert(MINTED_FOR.into(), GUEST.into());
    attachments
        .update(&attachment, &Writer::controller("test"))
        .await
        .unwrap();
    let (mut spec, status) = guest(Some("a"));
    spec.volumes = vec!["projects/p1/volumes/mine".into()];
    cell.put("instances", RIVAL, spec, status).await;
    let controller = DiskController::new(cell.of("attachments"), cell.of("instances"));
    for _ in 0..3 {
        let other: Instance = cell.read("instances", RIVAL).await;
        controller.reconcile(RIVAL, Some(&other)).await.unwrap();
    }
    let all = attachments.list().await.unwrap();
    assert!(
        all.iter()
            .any(|a| a.spec.instance == RIVAL && a.spec.volume.ends_with("/mine")),
        "{all:?}"
    );
    let kept = attachments
        .get(name)
        .await
        .unwrap()
        .expect("it was removed");
    assert!(!kept.meta.is_deleting());
}

/// `spoiled` holds an address in the subnet. A floating IP and a load balancer
/// both ask for one.
#[tokio::test]
async fn an_address_an_unreadable_object_holds_is_given_to_nothing_else() {
    for told in [true, false] {
        let cell = Cell::new();
        a_subnet(&cell).await;
        let held = PortSpec {
            subnet: SUBNET.into(),
            address: Some("10.0.0.2".into()),
            ..Default::default()
        };
        let holder = "projects/p2/ports/holder";
        cell.put("ports", holder, held, PortStatus::default()).await;
        let spoil = match told {
            true => json!({ "mac": 7 }),
            false => json!({ "address": 7 }),
        };
        cell.spoil("ports", holder, spoil).await;
        let expected = told.then_some("10.0.0.3");

        let fip = "projects/p1/floatingips/f";
        let spec = FloatingIpSpec {
            subnet: SUBNET.into(),
            ..Default::default()
        };
        cell.put("floatingips", fip, spec, FloatingIpStatus::default())
            .await;
        let floating = FloatingIpController::new(
            cell.0.clone(),
            CELL,
            cell.of("floatingips"),
            cell.of("subnets"),
            cell.of("ports"),
            cell.of("load-balancers"),
            None,
        );
        for _ in 0..3 {
            let now = cell.read("floatingips", fip).await;
            let _ = floating.reconcile(fip, Some(&now)).await;
        }
        let after: FloatingIp = cell.read("floatingips", fip).await;
        assert_eq!(after.spec.address.as_deref(), expected);
        cell.of::<FloatingIpSpec, FloatingIpStatus>("floatingips")
            .delete_unreadable(fip)
            .await
            .unwrap();

        let name = "projects/p1/load-balancers/l";
        let spec = LoadBalancerSpec {
            subnet: SUBNET.into(),
            network: "projects/p1/networks/n1".into(),
            ..Default::default()
        };
        cell.put("load-balancers", name, spec, LoadBalancerStatus::default())
            .await;
        let controller = balancers(&cell);
        for _ in 0..3 {
            let now = cell.read("load-balancers", name).await;
            let _ = controller.reconcile(name, Some(&now)).await;
        }
        let after: Resource<LoadBalancerSpec, LoadBalancerStatus> =
            cell.read("load-balancers", name).await;
        assert_eq!(after.spec.vip.as_deref(), expected);
    }
}

fn balancers(cell: &Cell) -> LoadBalancerController {
    LoadBalancerController::new(
        cell.0.clone(),
        CELL,
        cell.of("load-balancers"),
        cell.of("networks"),
        cell.of("subnets"),
        cell.of("ports"),
        cell.of("nodes"),
        cell.of("floatingips"),
        None,
    )
}

#[tokio::test]
async fn a_balancer_is_not_said_to_be_dead_because_its_node_cannot_be_read() {
    let name = "projects/p1/load-balancers/l";
    for told in [true, false] {
        let cell = Cell::new();
        a_subnet(&cell).await;
        let spec = LoadBalancerSpec {
            subnet: SUBNET.into(),
            network: "projects/p1/networks/n1".into(),
            vip: Some("10.0.0.50".into()),
            listeners: vec![Listener {
                protocol: Protocol::Tcp,
                port: 443,
                member_port: 0,
            }],
            ..Default::default()
        };
        cell.put("load-balancers", name, spec, LoadBalancerStatus::default())
            .await;
        let status = NodeStatus {
            balancers: vec![name.into()],
            ..Default::default()
        };
        cell.put("nodes", "nodes/a", NodeSpec::default(), status)
            .await;
        if told {
            cell.spoil("nodes", "nodes/a", json!({ "labels": 7 })).await;
        } else {
            cell.garble("nodes", "nodes/a").await;
        }
        let controller = balancers(&cell);
        for _ in 0..4 {
            let now = cell.read("load-balancers", name).await;
            controller.reconcile(name, Some(&now)).await.unwrap();
        }
        let after: Resource<LoadBalancerSpec, LoadBalancerStatus> =
            cell.read("load-balancers", name).await;
        let said = condition(&after.status.conditions, "Ready").map(|c| c.reason.as_str());
        match told {
            true => assert_eq!(said, Some("Served")),
            false => assert_ne!(said, Some("NoDataPlane")),
        }
    }
}

#[tokio::test]
async fn an_operation_on_a_group_waits_for_a_port_nobody_can_read() {
    let cell = Cell::new();
    let group = "projects/p1/security-groups/web";
    cell.put(
        "security-groups",
        group,
        SecurityGroupSpec::default(),
        SecurityGroupStatus::default(),
    )
    .await;
    let port = "projects/p1/ports/w1";
    let spec = PortSpec {
        security_groups: vec![group.into()],
        ..Default::default()
    };
    let status = PortStatus {
        node: Some("a".into()),
        ..Default::default()
    };
    cell.put("ports", port, spec, status).await;
    cell.spoil("ports", port, json!({ "mac": 7 })).await;
    let name = "operations/o1";
    let spec = OperationSpec {
        target: group.into(),
        ..Default::default()
    };
    cell.put("operations", name, spec, OperationStatus::default())
        .await;
    let controller = OperationsController::new(
        cell.0.clone(),
        StatusWriter::new(cell.0.clone(), CELL, "operations", "operation"),
        CELL,
    );
    let operation: Operation = cell.read("operations", name).await;
    controller.reconcile(name, Some(&operation)).await.unwrap();
    let after: Operation = cell.read("operations", name).await;
    assert!(!after.status.done, "{:?}", after.status);
}

#[tokio::test]
async fn a_project_is_charged_for_a_guest_nobody_can_read() {
    let cell = Cell::new();
    let project = "projects/p1";
    cell.put(
        "projects",
        project,
        ProjectSpec::default(),
        ProjectStatus::default(),
    )
    .await;
    a_guest(&cell, GUEST, Some("a")).await;
    cell.spoil("instances", GUEST, json!({ "console": 7 }))
        .await;
    fn cached<S, T>(cell: &Cell, kind: &'static str) -> Cached<S, T>
    where
        S: serde::Serialize
            + serde::de::DeserializeOwned
            + PartialEq
            + Clone
            + Send
            + Sync
            + 'static,
        T: serde::Serialize
            + serde::de::DeserializeOwned
            + PartialEq
            + Clone
            + Observed
            + Send
            + Sync
            + 'static,
    {
        Cached::start(cell.of(kind), cell.0.clone(), prefix_for(CELL, kind))
    }
    let quota = QuotaController::new(
        cached(&cell, "instances"),
        cached(&cell, "volumes"),
        cached(&cell, "floatingips"),
        cached(&cell, "load-balancers"),
        cached(&cell, "snapshots"),
        cached(&cell, "backups"),
        StatusWriter::new(cell.0.clone(), CELL, "projects", "quota"),
        CELL,
    );
    let now: Project = cell.read("projects", project).await;
    quota.reconcile(project, Some(&now)).await.unwrap();
    let used = cell
        .read::<ProjectSpec, ProjectStatus>("projects", project)
        .await
        .status
        .used;
    assert_eq!((used.instances, used.vcpus, used.memory_mib), (1, 2, 1024));
}

#[tokio::test]
async fn a_guest_an_unreadable_migration_may_be_moving_is_not_sent_twice() {
    for unread in [false, true] {
        let cell = Cell::new();
        a_node(&cell, "a", 65536, true).await;
        a_node(&cell, "b", 65536, false).await;
        a_guest_that_can_move(&cell).await;
        if unread {
            cell.garble("migrations", "projects/p1/migrations/m").await;
        }
        let begun = evacuated(&cell).await.len();
        assert_eq!(begun, usize::from(!unread), "unread: {unread}");
    }
}

/// No guest is sent to its machine either, though that is the emptiest.
#[tokio::test]
async fn an_evacuation_leaves_out_the_node_a_window_nobody_can_read_names() {
    use velstra_cloud_model::maintenance::{MaintenanceWindowSpec, MaintenanceWindowStatus};
    let cell = Cell::new();
    a_node(&cell, "a", 8192, true).await;
    a_node(&cell, "b", 65536, false).await;
    a_node(&cell, "c", 8192, false).await;
    a_guest_that_can_move(&cell).await;
    let window = "maintenance-windows/w";
    let spec = MaintenanceWindowSpec {
        node: "b".into(),
        ..Default::default()
    };
    let status = MaintenanceWindowStatus::default();
    cell.put("maintenance-windows", window, spec, status).await;
    let spoil = json!({ "minutes": "sixty" });
    cell.spoil("maintenance-windows", window, spoil).await;
    assert_eq!(evacuated(&cell).await, ["c"]);
}

/// On node `a`, with its image on every machine.
async fn a_guest_that_can_move(cell: &Cell) {
    let (mut spec, mut status) = guest(Some("a"));
    spec.image = "images/debian".into();
    status.hypervisor = Some(velstra_cloud_model::hypervisor::GuestHypervisor {
        version: "11.1.2".into(),
        machine_type: "pc-i440fx-11.1".into(),
    });
    status.cpu = Some(velstra_cloud_model::cpu::GuestCpu {
        model: "host".into(),
        arch: "x86_64".into(),
        flags: ["sse4_2".to_string()].into(),
    });
    status.observed_generation = 1;
    cell.put("instances", GUEST, spec, status).await;
    let image = ImageSpec {
        digest: format!("sha256:{}", "a".repeat(64)),
        ..Default::default()
    };
    cell.put("images", "images/debian", image, ImageStatus::default())
        .await;
}

/// Where the guests of node `a` are sent when it is emptied.
async fn evacuated(cell: &Cell) -> Vec<String> {
    let controller = EvacuationController::new(
        cell.of("instances"),
        cell.of("nodes"),
        cell.of("migrations"),
    )
    .with_maintenance(cell.of("maintenance-windows"));
    let node: Node = cell.read("nodes", "nodes/a").await;
    controller.reconcile("nodes/a", Some(&node)).await.unwrap();
    let migrations: TypedStore<MigrationSpec, MigrationStatus> = cell.of("migrations");
    let asked = migrations.list().await.unwrap();
    asked.into_iter().map(|m| m.spec.to_node).collect()
}

struct Sums(std::sync::Mutex<String>);

impl Fetch for Sums {
    fn text(&self, _url: &str) -> impl std::future::Future<Output = Result<String, String>> + Send {
        let body = self.0.lock().unwrap().clone();
        async move { Ok(body) }
    }
}

/// A volume that says what it was made from keeps that image and no other. One
/// that does not keeps them all, and the source says so.
#[tokio::test]
async fn the_image_of_a_volume_nobody_can_read_stays() {
    for told in [true, false] {
        let cell = Cell::new();
        let name = "image-sources/debian";
        let spec = ImageSourceSpec {
            family: "debian-13".into(),
            url: "http://cloud.example/debian.qcow2".into(),
            checksums: "https://cloud.example/SHA256SUMS".into(),
            keep: 1,
            ..Default::default()
        };
        cell.put("image-sources", name, spec, ImageSourceStatus::default())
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
        let image = |digit: &str| format!("images/sha256-{}", digit.repeat(64));
        let volume = "projects/p1/volumes/data";
        let spec = VolumeSpec {
            source_image: Some(image("a")),
            ..Default::default()
        };
        cell.put("volumes", volume, spec, VolumeStatus::default())
            .await;
        let spoil = match told {
            true => json!({ "size_gib": "much" }),
            false => json!({ "source_image": 7 }),
        };
        cell.spoil("volumes", volume, spoil).await;
        for digit in ["a", "b", "c"] {
            *sums.0.lock().unwrap() = format!("{}  debian.qcow2\n", digit.repeat(64));
            let mut source: Resource<ImageSourceSpec, ImageSourceStatus> =
                cell.read("image-sources", name).await;
            source.status.last_checked = Default::default();
            controller.reconcile(name, Some(&source)).await.unwrap();
        }
        let images: TypedStore<ImageSpec, ImageStatus> = cell.of("images");
        let mut left: Vec<String> = images
            .list()
            .await
            .unwrap()
            .iter()
            .map(|i| i.meta.name.to_string())
            .collect();
        left.sort();
        let source: Resource<ImageSourceSpec, ImageSourceStatus> =
            cell.read("image-sources", name).await;
        let said = format!("{:?}", source.status.conditions);
        if told {
            assert_eq!(left, [image("a"), image("c")]);
        } else {
            assert_eq!(left, [image("a"), image("b"), image("c")]);
            assert!(said.contains(volume), "{said}");
        }
    }
}
