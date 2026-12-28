//! One object nobody can read, and everything that has nothing to do with it.
//!
//! The rule is `velstra_cloud_model::unread`: it counts as present for what
//! would be taken from it, and it stops only what depends on it. Every test here
//! has the harder half of it as well: the agent was restarted, and has never
//! been able to read the object.

mod common;

use std::time::Duration;

use common::{scene::*, *};
use serde_json::json;
use velstra_cloud_model::{
    access::Writer,
    meta::Timestamp,
    migration::{MigrationMode, MigrationStatus},
    resources::{Port, PortSpec, PortStatus},
    security::Remote,
};
use velstra_cloud_nodeagent::{Agent, Fault, Vmm};

const ELSEWHERE: &str = "node-b";
const MOVE: &str = "projects/p1/migrations/m1";
/// Another tenant on the same node.
const THEIR_GROUP: &str = "projects/p2/security-groups/web";
const THEIR_PORT: &str = "projects/p2/ports/theirs";
const THEIR_GUEST: &str = "projects/p2/instances/theirs";

/// The last ruleset the node wrote for `table`, or nothing if it wrote none.
fn table(done: &str, table: &str) -> String {
    let from = done.rfind(&format!("\ntable {table} {{"));
    from.map_or(String::new(), |at| {
        let rest = &done[at + 1..];
        rest[..rest.find("\n}").map_or(rest.len(), |end| end + 2)].to_string()
    })
}

fn filter(done: &str) -> String {
    table(done, "inet velstra-filter")
}

/// What the jump into a guest's chain looks like.
fn judged(address: &str) -> String {
    format!("ip daddr {address} jump")
}

async fn settle(agent: &Agent) {
    for _ in 0..3 {
        agent.resync().await;
    }
}

/// The guest is another node's, and not on this machine any more.
async fn give_away(cell: &Cell, guest: &str) {
    reassign_instance(&cell.store, guest, ELSEWHERE).await;
    let store = instances(&cell.store);
    let mut moved = store.get(guest).await.unwrap().unwrap();
    moved.status.node = None;
    store.update(&moved, &Writer::agent(NODE)).await.unwrap();
    cell.vmm.vanish(guest);
}

async fn another_tenant_starts_a_guest(cell: &Cell) {
    create_security_group(
        &cell.store,
        THEIR_GROUP,
        vec![https_from(Remote::Cidr("198.51.100.0/24".into()))],
    )
    .await;
    create_port_in_groups(&cell.store, THEIR_PORT, "10.0.0.7", NODE, &[THEIR_GROUP]).await;
    create_instance(
        &cell.store,
        THEIR_GUEST,
        Some(NODE),
        Some(NODE),
        &[THEIR_PORT],
    )
    .await;
}

