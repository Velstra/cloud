//! A node that is its guests' first hop, and the networks it is on itself.
//!
//! Judged by packets, like `local_filter`.

mod common;
mod wires;

use std::{collections::BTreeMap, sync::Arc};

use common::*;
use velstra_cloud_model::{
    access::Writer,
    handover::TAKES_THE_GUEST,
    loadbalancer::{Listener, LoadBalancerSpec, LoadBalancerStatus, Protocol as Service},
    meta::{Condition, ConditionStatus, condition},
    migration::{MigrationMode, MigrationStatus},
    network::Cidr,
    public::Delivery,
    resources::{FloatingIpSpec, FloatingIpStatus, ImageFormat, NodeSpec, NodeStatus, Resource},
};
use velstra_cloud_nodeagent::{
    Vmm,
    fake::FakeNetwork,
    hostguard::endpoints_of,
    keeping::{Keeping, Told},
};
use velstra_cloud_store::TypedStore;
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
    let (first, second) = two_arrivals_on_one_range(MigrationMode::Live).await;
    assert!(first.receiver_ready, "{:?}", first.conditions);
    assert!(!second.receiver_ready);
    let said = format!("{:?}", second.conditions);
    assert!(said.contains("already in use on this node"), "{said}");
}

/// The same for guests that are to be stopped for it: the second runs on.
#[tokio::test]
async fn the_second_of_two_cold_moves_on_one_range_is_refused() {
    if !in_a_namespace("the_second_of_two_cold_moves_on_one_range_is_refused") {
        return;
    }
    let (first, second) = two_arrivals_on_one_range(MigrationMode::Reboot).await;
    let answer = |status: &MigrationStatus| {
        let said = condition(&status.conditions, TAKES_THE_GUEST);
        said.expect("it was asked").clone()
    };
    assert_eq!(answer(&first).status, ConditionStatus::True);
    let said = answer(&second);
    assert_eq!(said.status, ConditionStatus::False);
    let why = "already in use on this node";
    assert!(said.message.contains(why), "{}", said.message);
}

async fn two_arrivals_on_one_range(mode: MigrationMode) -> (MigrationStatus, MigrationStatus) {
    let mut site = Site::new().await;
    let from = "node-b";
    let machines = FakeNetwork::new();
    let source = machines.host(from);
    site.vmm = machines.host(NODE);
    let theirs = Subnet {
        name: "projects/p2/subnets/s",
        gateway: "10.0.0.1",
        prefix_len: 25,
        ..THEIRS4
    };
    create_subnet(&site.store, theirs).await;
    create_node(&site.store, from).await;
    let mut hosts = Vec::new();
    for (subnet, guest, port, migration) in [
        (V4, WEB_GUEST, WEB, "projects/p1/migrations/a"),
        (theirs, T_GUEST, T, "projects/p2/migrations/b"),
    ] {
        create_port_in_groups(&site.store, port, "10.0.0.5", from, &[]).await;
        site.change_port(port, |spec| {
            spec.network = subnet.network.into();
            spec.subnet = subnet.name.into();
        })
        .await;
        create_instance(&site.store, guest, Some(from), Some(from), &[port]).await;
        // Its root disk is where both machines have it.
        let made = source.create_disk(guest, 1, "image", ImageFormat::Raw);
        made.await.unwrap();
        hosts.push(Host::behind(&format!("w{}", tap_of(port)), &mac_of(port)));
        let status = MigrationStatus::default();
        create_migration(&site.store, migration, guest, from, NODE, mode, status).await;
    }
    let agent = first_hop(&site.store, &site.vmm);
    for _ in 0..4 {
        agent.resync().await;
    }
    let first = read_migration(&site.store, "projects/p1/migrations/a").await;
    let second = read_migration(&site.store, "projects/p2/migrations/b").await;
    let bridges = says("ip -o link show type bridge");
    assert_eq!(bridges.lines().count(), 1, "{bridges}");
    (first.status, second.status)
}

