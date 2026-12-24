//! A node that is its guests' first hop, and the networks it is on itself.
//!
//! Judged by packets, like `local_filter`.

mod common;
mod wires;

use std::sync::Arc;

use common::*;
use velstra_cloud_model::{
    meta::{Condition, ConditionStatus, condition},
    migration::{MigrationMode, MigrationStatus},
    network::Cidr,
};
use velstra_cloud_nodeagent::{
    fake::FakeNetwork,
    keeping::{Keeping, Told},
};
use wires::{Host, NODE, Refusing, first_hop, in_a_namespace, run, says, site::*, tap_of};

const T_GUEST: &str = "projects/p2/instances/theirs";
const T: &str = "projects/p2/ports/theirs";
const T2_GUEST: &str = "projects/p2/instances/second";
const T2: &str = "projects/p2/ports/second";

fn on_a_network(address: &str) {
    run(&format!(
        "ip link add lan0 type dummy; ip link set lan0 up; ip addr add {address} dev lan0"
    ));
}

async fn ready(site: &Site, port: &str) -> Condition {
    let port = read_port(&site.store, port).await;
    condition(&port.status.conditions, "Ready").unwrap().clone()
}

async fn networks(site: &Site) -> Vec<String> {
    let node = read_node(&site.store, NODE).await;
    let on = node.status.host_networks.iter();
    on.map(|n| format!("{} {}", n.interface, n.range)).collect()
}

/// The guest has no network, its port says which one is in the way, the machines on
/// that network are still reached, and other guests are none the worse.
#[tokio::test]
async fn a_segment_is_not_set_up_on_a_network_of_the_node() {
    if !in_a_namespace("a_segment_is_not_set_up_on_a_network_of_the_node") {
        return;
    }
    let site = Site::new().await;
    on_a_network("10.0.0.9/24");
    let guest = site.guest(WEB_GUEST, WEB, "10.0.0.5", &[]).await;
    let _other = site.guest_on(THEIRS4, T_GUEST, T, "10.1.0.5", &[]).await;
    let agent = first_hop(&site.store, &site.vmm);
    for _ in 0..2 {
        agent.resync().await;
        assert!(!guest.reaches(FRIEND, 80) && !site.lets_in(FRIEND, "10.0.0.5"));
        assert!(site.lets_in(FRIEND, "10.1.0.5"));
        let routes = says("ip route show 10.0.0.0/24");
        assert!(
            routes.contains("lan0") && routes.lines().count() == 1,
            "{routes}"
        );
    }
    let said = ready(&site, WEB).await;
    assert_eq!(said.status, ConditionStatus::False);
    assert_eq!(said.reason, "AddressRangeOnNode");
    assert!(said.message.contains("lan0"), "{}", said.message);
    assert_eq!(ready(&site, T).await.status, ConditionStatus::True);
    // Its own networks and not its guests'.
    let on = networks(&site).await;
    let expected = [
        "lan0 10.0.0.0/24",
        "up0 2001:db8:113::/64",
        "up0 203.0.113.0/24",
    ];
    assert_eq!(on, expected);

    // The node leaves that network, and the guest gets its segment.
    run("ip link del lan0");
    agent.resync().await;
    assert!(guest.reaches(FRIEND, 80) && site.lets_in(FRIEND, "10.0.0.5"));
    agent.resync().await;
    assert_eq!(ready(&site, WEB).await.status, ConditionStatus::True);
    assert_eq!(networks(&site).await, expected[1..]);
}

fn keeping(told: Told) -> Arc<Keeping> {
    Arc::new(Keeping::new(told))
}

/// Whether this node itself gets an answer there.
fn node_reaches(address: &str) -> bool {
    let connect = format!("import socket; socket.create_connection(('{address}', 80), 1)");
    says(&format!("python3 -c \"{connect}\" 2>&1 && echo yes")).contains("yes")
}