/// One tenant's unreadable port, group or address is that tenant's: for the
/// others new guests start and rules change.
#[tokio::test]
async fn an_unreadable_object_of_one_tenant_does_not_stop_the_others() {
    for (kind, name) in [
        ("ports", PORT),
        ("security-groups", GROUP),
        ("floatingips", "projects/p1/floatingips/f1"),
        ("instances", GUEST),
        ("load-balancers", "projects/p1/load-balancers/lb"),
    ] {
        let cell = Cell::new().await;
        let machine = Machine::new(&format!("tenants-{kind}"));
        first_hop_agent(&cell, &machine).resync().await;
        let before = filter(&machine.done());
        assert!(before.contains(&judged("203.0.113.7")), "{before}");

        cell.garble(kind, name).await;
        another_tenant_starts_a_guest(&cell).await;
        let agent = first_hop_agent(&cell, &machine);
        settle(&agent).await;
        assert!(cell.vmm.is_running(THEIR_GUEST), "{name} stopped it");
        let done = machine.done();
        let now = filter(&done);
        assert!(now.contains(&judged("10.0.0.7")), "{name}:\n{now}");
        assert!(now.contains("198.51.100.0/24"), "{name}:\n{now}");
        // And the guest it is about has what it had.
        for own in [judged("10.0.0.5"), judged("203.0.113.7")] {
            assert!(now.contains(&own), "{name} lost {own}:\n{now}");
        }
        assert!(
            now.contains("    tcp dport 443 counter return"),
            "{name}:\n{now}"
        );
        assert!(done.contains("ip saddr 10.0.0.0/24"), "{name}:\n{done}");
        assert!(
            done.contains("route replace 203.0.113.7/32"),
            "{name}:\n{done}"
        );
        assert!(
            done.contains("addr replace 169.254.1.1/32"),
            "{name}:\n{done}"
        );
        assert!(cell.vmm.is_running(GUEST) && cell.datapath.is_programmed(PORT));

        // A rule the other tenant takes away is gone at once.
        let groups = security_groups(&cell.store);
        let mut group = groups.get(THEIR_GROUP).await.unwrap().unwrap();
        group.spec.rules = vec![https_from(Remote::Cidr("192.0.2.0/24".into()))];
        group.meta.generation += 1;
        groups
            .update(&group, &Writer::controller("test"))
            .await
            .unwrap();
        agent.resync().await;
        let now = filter(&machine.done());
        assert!(now.contains("192.0.2.0/24"), "{name}:\n{now}");
        assert!(!now.contains("198.51.100.0/24"), "{name}:\n{now}");
    }
}

/// What can still be read of it is used, and nothing waits.
#[tokio::test]
async fn an_address_that_still_says_whose_it_is_guards_and_is_routed() {
    let cell = Cell::new().await;
    let machine = Machine::new("made-out");
    let fip = "projects/p1/floatingips/f1";
    cell.spoil("floatingips", fip, json!({ "instance": 7 }))
        .await;
    let agent = first_hop_agent(&cell, &machine);
    settle(&agent).await;
    let done = machine.done();
    assert!(cell.vmm.is_running(GUEST));
    assert!(filter(&done).contains(&judged("203.0.113.7")), "{done}");
    assert!(done.contains("route replace 203.0.113.7/32"), "{done}");
}

/// A guest that has never had a wire waits for it, and its neighbour does not.
#[tokio::test]
async fn a_new_guest_waits_for_an_address_that_may_be_its_own() {
    let cell = Cell::new().await;
    let machine = Machine::new("doubted");
    let fip = "projects/p1/floatingips/f1";
    cell.add_second_guest().await;
    cell.spoil("floatingips", fip, json!({ "address": 7 }))
        .await;
    let agent = first_hop_agent(&cell, &machine);
    settle(&agent).await;
    assert!(!cell.vmm.is_running(GUEST) && !cell.datapath.is_programmed(PORT));
    assert!(cell.vmm.is_running(OTHER));
    let stored = read_instance(&cell.store, GUEST).await;
    let said = condition(&stored.status.conditions, "HostActions");
    assert!(said.message.contains(fip), "{said:?}");
}

/// The scheduler gives out what this machine does not count as taken.
#[tokio::test]
async fn a_guest_nobody_can_read_still_takes_its_room_and_its_devices() {
    let cell = Cell::new().await;
    let gpu = |address: &str| velstra_cloud_model::pci::PciDevice {
        address: address.into(),
        iommu_group: Some(1),
        ..Default::default()
    };
    let vmm = velstra_cloud_nodeagent::FakeVmm::new()
        .with_pci_devices(vec![gpu("0000:01:00.0"), gpu("0000:02:00.0")]);
    let agent = |cell: &Cell| node_agent(cell.flaky.clone(), NODE, &vmm, &cell.datapath);
    settle(&agent(&cell)).await;
    let allocated = read_node(&cell.store, NODE).await.status.allocated;
    assert_eq!((allocated.vcpus, allocated.memory_mib), (2, 2048));

    let mut guest = read_instance(&cell.store, GUEST).await;
    guest.status.devices = vec!["0000:01:00.0".into()];
    instances(&cell.store)
        .update(&guest, &Writer::agent(NODE))
        .await
        .unwrap();
    cell.spoil("instances", GUEST, json!({ "console": "loud" }))
        .await;
    settle(&agent(&cell)).await;
    let status = read_node(&cell.store, NODE).await.status;
    assert_eq!(status.allocated, allocated);
    let held: Vec<bool> = status
        .pci_devices
        .iter()
        .map(|d| d.state == velstra_cloud_model::pci::DeviceUse::Free)
        .collect();
    assert_eq!(held, [false, true]);
}

