//! Which addresses a node asks and passes connections on to for a balancer.
//!
//! Judged by packets, like `local_filter`.

mod common;
mod wires;

use std::sync::Arc;

use common::*;
use velstra_cloud_model::{
    access::Writer,
    loadbalancer::{Listener, LoadBalancerSpec, LoadBalancerStatus, Protocol as Service},
    meta::{ConditionStatus, condition},
    resources::{Resource, SubnetSpec, SubnetStatus},
};
use velstra_cloud_nodeagent::keeping::{Keeping, Told};
use velstra_cloud_store::TypedStore;
use wires::{
    Host, NODE, bare_tap, first_hop, in_a_namespace, run, says, serve_here, site::*, tap_of,
};

const VIP: &str = "10.0.0.9";
/// A machine on a network of the node.
const MACHINE: &str = "10.0.1.9";

async fn a_balancer(site: &Site) {
    balancer_in(site, V4, "projects/p1/load-balancers/lb", VIP, &[WEB]).await;
}

/// One that answers on 8443 for what its members serve on 80.
async fn balancer_in(site: &Site, subnet: Subnet, name: &str, vip: &str, members: &[&str]) {
    let spec = LoadBalancerSpec {
        network: subnet.network.into(),
        subnet: subnet.name.into(),
        vip: Some(vip.into()),
        listeners: vec![Listener {
            protocol: Service::Tcp,
            port: 8443,
            member_port: 80,
        }],
        members: members.iter().map(|m| m.to_string()).collect(),
        session_affinity: false,
        draining: Default::default(),
    };
    balancers(site)
        .create(
            &Resource::new(meta(name), spec, LoadBalancerStatus::default()),
            &Writer::controller("test"),
        )
        .await
        .unwrap();
}

fn balancers(site: &Site) -> TypedStore<LoadBalancerSpec, LoadBalancerStatus> {
    TypedStore::new(site.store.clone(), CELL, "load-balancers")
}

async fn give_the_subnet(site: &Site, cidr: &str) {
    let subnets: TypedStore<SubnetSpec, SubnetStatus> =
        TypedStore::new(site.store.clone(), CELL, "subnets");
    let mut subnet = subnets.get(V4.name).await.unwrap().unwrap();
    subnet.spec.cidr = cidr.into();
    subnet.meta.generation += 1;
    subnets
        .update(&subnet, &Writer::controller("test"))
        .await
        .unwrap();
}

/// A machine beside this node, on a network of its own.
fn a_machine() -> Host {
    let machine = Host::behind("mgmt0", "02:00:00:00:02:09");
    run("ip addr add 10.0.1.1/24 dev mgmt0; ip link set mgmt0 up");
    machine.address(&format!("{MACHINE}/24"), "10.0.1.1");
    machine.serve(80);
    machine
}

/// A member that was one becomes the address of a machine beside the node.
// The balancer runs beside the test, which waits for it.
#[tokio::test(flavor = "multi_thread")]
async fn a_member_leads_to_a_guest_and_nowhere_else() {
    if !in_a_namespace("a_member_leads_to_a_guest_and_nowhere_else") {
        return;
    }
    let site = Site::new().await;
    let _machine = a_machine();
    let _web = site.guest(WEB_GUEST, WEB, "10.0.0.5", &[]).await;
    a_balancer(&site).await;
    let agent = first_hop(&site.store, &site.vmm);
    agent.resync().await;
    agent.resync().await;
    let through = || site.outside.reaches(VIP, 8443);
    assert!(through());
    assert_eq!(read_port(&site.store, WEB).await.status.answering, [80]);

    give_the_subnet(&site, "10.0.0.0/23").await;
    site.change_port(WEB, |s| s.address = Some(MACHINE.into()))
        .await;
    for _ in 0..3 {
        agent.resync().await;
    }
    let port = read_port(&site.store, WEB).await;
    assert_eq!(port.status.node.as_deref(), Some(NODE));
    println!(
        "answering {:?}, through {}",
        port.status.answering,
        through()
    );
    assert_eq!(port.status.answering, [0u32; 0]);
    assert!(!through());
}