/// Where the cell's store is, behind the router of the node.
const STORE: &str = "198.51.100.77";
/// The node's own address, and its router.
const NODES_OWN: &str = "203.0.113.1";

async fn a_balancer(site: &Site, id: &str, subnet: &str, vip: &str) {
    let spec = LoadBalancerSpec {
        network: V4.network.into(),
        subnet: subnet.into(),
        vip: Some(vip.into()),
        listeners: vec![Listener {
            protocol: Service::Tcp,
            port: 8443,
            member_port: 80,
        }],
        members: vec![WEB.into()],
        session_affinity: false,
        draining: Default::default(),
    };
    let name = meta(&format!("projects/p1/load-balancers/{id}"));
    TypedStore::<_, LoadBalancerStatus>::new(site.store.clone(), CELL, "load-balancers")
        .create(
            &Resource::new(name, spec, LoadBalancerStatus::default()),
            &Writer::controller("test"),
        )
        .await
        .unwrap();
}

async fn a_public_address(site: &Site, id: &str, subnet: &str, address: &str) {
    let spec = FloatingIpSpec {
        subnet: subnet.into(),
        port: WEB.into(),
        address: Some(address.into()),
        delivery: Delivery::Routed,
        ..Default::default()
    };
    let name = meta(&format!("projects/p1/floatingips/{id}"));
    TypedStore::<_, FloatingIpStatus>::new(site.store.clone(), CELL, "floatingips")
        .create(
            &Resource::new(name, spec, FloatingIpStatus::default()),
            &Writer::controller("test"),
        )
        .await
        .unwrap();
}

/// A cell whose store is behind [`FRIEND`], which is the router of this node, and a
/// guest. What comes back says what the node needs.
async fn behind_a_router(site: &Site) -> Arc<Keeping> {
    scene::create_public_range(&site.store).await;
    let far = format!("ip addr add {STORE}/32 dev eth0");
    site.outside.run(&far);
    run(&format!("ip route replace default via {FRIEND}"));
    keeping(Told {
        endpoints: vec![format!("{STORE}:2379")],
        ..Default::default()
    })
}

/// Neither the address of a balancer nor a public one takes the node away from what it
/// needs, whatever subnet is named with it; and the ones beside it work.
#[tokio::test(flavor = "multi_thread")]
async fn no_address_of_a_project_is_one_the_node_needs() {
    if !in_a_namespace("no_address_of_a_project_is_one_the_node_needs") {
        return;
    }
    let site = Site::new().await;
    let kept = behind_a_router(&site).await;
    let guest = site.guest(WEB_GUEST, WEB, "10.0.0.5", &[]).await;
    guest.run("ip addr add 203.0.113.7/32 dev eth0");
    let announced = format!("ip route add 203.0.113.7/32 via {NODES_OWN}");
    site.outside.run(&announced);
    a_balancer(&site, "good", V4.name, "10.0.0.9").await;
    a_public_address(&site, "good", scene::PUBLIC, "203.0.113.7").await;
    let subnets = [V4.name, scene::PUBLIC, "projects/p1/subnets/not-there"];
    for (n, subnet) in subnets.into_iter().enumerate() {
        for (m, address) in [STORE, FRIEND, NODES_OWN, "169.254.169.254"]
            .into_iter()
            .enumerate()
        {
            a_balancer(&site, &format!("bad-{n}-{m}"), subnet, address).await;
            a_public_address(&site, &format!("bad-{n}-{m}"), subnet, address).await;
        }
    }
    let agent = first_hop(&site.store, &site.vmm).keeping_free(kept);
    for _ in 0..3 {
        agent.resync().await;
        assert!(node_reaches(STORE) && node_reaches(FRIEND));
        assert!(site.lets_in(FRIEND, "10.0.0.5"));
        assert!(site.lets_in(FRIEND, "203.0.113.7"));
        let bridges = says("ip -o addr show type bridge; ip route show type unicast");
        for address in [STORE, "169.254.169.254"] {
            assert!(!bridges.contains(address), "{address}: {bridges}");
        }
        let there = says(&format!("ip -o addr show to {FRIEND}/32"));
        assert_eq!(there, "", "the router's address is on this node");
        let own = says(&format!("ip -o addr show to {NODES_OWN}/32"));
        assert_eq!(own.lines().count(), 1, "{own}");
    }
    assert!(site.outside.reaches_from(FRIEND, "10.0.0.9", 8443));
}