/// Which ports are held, and because of what, is said on the node.
#[tokio::test]
async fn the_node_names_the_ports_it_cannot_judge() {
    let cell = Cell::new().await;
    let machine = Machine::new("named");
    first_hop_agent(&cell, &machine).resync().await;
    cell.garble("security-groups", FRIENDS).await;
    let agent = first_hop_agent(&cell, &machine);
    settle(&agent).await;
    let said = node_condition(&cell).await.expect("it is said on the node");
    assert!(
        said.message.contains(PORT) && said.message.contains(FRIENDS),
        "{said:?}"
    );
}

/// A wire somebody finds and nobody recorded is no reason to leave it open.
#[tokio::test]
async fn a_wire_nothing_was_ever_put_in_front_of_is_closed() {
    let cell = Cell::new().await;
    let machine = Machine::new("closed");
    let agent = first_hop_agent(&cell, &machine);
    settle(&agent).await;
    cell.add_second_guest().await;
    // Made by an agent that stopped before it wrote the table.
    cell.agent().resync().await;
    assert!(cell.datapath.is_programmed(OTHER_PORT));
    cell.garble("ports", OTHER_PORT).await;
    machine.done();
    settle(&first_hop_agent(&cell, &machine)).await;
    let claims = table(&machine.done(), "bridge velstra-antispoof");
    let shut = claims.matches("counter drop").count();
    assert!(claims.contains("chain closed"), "{claims}");
    assert!(claims.contains("claim-") && shut >= 3, "{claims}");
}

/// Nobody has a say in what crosses the wire of a port that is not there. While a
/// guest names the port it may only be on its way here, and keeps what it had.
#[tokio::test]
async fn a_wire_whose_port_is_gone_is_closed_unless_a_guest_names_it() {
    let cell = Cell::new().await;
    let machine = Machine::new("gone");
    let agent = first_hop_agent(&cell, &machine);
    settle(&agent).await;
    cell.add_second_guest().await;
    settle(&agent).await;
    machine.done();
    for port in [PORT, OTHER_PORT] {
        ports(&cell.store).delete_unreadable(port).await.unwrap();
    }
    let guests = instances(&cell.store);
    guests.delete_unreadable(OTHER).await.unwrap();
    first_hop_agent(&cell, &machine).resync().await;
    let done = machine.done();
    let claims = table(&done, "bridge velstra-antispoof");
    assert!(claims.contains("chain closed"), "{claims}");
    assert_eq!(claims.matches("oifname").count(), 1, "{claims}");
    assert!(claims.contains("ip saddr 10.0.0.5"), "{claims}");
    assert!(filter(&done).contains(&judged("10.0.0.5")));
    // And that it does is said, on the node.
    let said = node_condition(&cell).await.expect("it is said on the node");
    assert_eq!(said.reason, "PortsHeld");
    assert!(said.message.contains(PORT), "{said:?}");
    assert!(!said.message.contains(OTHER_PORT), "{said:?}");
}