/// What the node reaches behind a router stays in its reach when a subnet with guests
/// gets a range that holds it, and those guests keep their network.
#[tokio::test]
async fn a_wider_range_takes_nothing_from_the_node() {
    if !in_a_namespace("a_wider_range_takes_nothing_from_the_node") {
        return;
    }
    const STORE: &str = "10.0.1.77";
    let site = Site::new().await;
    site.outside
        .run(&format!("ip addr add {STORE}/32 dev eth0"));
    run(&format!("ip route replace default via {FRIEND}"));
    let web = site.guest(WEB_GUEST, WEB, "10.0.0.5", &[]).await;
    let kept = Arc::new(Keeping::new(Told {
        endpoints: vec![format!("{STORE}:2379")],
        ..Default::default()
    }));
    let agent = first_hop(&site.store, &site.vmm).keeping_free(kept);
    agent.resync().await;
    let is_reached = || says(&format!("ip route get {STORE}")).contains(FRIEND);
    assert!(is_reached() && web.reaches(FRIEND, 80));

    give_the_subnet(&site, "10.0.0.0/23").await;
    for _ in 0..2 {
        agent.resync().await;
        assert!(is_reached(), "{}", says("ip route"));
        assert!(web.reaches(FRIEND, 80) && site.lets_in(FRIEND, "10.0.0.5"));
    }
    let port = read_port(&site.store, WEB).await;
    let said = condition(&port.status.conditions, "Ready").unwrap();
    assert_eq!(said.reason, "AddressRangeOnNode");
    assert!(said.message.contains("10.0.0.0/23"), "{}", said.message);

    // A range that is in nobody's way is taken.
    give_the_subnet(&site, "10.0.0.0/25").await;
    agent.resync().await;
    assert!(says("ip route").contains("10.0.0.0/25"));
    agent.resync().await;
    let port = read_port(&site.store, WEB).await;
    let said = condition(&port.status.conditions, "Ready").unwrap();
    assert_eq!(said.status, ConditionStatus::True);
}

/// A member that has the address of the node, of its router or of the balancer is none.
#[tokio::test(flavor = "multi_thread")]
async fn no_balancer_leads_to_the_node_itself() {
    if !in_a_namespace("no_balancer_leads_to_the_node_itself") {
        return;
    }
    let site = Site::new().await;
    let _machine = a_machine();
    let _here = serve_here(80);
    let _web = site.guest(WEB_GUEST, WEB, "10.0.0.5", &[]).await;
    a_balancer(&site).await;
    let agent = first_hop(&site.store, &site.vmm);
    agent.resync().await;
    // Its gateway, the balancer, the node beside its guests, and its router.
    for address in ["10.0.0.1", VIP, "10.0.1.1", "203.0.113.1", FRIEND] {
        site.change_port(WEB, |s| s.address = Some(address.into()))
            .await;
        agent.resync().await;
        agent.resync().await;
        let port = read_port(&site.store, WEB).await;
        assert_eq!(port.status.answering, [0u32; 0], "{address}");
        assert!(!site.outside.reaches(VIP, 8443), "{address}");
    }
}

/// Where the node gives a wire and nothing else, a guest may have the range of the
/// node's own network. It is the guest that is asked.
#[tokio::test]
async fn a_member_is_asked_on_its_own_wire() {
    if !in_a_namespace("a_member_is_asked_on_its_own_wire") {
        return;
    }
    let site = Site::new().await;
    let _machine = a_machine();
    give_the_subnet(&site, "10.0.0.0/23").await;
    let web = site.plug(V4, WEB_GUEST, WEB, MACHINE, &[]).await;
    a_balancer(&site).await;
    let agent = bare_tap(&site.store, &site.vmm);
    for _ in 0..3 {
        agent.resync().await;
    }
    let port = read_port(&site.store, WEB).await;
    assert_eq!(port.status.node.as_deref(), Some(NODE));
    assert_eq!(port.status.answering, [0u32; 0], "the machine was asked");

    // There is no first hop here, so everything is on its link, and the node has the one
    // route to it that a fabric makes.
    run(&format!("ip route add {MACHINE}/32 dev {}", tap_of(WEB)));
    web.run(&format!(
        "ip addr add {MACHINE}/23 dev eth0; ip route add default dev eth0"
    ));
    web.serve(80);
    agent.resync().await;
    assert_eq!(read_port(&site.store, WEB).await.status.answering, [80]);

    // On a bridge of the machine's own it has the machine's network, and is not asked.
    run("ip link add br9 type bridge; ip link set br9 up");
    site.put_on_bridge("br9").await;
    agent.resync().await;
    let port = read_port(&site.store, WEB).await;
    assert_eq!(port.status.answering, [0u32; 0]);
}