/// Three Fabric controllers in a public range of the cell, and the name of one does not
/// resolve any more. No project gets the address of any of them.
#[tokio::test(flavor = "multi_thread")]
async fn no_public_address_is_that_of_any_fabric_controller() {
    if !in_a_namespace("no_public_address_is_that_of_any_fabric_controller") {
        return;
    }
    const ALL: [&str; 3] = ["203.0.113.71", "203.0.113.72", "203.0.113.73"];
    const LOST: &str = "lost.velstra.invalid:50052";
    let site = Site::new().await;
    scene::create_public_range(&site.store).await;
    let _guest = site.guest(WEB_GUEST, WEB, "10.0.0.5", &[]).await;
    a_public_address(&site, "good", scene::PUBLIC, "203.0.113.7").await;
    for (n, address) in ALL.into_iter().enumerate() {
        let there = format!("ip addr add {address}/32 dev eth0");
        site.outside.run(&there);
        a_public_address(&site, &format!("bad-{n}"), scene::PUBLIC, address).await;
    }
    let led_to_guests = || {
        let routes = says("ip route show type unicast");
        let leads = |address: &&str| routes.contains(&format!("{address} dev vbr"));
        ALL.into_iter().filter(leads).collect::<Vec<_>>()
    };

    let [first, second, third] = ALL;
    let named = format!("https://{first}:50052,https://{LOST}, https://{third}:50052");
    let kept = keeping(Told {
        endpoints: endpoints_of(&named).collect(),
        ..Default::default()
    });
    let before = vec![format!("{second}:50052").parse().unwrap()];
    kept.look(&BTreeMap::from([(LOST.to_string(), before)]))
        .await;
    let agent = first_hop(&site.store, &site.vmm).keeping_free(kept);
    for _ in 0..3 {
        agent.resync().await;
        assert_eq!(led_to_guests(), [""; 0]);
        assert!(ALL.into_iter().all(node_reaches));
    }
    assert!(says("ip route show type unicast").contains("203.0.113.7 dev vbr"));

    // Nothing else keeps them free: an agent that knows the first only.
    let only_one = keeping(Told {
        endpoints: vec![format!("{first}:50052")],
        ..Default::default()
    });
    let agent = first_hop(&site.store, &site.vmm).keeping_free(only_one);
    agent.resync().await;
    assert_eq!(led_to_guests(), [second, third]);
    assert!(node_reaches(first) && !node_reaches(second));
}

/// Inside the subnet that is named, and nowhere else.
#[tokio::test]
async fn an_address_is_carried_only_in_its_own_subnet() {
    if !in_a_namespace("an_address_is_carried_only_in_its_own_subnet") {
        return;
    }
    const ELSEWHERE: &str = "198.51.100.9";
    let site = Site::new().await;
    let kept = behind_a_router(&site).await;
    let _guest = site.guest(WEB_GUEST, WEB, "10.0.0.5", &[]).await;
    a_balancer(&site, "vip", V4.name, ELSEWHERE).await;
    a_public_address(&site, "range", scene::PUBLIC, ELSEWHERE).await;
    // Inside, but announced beyond the cell although the range is nobody's but theirs.
    a_public_address(&site, "own", V4.name, "10.0.0.77").await;
    let agent = first_hop(&site.store, &site.vmm).keeping_free(kept);
    agent.resync().await;
    agent.resync().await;
    let there = says("ip -o addr show; ip route show");
    for address in [ELSEWHERE, "10.0.0.77"] {
        assert!(!there.contains(address), "{address}: {there}");
    }
    assert!(site.lets_in(FRIEND, "10.0.0.5"));
}