/// The first pass after an upgrade: there is a table, and nobody has written
/// down what is in it.
#[tokio::test]
async fn a_table_nobody_recorded_is_left_until_every_port_can_be_judged() {
    let cell = Cell::new().await;
    let machine = Machine::new("unrecorded");
    first_hop_agent(&cell, &machine).resync().await;
    machine.done();
    std::fs::remove_file(machine.dir.join("in-force.json")).unwrap();
    let good = cell.garble("ports", PORT).await;
    let agent = first_hop_agent(&cell, &machine);
    settle(&agent).await;
    assert_eq!(filter(&machine.done()), "");
    cell.overwrite("ports", PORT, good).await;
    agent.resync().await;
    assert!(filter(&machine.done()).contains(&judged("10.0.0.5")));
}

/// A guest that boots from a volume has no disk of its own on the node, and is
/// there all the same.
#[tokio::test]
async fn the_wire_of_a_guest_nobody_can_read_stays_whatever_it_boots_from() {
    let cell = Cell::new().await;
    cell.agent().resync().await;
    // As a guest from a volume looks: running, and no disk here.
    cell.vmm.start_detached_elsewhere(GUEST);
    cell.garble("instances", GUEST).await;
    settle(&cell.agent()).await;
    assert!(cell.datapath.is_programmed(PORT));
    assert!(cell.vmm.is_running(GUEST));
}

/// And only its wires: one that says which they are does not keep the others.
#[tokio::test]
async fn an_unreadable_guest_keeps_the_ports_it_names_and_no_others() {
    let cell = Cell::new().await;
    cell.add_second_guest().await;
    cell.agent().resync().await;
    let garbled = cell.spoil("instances", GUEST, json!({ "vcpus": "two" }));
    garbled.await;
    // The other guest is given to another node, and its wire has to go.
    give_away(&cell, OTHER).await;
    settle(&cell.agent()).await;
    assert!(cell.datapath.is_programmed(PORT));
    assert!(!cell.datapath.is_programmed(OTHER_PORT));
}

/// The copy of an object that cannot be read any more says what was true once.
/// The guest may have been given to another node since.
#[tokio::test]
async fn nothing_is_started_from_what_was_last_known_of_a_guest() {
    let cell = Cell::new().await;
    let agent = cell.agent();
    settle(&agent).await;
    let starts = cell.vmm.count(Fault::Start, GUEST);
    cell.garble("instances", GUEST).await;
    cell.vmm.vanish(GUEST);
    settle(&agent).await;
    assert_eq!(cell.vmm.count(Fault::Start, GUEST), starts);
    assert!(cell.datapath.is_programmed(PORT));
}

/// Nor while a migration of it cannot be read: it may be running where that
/// migration sent it.
#[tokio::test]
async fn nothing_is_started_while_a_migration_of_the_guest_cannot_be_read() {
    for restarted in [false, true] {
        for (spoiled, theirs) in [
            (json!({ "mode": 7 }), true),
            (json!({ "instance": 7 }), false),
        ] {
            let cell = Cell::new().await;
            cell.add_second_guest().await;
            let mut agent = cell.agent();
            settle(&agent).await;
            create_migration(
                &cell.store,
                MOVE,
                GUEST,
                NODE,
                ELSEWHERE,
                MigrationMode::Live,
                MigrationStatus::default(),
            )
            .await;
            cell.spoil("migrations", MOVE, spoiled).await;
            if restarted {
                agent = cell.agent();
            }
            let starts = |guest: &str| cell.vmm.count(Fault::Start, guest);
            let before = (starts(GUEST), starts(OTHER));
            cell.vmm.vanish(GUEST);
            cell.vmm.vanish(OTHER);
            settle(&agent).await;
            assert_eq!(starts(GUEST), before.0, "restarted: {restarted}");
            // Its neighbour is started again, unless it may be the one.
            assert_eq!(starts(OTHER) > before.1, theirs, "restarted: {restarted}");
        }
    }
}