/// The cell's store is behind a router, in a range somebody gives a subnet.
#[tokio::test]
async fn what_the_node_needs_behind_a_router_stays_in_its_reach() {
    if !in_a_namespace("what_the_node_needs_behind_a_router_stays_in_its_reach") {
        return;
    }
    const STORE: &str = "10.0.0.77";
    let site = Site::new().await;
    site.outside
        .run(&format!("ip addr add {STORE}/32 dev eth0"));
    run(&format!("ip route replace default via {FRIEND}"));
    let _guest = site.guest(WEB_GUEST, WEB, "10.0.0.5", &[]).await;
    let _other = site.guest_on(THEIRS4, T_GUEST, T, "10.1.0.5", &[]).await;
    let kept = keeping(Told {
        endpoints: vec![format!("{STORE}:2379")],
        ..Default::default()
    });
    let agent = first_hop(&site.store, &site.vmm).keeping_free(kept.clone());
    for _ in 0..2 {
        agent.resync().await;
        assert!(node_reaches(STORE) && !site.lets_in(FRIEND, "10.0.0.5"));
        assert!(site.lets_in(FRIEND, "10.1.0.5"));
    }
    let said = ready(&site, WEB).await;
    assert_eq!(said.reason, "AddressRangeOnNode");
    assert!(said.message.contains(STORE), "{}", said.message);
    assert_eq!(ready(&site, T).await.status, ConditionStatus::True);
    // Reported, so that no guest of that subnet is sent here.
    assert_eq!(networks(&site).await[0], format!(" {STORE}/32"));

    // An agent that was told nothing sets it up, and the store is out of reach. One
    // that is told afterwards leaves the guest its network and says so.
    site.pass().await;
    assert!(!node_reaches(STORE) && site.lets_in(FRIEND, "10.0.0.5"));
    let agent = first_hop(&site.store, &site.vmm).keeping_free(kept);
    agent.resync().await;
    assert!(site.lets_in(FRIEND, "10.0.0.5"));
    let said = ready(&site, WEB).await;
    assert_eq!(said.reason, "AddressRangeOnNode");
    assert!(said.message.contains("left as it is"), "{}", said.message);
}

/// A range the operator gives to nobody, although nothing of it is in use here.
#[tokio::test]
async fn a_reserved_range_gets_no_segment() {
    if !in_a_namespace("a_reserved_range_gets_no_segment") {
        return;
    }
    let site = Site::new().await;
    let _guest = site.guest(WEB_GUEST, WEB, "10.0.0.5", &[]).await;
    let _other = site.guest_on(THEIRS4, T_GUEST, T, "10.1.0.5", &[]).await;
    let kept = keeping(Told {
        reserved: vec![Cidr::parse("10.0.0.0/16").unwrap()],
        ..Default::default()
    });
    let agent = first_hop(&site.store, &site.vmm).keeping_free(kept);
    agent.resync().await;
    agent.resync().await;
    assert!(!site.lets_in(FRIEND, "10.0.0.5") && site.lets_in(FRIEND, "10.1.0.5"));
    assert_eq!(ready(&site, WEB).await.reason, "AddressRangeReserved");
    assert_eq!(networks(&site).await[0], " 10.0.0.0/16");
}

/// A network the node gets by a route alone, on a machine that has no address there.
#[tokio::test]
async fn a_route_without_a_router_is_a_network_of_the_node() {
    if !in_a_namespace("a_route_without_a_router_is_a_network_of_the_node") {
        return;
    }
    let site = Site::new().await;
    run(
        "ip link add lan0 type dummy; ip link set lan0 up; ip route add 10.0.0.64/26 dev lan0;
         ip route add 10.1.0.0/16 via 203.0.113.9",
    );
    let _web = site.guest(WEB_GUEST, WEB, "10.0.0.5", &[]).await;
    let _other = site.guest_on(THEIRS4, T_GUEST, T, "10.1.0.5", &[]).await;
    site.pass().await;
    site.pass().await;
    assert_eq!(ready(&site, WEB).await.reason, "AddressRangeOnNode");
    // Behind a router: the node is not on it.
    assert!(site.lets_in(FRIEND, "10.1.0.5"));
}

/// What has guests stays when the node gets a network on the same range, through a
/// new agent as well, and says so until that is over.
#[tokio::test]
async fn a_segment_with_guests_stays_and_says_so() {
    if !in_a_namespace("a_segment_with_guests_stays_and_says_so") {
        return;
    }
    let site = Site::new().await;
    let guest = site.guest(WEB_GUEST, WEB, "10.0.0.5", &[]).await;
    site.pass().await;
    let works = || site.lets_in(FRIEND, "10.0.0.5") && guest.reaches(FRIEND, 80);
    assert!(works());
    on_a_network("10.0.0.200/25");
    for _ in 0..2 {
        site.pass().await;
        assert!(works());
    }
    let said = ready(&site, WEB).await;
    assert_eq!(said.reason, "AddressRangeOnNode");
    assert!(said.message.contains("left as it is"), "{}", said.message);
    // One more guest of the same subnet joins what is there.
    let second = site.guest(DB_GUEST, DB, "10.0.0.6", &[]).await;
    site.pass().await;
    assert!(second.reaches("10.0.0.5", 80) && second.reaches(FRIEND, 80));
    // While `ip` does not say who is on a bridge, nobody is taken for a newcomer.
    let agent = first_hop(&site.store, &site.vmm);
    agent.resync().await;
    {
        let _ip = Refusing::new("ip", "addr show type bridge");
        for _ in 0..2 {
            agent.resync().await;
            assert!(works());
            assert_eq!(ready(&site, WEB).await.message, said.message);
        }
    }
    run("ip link del lan0");
    site.pass().await;
    assert_eq!(ready(&site, WEB).await.status, ConditionStatus::True);
}