/// Another machine of the cell says where it is reached, inside a subnet that has guests
/// already. The guests stay, and nobody new gets that address.
#[tokio::test]
async fn the_address_of_another_machine_is_nobodys() {
    if !in_a_namespace("the_address_of_another_machine_is_nobodys") {
        return;
    }
    const PEER: &str = "10.0.0.66";
    let site = Site::new().await;
    let _guest = site.guest(WEB_GUEST, WEB, "10.0.0.5", &[]).await;
    site.pass().await;
    let status = NodeStatus {
        reached_at: vec![PEER.into()],
        ..Default::default()
    };
    nodes(&site.store)
        .create(
            &Resource::new(meta("nodes/node-b"), NodeSpec::default(), status),
            &Writer::controller("test"),
        )
        .await
        .unwrap();
    a_balancer(&site, "vip", V4.name, PEER).await;
    let _second = site.guest(DB_GUEST, DB, PEER, &[]).await;
    // The nodes are read once in a while; this one reads them now.
    let agent = first_hop(&site.store, &site.vmm);
    for _ in 0..3 {
        agent.resync().await;
    }
    assert!(site.lets_in(FRIEND, "10.0.0.5") && !site.lets_in(FRIEND, PEER));
    let there = says("ip -o addr show");
    assert!(!there.contains(PEER), "{there}");
    assert!(!site.vmm.is_running(DB_GUEST) && site.vmm.is_running(WEB_GUEST));
}

/// What an agent before this one set up is taken away, and the node is back.
#[tokio::test]
async fn what_is_in_the_way_already_is_taken_away() {
    if !in_a_namespace("what_is_in_the_way_already_is_taken_away") {
        return;
    }
    let site = Site::new().await;
    let kept = behind_a_router(&site).await;
    let _guest = site.guest(WEB_GUEST, WEB, "10.0.0.5", &[]).await;
    a_public_address(&site, "good", scene::PUBLIC, "203.0.113.7").await;
    let agent = first_hop(&site.store, &site.vmm).keeping_free(kept.clone());
    agent.resync().await;
    assert!(node_reaches(STORE));
    let bridge = says("ip -o link show type bridge");
    let bridge = bridge.split(": ").nth(1).unwrap().to_string();
    a_balancer(&site, "bad", V4.name, FRIEND).await;
    a_public_address(&site, "bad", scene::PUBLIC, STORE).await;
    for agent in [
        &agent,
        &first_hop(&site.store, &site.vmm).keeping_free(kept),
    ] {
        run(&format!(
            "ip addr add {FRIEND}/32 dev {bridge}; ip route add {STORE}/32 dev {bridge}"
        ));
        assert!(!node_reaches(STORE));
        agent.resync().await;
        assert!(node_reaches(STORE) && node_reaches(FRIEND));
        let routes = says("ip route show");
        assert!(routes.contains("203.0.113.7 dev"), "{routes}");
    }
}

/// A subnet that is there already gets the address of a machine as its gateway.
#[tokio::test]
async fn a_gateway_the_node_needs_is_not_taken_over() {
    if !in_a_namespace("a_gateway_the_node_needs_is_not_taken_over") {
        return;
    }
    let site = Site::new().await;
    let guest = site.guest(WEB_GUEST, WEB, "10.0.0.5", &[]).await;
    let resolvers = std::env::temp_dir().join(format!("resolvers-{}", std::process::id()));
    std::fs::write(&resolvers, "").unwrap();
    let kept = keeping(Told {
        resolv_confs: vec![resolvers.clone()],
        ..Default::default()
    });
    let agent = first_hop(&site.store, &site.vmm).keeping_free(kept);
    agent.resync().await;
    assert!(guest.reaches(FRIEND, 80));
    std::fs::write(&resolvers, "nameserver 10.0.0.77").unwrap();
    site.move_gateway(V4, "10.0.0.77").await;
    agent.resync().await;
    let there = says("ip -o addr show to 10.0.0.77/32");
    std::fs::remove_file(&resolvers).unwrap();
    assert_eq!(there, "", "the address of the resolver is on this node");
    assert!(guest.reaches(FRIEND, 80));
}