/// A guest on its way here gets its wire together with what stands in front of
/// it, or not yet.
#[tokio::test]
async fn an_arriving_guest_gets_no_wire_before_it_can_be_guarded() {
    for (kind, name) in [
        ("security-groups", GROUP),
        ("floatingips", "projects/p1/floatingips/f1"),
    ] {
        let cell = Cell::new().await;
        create_port_in_groups(&cell.store, OTHER_PORT, "10.0.0.6", ELSEWHERE, &[GROUP]).await;
        create_instance(
            &cell.store,
            OTHER,
            Some(ELSEWHERE),
            Some(ELSEWHERE),
            &[OTHER_PORT],
        )
        .await;
        // On storage both nodes mount.
        let made = cell.vmm.create_disk(OTHER, 10, "", Default::default());
        made.await.unwrap();
        let machine = Machine::new(&format!("arriving-{kind}"));
        first_hop_agent(&cell, &machine).resync().await;
        let good = cell.garble(kind, name).await;
        create_migration(
            &cell.store,
            MOVE,
            OTHER,
            ELSEWHERE,
            NODE,
            MigrationMode::Live,
            MigrationStatus::default(),
        )
        .await;
        let agent = first_hop_agent(&cell, &machine);
        settle(&agent).await;
        assert!(!cell.datapath.is_programmed(OTHER_PORT), "{name}");
        let stored = read_migration(&cell.store, MOVE).await;
        let said = condition(&stored.status.conditions, "HostActions");
        assert!(said.message.contains(name), "{said:?}");

        cell.overwrite(kind, name, good).await;
        machine.done();
        settle(&agent).await;
        assert!(cell.datapath.is_programmed(OTHER_PORT), "{name}");
        // Before it is this node's to report on.
        let port = read_port(&cell.store, OTHER_PORT).await;
        assert_eq!(port.status.node.as_deref(), Some(ELSEWHERE));
        let now = filter(&machine.done());
        assert!(now.contains(&judged("10.0.0.6")), "{now}");
    }
}

/// One balancer nobody can read may be on any address of its subnet. The other
/// subnets have nothing to do with it.
#[tokio::test]
async fn a_balancer_that_says_where_it_is_keeps_its_address() {
    let cell = Cell::new().await;
    let machine = Machine::new("balancer");
    let lb = "projects/p1/load-balancers/lb";
    cell.spoil("load-balancers", lb, json!({ "listeners": 7 }))
        .await;
    settle(&first_hop_agent(&cell, &machine)).await;
    let done = machine.done();
    assert!(done.contains("addr replace 10.0.0.9/32"), "{done}");
}

/// It counts for what is of its own project. One that says it is on something of
/// another project does nothing there, as when it can be read.
#[tokio::test]
async fn an_unreadable_address_of_another_project_is_left_alone() {
    let cell = Cell::new().await;
    let machine = Machine::new("strangers");
    let stored = async |kind: &str, id: &str, spec: serde_json::Value| {
        let name = format!("projects/p2/{kind}/{id}");
        let bytes = serde_json::to_vec(&json!({ "spec": spec })).unwrap();
        let key = velstra_cloud_store::key_for(CELL, kind, &name);
        let absent = velstra_cloud_store::Expect::Absent;
        cell.store.put(&key, bytes, absent).await.unwrap();
    };
    let subnet = "projects/p1/subnets/s1";
    let on_ours = json!({ "subnet": subnet, "vip": "10.0.0.99" });
    stored("load-balancers", "says-it", on_ours).await;
    let somewhere = json!({ "subnet": subnet, "vip": 7 });
    stored("load-balancers", "does-not", somewhere).await;
    let to_our_port = |address| json!({ "subnet": PUBLIC, "port": PORT, "address": address, "delivery": "Routed" });
    stored("floatingips", "says-it", to_our_port(json!("203.0.113.99"))).await;
    stored("floatingips", "does-not", to_our_port(json!(7))).await;

    settle(&first_hop_agent(&cell, &machine)).await;
    let done = machine.done();
    assert!(!done.contains("10.0.0.99"), "{done}");
    assert!(!done.contains("203.0.113.99"), "{done}");
    // The guest does not wait for it, and has what is its own.
    assert!(cell.vmm.is_running(GUEST), "{done}");
    for own in ["addr replace 10.0.0.9/32", "route replace 203.0.113.7/32"] {
        assert!(done.contains(own), "{done}");
    }
}