/// No answer is not "none": nothing new is set up, and what runs goes on.
#[tokio::test]
async fn while_the_networks_of_the_node_cannot_be_read_only_what_runs_goes_on() {
    if !in_a_namespace("while_the_networks_of_the_node_cannot_be_read_only_what_runs_goes_on") {
        return;
    }
    let site = Site::new().await;
    let guest = site.guest(WEB_GUEST, WEB, "10.0.0.5", &[]).await;
    site.pass().await;
    let works = || site.lets_in(FRIEND, "10.0.0.5") && guest.reaches(FRIEND, 80);
    assert!(works());
    let known = networks(&site).await;
    let agent = first_hop(&site.store, &site.vmm);
    agent.resync().await;
    {
        let _ip = Refusing::new("ip", "route show table main");
        let _other = site.guest_on(THEIRS4, T_GUEST, T, "10.1.0.5", &[]).await;
        for agent in [&agent, &first_hop(&site.store, &site.vmm)] {
            for _ in 0..2 {
                agent.resync().await;
                assert!(works());
                assert!(!site.lets_in(FRIEND, "10.1.0.5"));
            }
        }
        assert_eq!(ready(&site, T).await.reason, "NodeNetworksUnknown");
        assert_eq!(ready(&site, WEB).await.status, ConditionStatus::True);
        // The agent that has just started never knew.
        agent.resync().await;
        assert_eq!(networks(&site).await, known);
    }
    let other = site.guest_on(THEIRS4, T2_GUEST, T2, "10.1.0.6", &[]).await;
    site.pass().await;
    assert!(works() && other.reaches(FRIEND, 80));
}

/// Two guests of different projects on one range, asked for here in the same moment:
/// the first has its segment before it arrives, the second is not taken.
#[tokio::test]
async fn the_second_of_two_arrivals_on_one_range_is_not_taken() {
    if !in_a_namespace("the_second_of_two_arrivals_on_one_range_is_not_taken") {
        return;
    }
    let mut site = Site::new().await;
    site.vmm = FakeNetwork::new().host(NODE);
    let theirs = Subnet {
        name: "projects/p3/subnets/s",
        gateway: "10.0.0.1",
        prefix_len: 25,
        ..V4
    };
    create_subnet(&site.store, theirs).await;
    let from = "node-b";
    create_node(&site.store, from).await;
    let mut hosts = Vec::new();
    for (subnet, guest, port, migration) in [
        (V4, WEB_GUEST, WEB, "projects/p1/migrations/a"),
        (theirs, T_GUEST, T, "projects/p1/migrations/b"),
    ] {
        create_port_in_groups(&site.store, port, "10.0.0.5", from, &[]).await;
        site.change_port(port, |spec| {
            spec.network = subnet.network.into();
            spec.subnet = subnet.name.into();
        })
        .await;
        create_instance(&site.store, guest, Some(from), Some(from), &[port]).await;
        hosts.push(Host::behind(&format!("w{}", tap_of(port)), &mac_of(port)));
        let (mode, status) = (MigrationMode::Live, MigrationStatus::default());
        create_migration(&site.store, migration, guest, from, NODE, mode, status).await;
    }
    let agent = first_hop(&site.store, &site.vmm);
    for _ in 0..4 {
        agent.resync().await;
    }
    let first = read_migration(&site.store, "projects/p1/migrations/a").await;
    let second = read_migration(&site.store, "projects/p1/migrations/b").await;
    assert!(first.status.receiver_ready, "{:?}", first.status.conditions);
    assert!(!second.status.receiver_ready);
    let said = format!("{:?}", second.status.conditions);
    assert!(said.contains("already in use on this node"), "{said}");
    let bridges = says("ip -o link show type bridge");
    assert_eq!(bridges.lines().count(), 1, "{bridges}");
}