/// A balancer asks and serves the guests of its own project. One that was stored with
/// another project's serves nobody, until that one is gone.
#[tokio::test(flavor = "multi_thread")]
async fn a_member_is_of_the_project_of_its_balancer() {
    if !in_a_namespace("a_member_is_of_the_project_of_its_balancer") {
        return;
    }
    const OWN: &str = "projects/p2/ports/own";
    const LB: &str = "projects/p2/load-balancers/lb";
    const THEIR_VIP: &str = "10.1.0.9";
    let site = Site::new().await;
    let _web = site.guest(WEB_GUEST, WEB, "10.0.0.5", &[]).await;
    let guest = "projects/p2/instances/own";
    let _own = site.guest_on(THEIRS4, guest, OWN, "10.1.0.5", &[]).await;
    balancer_in(&site, THEIRS4, LB, THEIR_VIP, &[WEB]).await;
    let agent = first_hop(&site.store, &site.vmm);
    for _ in 0..3 {
        agent.resync().await;
    }
    let web = read_port(&site.store, WEB).await;
    let is_reached = site.outside.reaches(THEIR_VIP, 8443);
    println!("answering {:?}, through {is_reached}", web.status.answering);
    assert_eq!(web.status.answering, [0u32; 0]);
    assert!(!is_reached);

    for (members, serves) in [(vec![WEB, OWN], false), (vec![OWN], true)] {
        let mut stored = balancers(&site).get(LB).await.unwrap().unwrap();
        stored.spec.members = members.iter().map(|m| m.to_string()).collect();
        stored.meta.generation += 1;
        let writer = Writer::controller("test");
        balancers(&site).update(&stored, &writer).await.unwrap();
        for _ in 0..3 {
            agent.resync().await;
        }
        assert_eq!(site.outside.reaches(THEIR_VIP, 8443), serves, "{members:?}");
        let own = read_port(&site.store, OWN).await.status.answering;
        assert_eq!(own == [80], serves, "{members:?}");
    }
    let web = read_port(&site.store, WEB).await;
    assert_eq!(web.status.answering, [0u32; 0]);
}

/// A port of its own project that was stored on another project's subnet leads to no
/// guest there, whatever address it has.
#[tokio::test]
async fn a_member_is_on_a_network_of_its_project() {
    if !in_a_namespace("a_member_is_on_a_network_of_its_project") {
        return;
    }
    const ASTRAY: &str = "projects/p2/ports/astray";
    const LB: &str = "projects/p2/load-balancers/lb";
    const THEIR_VIP: &str = "10.1.0.9";
    let site = Site::new().await;
    let _web = site.guest(WEB_GUEST, WEB, "10.0.0.5", &[]).await;
    let guest = "projects/p2/instances/astray";
    let _astray = site.plug(V4, guest, ASTRAY, "10.0.0.5", &[]).await;
    balancer_in(&site, THEIRS4, LB, THEIR_VIP, &[ASTRAY]).await;
    let agent = first_hop(&site.store, &site.vmm);
    for _ in 0..3 {
        agent.resync().await;
    }
    assert!(site.lets_in(FRIEND, "10.0.0.5"));
    let astray = read_port(&site.store, ASTRAY).await;
    assert_eq!(astray.status.answering, [0u32; 0]);
    assert!(!site.outside.reaches(THEIR_VIP, 8443));
}