/// Where every node reaches the guests' directory, each sees all of them, and
/// keeps only the wires of its own.
#[tokio::test]
async fn another_nodes_guest_does_not_keep_this_nodes_wires() {
    let cell = Cell::new().await;
    create_port_in_groups(&cell.store, OTHER_PORT, "10.0.0.6", ELSEWHERE, &[GROUP]).await;
    create_instance(
        &cell.store,
        OTHER,
        Some(ELSEWHERE),
        Some(ELSEWHERE),
        &[OTHER_PORT],
    )
    .await;
    // As the API answers it: with this node's own share.
    let agent = api_shaped_agent(cell.store.clone(), NODE, &cell.vmm, &cell.datapath);
    settle(&agent).await;
    cell.vmm.start_detached(OTHER);
    settle(&agent).await;
    // This node's own guest is given away. Its wire stays with nobody on it,
    // and the address is another guest's by then.
    give_away(&cell, GUEST).await;
    settle(&agent).await;
    agent.pretend_doubts_are_over();
    settle(&agent).await;
    assert!(
        !cell.datapath.is_programmed(PORT),
        "a wire for nobody stayed"
    );
    assert!(
        cell.vmm.is_running(OTHER),
        "another node's guest was stopped"
    );
}

fn port_of(node: &str) -> Port {
    Port::new(
        meta("projects/p1/ports/x"),
        PortSpec {
            node: Some(node.into()),
            ..Default::default()
        },
        PortStatus::default(),
    )
}

/// What says that it is another node's stops nothing here.
#[tokio::test]
async fn an_unreadable_object_of_another_node_is_not_this_nodes_business() {
    let cell = Cell::new().await;
    ports(&cell.store)
        .create(&port_of(ELSEWHERE), &Writer::controller("test"))
        .await
        .unwrap();
    cell.spoil("ports", "projects/p1/ports/x", json!({ "address": 7 }))
        .await;
    let agent = cell.agent();
    settle(&agent).await;
    assert!(
        node_condition(&cell)
            .await
            .is_none_or(|c| c.reason != "ObjectsUnreadable")
    );
}

// ---- the deadline by which a node stops its guests -----------------------

async fn a_fencing_cell() -> Cell {
    let cell = Cell::new().await;
    let mut node = read_node(&cell.store, NODE).await;
    node.spec.fence_after_s = 60;
    node.meta.generation += 1;
    nodes(&cell.store)
        .update(&node, &Writer::controller("test"))
        .await
        .unwrap();
    cell
}

/// The node counts from just before it sent the heartbeat the store took, so not
/// from later than the control plane, which counts from the time in it.
#[tokio::test]
async fn a_node_was_heard_from_when_its_heartbeat_says_so() {
    let cell = a_fencing_cell().await;
    let agent = cell.agent();
    settle(&agent).await;
    let heartbeat = read_node(&cell.store, NODE).await.status.last_heartbeat;
    let quiet = agent.quiet_for();
    assert!(heartbeat.age(Timestamp::now()) <= quiet + Duration::from_millis(2));
    assert!(quiet < Duration::from_secs(10));
}

/// An API that answers and has lost its store has heard nothing: the write is
/// what counts, and it did not happen.
#[tokio::test]
async fn a_heartbeat_nobody_kept_is_not_one() {
    let cell = a_fencing_cell().await;
    cell.may_be_recovered(GUEST).await;
    let agent = cell.agent();
    settle(&agent).await;
    cell.flaky.cut();
    agent.pretend_last_report_was(Duration::from_secs(50));
    agent.resync().await;
    assert!(cell.vmm.is_running(GUEST), "stopped before its deadline");
    agent.pretend_time_passed(Duration::from_secs(16));
    agent.resync().await;
    assert!(!cell.vmm.is_running(GUEST), "ran on past its deadline");
}

/// The lists fail for longer than the deadline, the heartbeats do not. Nobody
/// may have started the guest elsewhere, so it runs on — and it is not started
/// again here once the lists say that it has been given away.
#[tokio::test]
async fn a_guest_given_away_while_the_lists_failed_is_let_go_of_and_not_restarted() {
    let cell = a_fencing_cell().await;
    let agent = cell.agent();
    settle(&agent).await;
    let starts = cell.vmm.count(Fault::Start, GUEST);
    cell.flaky.stop_answering("instances");
    for _ in 0..3 {
        agent.pretend_last_report_was(Duration::from_secs(50));
        agent.resync().await;
        assert!(agent.quiet_for().as_secs() < 20);
    }
    assert!(cell.vmm.is_running(GUEST));

    give_away(&cell, GUEST).await;
    settle(&agent).await;
    assert_eq!(
        cell.vmm.count(Fault::Start, GUEST),
        starts,
        "while they fail"
    );
    cell.flaky.answer_again();
    settle(&agent).await;
    assert_eq!(
        cell.vmm.count(Fault::Start, GUEST),
        starts,
        "and afterwards"
    );
}

/// Whatever the datapath: a wire is made for an address of the port's own subnet. The
/// guest beside it is none the worse, and one that runs is not cut off.
#[tokio::test]
async fn a_port_outside_its_subnet_gets_no_wire() {
    let cell = Cell::new().await;
    create_port_in_groups(&cell.store, OTHER_PORT, "10.0.9.6/24", NODE, &[GROUP]).await;
    create_instance(&cell.store, OTHER, Some(NODE), Some(NODE), &[OTHER_PORT]).await;
    let agent = cell.agent();
    settle(&agent).await;
    assert!(cell.vmm.is_running(GUEST) && cell.datapath.is_programmed(PORT));
    assert!(!cell.vmm.is_running(OTHER) && !cell.datapath.is_programmed(OTHER_PORT));
    let stored = read_instance(&cell.store, OTHER).await;
    let said = condition(&stored.status.conditions, "HostActions");
    assert!(said.message.contains("10.0.0.0/24"), "{said:?}");

    let machine = Machine::new("out-of-place");
    let first_hop = first_hop_agent(&cell, &machine);
    settle(&first_hop).await;
    let now = filter(&machine.done());
    assert!(now.contains(&judged("10.0.0.5")), "{now}");
    assert!(!now.contains(&judged("10.0.9.6")), "{now}");
}

/// A guest out of its place is nobody's, whatever node it names, and does not get
/// in the way of the one that has the same id in its own.
#[tokio::test]
async fn a_guest_out_of_its_place_is_not_started() {
    let cell = Cell::new().await;
    let agent = cell.agent();
    let key = |name: &str| velstra_cloud_store::key_for(CELL, "instances", name);
    let there = cell.store.get(&key(GUEST)).await.unwrap().unwrap();
    let mut document: serde_json::Value = serde_json::from_slice(&there.value).unwrap();
    let elsewhere = "folders/f/instances/running";
    let segments: Vec<&str> = elsewhere.split('/').collect();
    document["meta"]["name"]["segments"] = serde_json::json!(segments);
    let absent = velstra_cloud_store::Expect::Absent;
    let bytes = serde_json::to_vec(&document).unwrap();
    let put = cell.store.put(&key(elsewhere), bytes, absent).await;
    let planted = velstra_cloud_store::Expect::Revision(put.unwrap());
    settle(&agent).await;
    assert!(cell.vmm.is_running(GUEST));
    assert!(!cell.vmm.is_running(elsewhere));
    cell.store.delete(&key(elsewhere), planted).await.unwrap();
    settle(&agent).await;
    assert!(cell.vmm.is_running(GUEST), "it was taken for the other one");
}
