//! What a guest reaches of its node, of the other tenants and of itself as
//! somebody else, judged by packets.

mod common;
mod wires;

use common::*;
use velstra_cloud_model::{
    access::Writer,
    loadbalancer::{Listener, LoadBalancerSpec, LoadBalancerStatus, Protocol as Service},
    network::Cidr,
    resources::Resource,
    security::{Direction, SecurityRule},
};
use velstra_cloud_nodeagent::hostguard::HostGuard;
use velstra_cloud_store::TypedStore;
use wires::{
    Host, Refusing, bare_tap, bridged_frames_are_routed_ones, counted_for, echo_here, first_hop,
    guard, in_a_namespace, record_here, run, says, serve_here, site::*, tap_of,
};

/// What stands for everything a machine listens on for itself.
const SSH: u16 = 22;

/// The metadata address, which a node holds whatever its datapath is.
fn metadata_is_served() -> [wires::Service; 3] {
    run("ip addr add 169.254.169.254/32 dev lo");
    [
        serve_here(80),
        echo_here("169.254.169.254", 53),
        echo_here("0.0.0.0", 67),
    ]
}

/// The IPv6 address the kernel gives an interface by itself.
fn link_local_of(interface: &str) -> String {
    let shown = says(&format!("ip -6 -o addr show dev {interface} scope link"));
    let word = shown.split_whitespace().find(|w| w.starts_with("fe80"));
    word.unwrap().split('/').next().unwrap().to_string()
}

fn bridge_of(port: &str) -> String {
    let shown = says(&format!("ip -o link show dev {}", tap_of(port)));
    let mut words = shown.split_whitespace();
    words.by_ref().find(|w| *w == "master");
    words.next().unwrap().to_string()
}

/// A BOOTP request for the client with this MAC.
fn dhcp_for(port: &str) -> String {
    let mac = mac_of(port).replace(':', "");
    format!(
        "{}{mac}{}",
        "01010600".to_string() + &"00".repeat(24),
        "00".repeat(220)
    )
}

#[tokio::test]
async fn a_guest_reaches_nothing_of_its_node_but_what_it_needs() {
    if !in_a_namespace("a_guest_reaches_nothing_of_its_node_but_what_it_needs") {
        return;
    }
    let site = Site::new().await;
    let _ssh = serve_here(SSH);
    let _served = metadata_is_served();
    let web = site.guest(WEB_GUEST, WEB, "10.0.0.5", &[]).await;
    let db = site.guest(DB_GUEST, DB, "fd00:10::6", &[]).await;
    site.pass().await;

    // Its way out, and what the node serves.
    assert!(web.reaches(FRIEND, 80) && db.reaches(FRIEND6, 80));
    assert!(web.reaches("169.254.169.254", 80));
    assert!(web.is_answered(5353, "169.254.169.254", 53, "00"));
    assert!(web.is_answered(68, "255.255.255.255", 67, &dhcp_for(WEB)));
    assert!(web.pings("10.0.0.1") && db.pings("fd00:10::1"));

    // Everything else of it, by every address it has.
    for (guest, to) in [
        (&web, "10.0.0.1".to_string()),
        (&web, "203.0.113.1".to_string()),
        (&web, "169.254.169.254".to_string()),
        (&db, "fd00:10::1".to_string()),
        (&db, "2001:db8:113::1".to_string()),
        (&db, format!("{}%eth0", link_local_of(&bridge_of(DB)))),
    ] {
        assert!(!guest.reaches(&to, SSH), "{to}");
    }
    assert!(!web.pings("203.0.113.1") && !db.pings("2001:db8:113::1"));
    assert!(!db.pings(&format!("{}%eth0", link_local_of(&bridge_of(DB)))));
    // `-L`, or the guest hears itself.
    assert!(!db.pings("-L ff02::1%eth0"));
    // The metadata port is open on the metadata address and nowhere else.
    assert!(!web.reaches("10.0.0.1", 80));
    // And the node still reaches its guests, whatever they may not begin.
    assert!(says("ping -c 1 -W 1 10.0.0.5").contains("1 received"));
}

#[tokio::test]
async fn a_guest_does_not_reach_the_guests_of_another_segment() {
    if !in_a_namespace("a_guest_does_not_reach_the_guests_of_another_segment") {
        return;
    }
    for (ours, theirs, here, there, friend) in [
        (V4, THEIRS4, "10.0.0.5", "10.1.0.6", FRIEND),
        (V6, THEIRS6, "fd00:10::5", "fd00:11::6", FRIEND6),
    ] {
        let site = Site::new().await;
        let web = site.guest_on(ours, WEB_GUEST, WEB, here, &[]).await;
        let (guest, port) = ("projects/p2/instances/db", "projects/p2/ports/db");
        let db = site.guest_on(theirs, guest, port, there, &[]).await;
        site.pass().await;
        assert!(site.lets_in(friend, here) && site.lets_in(friend, there));
        assert!(!web.reaches(there, 80), "{there}");
        assert!(!db.reaches(here, 80), "{here}");
        assert!(!web.pings(theirs.gateway) && !db.pings(ours.gateway));
    }
}

#[tokio::test]
async fn a_guest_is_kept_from_the_networks_its_operator_named() {
    if !in_a_namespace("a_guest_is_kept_from_the_networks_its_operator_named") {
        return;
    }
    let site = Site::new().await;
    let web = site.guest(WEB_GUEST, WEB, "10.0.0.5", &[]).await;
    let db = site.guest(DB_GUEST, DB, "fd00:10::6", &[]).await;
    site.outside.run(
        "ip addr add 203.0.113.200/24 dev eth0; ip addr add 2001:db8:113::f001/64 dev eth0 nodad",
    );
    site.pass().await;
    assert!(web.reaches(FRIEND, 80) && db.reaches(FRIEND6, 80));
    assert!(!web.reaches("203.0.113.200", 80));
    assert!(!db.reaches("2001:db8:113::f001", 80));
    // Those networks may still come to the guest, and are answered.
    assert!(site.lets_in("203.0.113.200", "10.0.0.5"));
    assert!(site.lets_in("2001:db8:113::f001", "fd00:10::6"));
}

/// A machine is on more networks than its guests are meant to see. What it is on
/// is looked up with every pass and not once.
#[tokio::test]
async fn a_guest_is_kept_from_the_networks_its_node_is_on() {
    if !in_a_namespace("a_guest_is_kept_from_the_networks_its_node_is_on") {
        return;
    }
    let site = Site::new().await;
    let _ssh = serve_here(SSH);
    let web = site.guest(WEB_GUEST, WEB, "10.0.0.5", &[]).await;
    let db = site.guest(DB_GUEST, DB, "fd00:10::6", &[]).await;
    let storage = Host::behind("st0", "02:00:00:00:03:09");
    run("ip addr add 198.51.100.1/24 dev st0; ip link set st0 up;
         ip addr add 2001:db8:200::1/64 dev st0 nodad");
    storage.address("198.51.100.9/24", "198.51.100.1");
    storage.address("2001:db8:200::9/64", "2001:db8:200::1");
    storage.serve(80);
    let agent = first_hop(&site.store, &site.vmm);
    agent.resync().await;
    assert!(web.reaches(FRIEND, 80) && db.reaches(FRIEND6, 80));
    assert!(!web.reaches("198.51.100.9", 80) && !db.reaches("2001:db8:200::9", 80));
    // What is on it may still come to the guest, and is answered.
    assert!(storage.reaches_from("198.51.100.9", "10.0.0.5", 80));
    assert!(storage.reaches_from("2001:db8:200::9", "fd00:10::6", 80));

    run("ip addr add 192.0.2.1/24 dev st0");
    storage.run("ip addr add 192.0.2.9/24 dev eth0");
    agent.resync().await;
    assert!(!web.reaches("192.0.2.9", 80));
    assert!(!web.reaches("192.0.2.1", SSH) && !web.reaches("198.51.100.1", SSH));

    // Somebody who wants one of them says so.
    let told = first_hop(&site.store, &site.vmm).guarding_its_host(HostGuard {
        allowed: vec![Cidr::parse("198.51.100.0/24").unwrap()],
        ..guard(Some("vbr"))
    });
    told.resync().await;
    assert!(web.reaches("198.51.100.9", 80) && !web.reaches("192.0.2.9", 80));
    assert!(!web.reaches("198.51.100.1", SSH));
}

/// Have that node say where it answers.
async fn answers_at(site: &Site, node: &str, endpoint: &str) {
    let mut stored = read_node(&site.store, node).await;
    stored.status.console_endpoint = endpoint.into();
    nodes(&site.store)
        .update(&stored, &Writer::agent(node))
        .await
        .unwrap();
}

/// The machines of a cell are often on the very network its guests go out through.
#[tokio::test]
async fn a_guest_is_kept_from_the_machines_of_its_cell() {
    if !in_a_namespace("a_guest_is_kept_from_the_machines_of_its_cell") {
        return;
    }
    let site = Site::new().await;
    let web = site.guest(WEB_GUEST, WEB, "10.0.0.5", &[]).await;
    site.outside.serve(8443);
    let other = "203.0.113.11";
    site.outside
        .run(&format!("ip addr add {other}/24 dev eth0"));
    create_node(&site.store, "node-2").await;
    answers_at(&site, "node-2", &format!("{other}:8447")).await;
    let api = format!("{FRIEND}:8443");
    let kept = HostGuard {
        cell: vec![api.clone()],
        ..guard(Some("vbr"))
    };
    let agent = first_hop(&site.store, &site.vmm).guarding_its_host(kept.clone());
    agent.resync().await;
    assert!(web.reaches(STRANGER, 80));
    assert!(!web.reaches(FRIEND, 8443) && !web.reaches(FRIEND, 80));
    assert!(!web.reaches(other, 80));

    let opened = first_hop(&site.store, &site.vmm).guarding_its_host(HostGuard {
        open_api: Some(api),
        ..kept
    });
    opened.resync().await;
    assert!(web.reaches(FRIEND, 8443) && !web.reaches(FRIEND, 80));
    assert!(!web.reaches(other, 8443));
}

#[tokio::test]
async fn a_guest_sends_from_its_own_addresses_only() {
    if !in_a_namespace("a_guest_sends_from_its_own_addresses_only") {
        return;
    }
    let site = Site::new().await;
    let _served = metadata_is_served();
    let web = site.guest(WEB_GUEST, WEB, "10.0.0.5", &[]).await;
    let db = site.guest(DB_GUEST, DB, "fd00:10::6", &[]).await;
    site.pass().await;
    web.run("ip addr add 10.0.0.99/24 dev eth0");
    db.run("ip addr add fd00:11::99/64 dev eth0 nodad");
    assert!(web.reaches_from("10.0.0.5", FRIEND, 80));
    assert!(db.reaches_from("fd00:10::6", FRIEND6, 80));
    assert!(!web.reaches_from("10.0.0.99", FRIEND, 80));
    // Above all where the address is the whole of who is asking.
    assert!(web.reaches_from("10.0.0.5", "169.254.169.254", 80));
    assert!(!web.reaches_from("10.0.0.99", "169.254.169.254", 80));
    assert!(!db.reaches_from("fd00:11::99", FRIEND6, 80));
    // The lease of a neighbour is asked for with the neighbour's MAC.
    assert!(!web.is_answered(68, "255.255.255.255", 67, &dhcp_for(DB)));
    // And with another MAC than its own it sends nothing at all.
    web.run("ip link set eth0 address 52:54:00:99:99:99");
    assert!(!web.reaches_from("10.0.0.5", FRIEND, 80));
}

/// Without IPv4 a guest finds its address by itself, from what this node
/// advertises, and that address is judged like the one the port was given.
#[tokio::test]
async fn an_ipv6_guest_may_use_the_address_it_makes_for_itself() {
    if !in_a_namespace("an_ipv6_guest_may_use_the_address_it_makes_for_itself") {
        return;
    }
    let site = Site::new().await;
    create_security_group(&site.store, RULES, vec![from_range("2001:db8:113::9/128")]).await;
    let web = site.guest(WEB_GUEST, WEB, "fd00:10::5", &[RULES]).await;
    let db = site.guest(DB_GUEST, DB, "fd00:10::6", &[]).await;
    let made = |port| {
        let mac = velstra_cloud_model::network::parse_mac(&mac_of(port)).unwrap();
        let [a, b, c, d, e, f] = mac.map(u16::from);
        format!(
            "fd00:10::{:x}:{:x}:{:x}:{:x}",
            (a ^ 2) << 8 | b,
            c << 8 | 0xff,
            0xfe00 | d,
            e << 8 | f
        )
    };
    web.run(&format!("ip addr add {}/64 dev eth0 nodad", made(WEB)));
    db.run(&format!("ip addr add {}/64 dev eth0 nodad", made(DB)));
    site.pass().await;
    assert!(db.reaches_from(&made(DB), FRIEND6, 80));
    assert!(site.lets_in(FRIEND6, &made(WEB)));
    assert!(!site.lets_in(STRANGER6, &made(WEB)));
}

/// Most systems begin what they begin from an address nobody gave them and nobody
/// was told of. It is the guest's as long as it is nobody else's.
#[tokio::test]
async fn an_ipv6_guest_may_choose_addresses_that_are_nobodys() {
    if !in_a_namespace("an_ipv6_guest_may_choose_addresses_that_are_nobodys") {
        return;
    }
    let (webs, dbs, named) = ("fd00:10::a:b:c:1", "fd00:10::a:b:c:2", "fd00:10::77");
    for routed in [false, true] {
        bridged_frames_are_routed_ones(routed);
        let site = Site::new().await;
        let friends = vec![
            from_range(&format!("{named}/128")),
            from_range(&format!("{FRIEND6}/128")),
            to_range(&format!("{FRIEND6}/128")),
        ];
        create_security_group(&site.store, RULES, friends).await;
        let web = site.guest(WEB_GUEST, WEB, "fd00:10::5", &[RULES]).await;
        let db = site.guest(DB_GUEST, DB, "fd00:10::6", &[]).await;
        let agent = first_hop(&site.store, &site.vmm);
        agent.resync().await;
        let takes = |guest: &Host, address: &str| {
            guest.run(&format!("ip addr add {address}/64 dev eth0 nodad"))
        };
        takes(&web, webs);
        takes(&db, dbs);
        assert!(db.reaches_from(dbs, FRIEND6, 80) && db.reaches_from(dbs, STRANGER6, 80));
        // Its rules are for whatever it sends from.
        assert!(web.reaches_from(webs, FRIEND6, 80));
        assert!(!web.reaches_from(webs, STRANGER6, 80));
        assert!(!db.reaches_from(dbs, "fd00:10::5", 80));
        assert!(
            !db.reaches_from("fd00:10::6", webs, 80),
            "br_netfilter {routed}"
        );
        // Nobody begins anything with it from elsewhere.
        assert!(site.lets_in(FRIEND6, "fd00:10::6") && !site.lets_in(FRIEND6, dbs));

        // Not what a rule names, nor what the node has, nor what somebody uses,
        // also after a pass that finds nothing to do.
        agent.resync().await;
        for others in [named, "fd00:10::5", "fd00:10::1", webs] {
            takes(&db, others);
            assert!(!db.reaches_from(others, FRIEND6, 80), "{others}");
        }
        assert!(web.reaches_from(webs, FRIEND6, 80));
        assert!(!site.lets_in(FRIEND6, webs));
    }
}

/// A guest that joins or leaves has the table written again. Whose the chosen
/// addresses are outlasts that, for a new agent as well.
#[tokio::test]
async fn a_chosen_address_stays_its_owners_when_the_table_is_written_again() {
    if !in_a_namespace("a_chosen_address_stays_its_owners_when_the_table_is_written_again") {
        return;
    }
    let site = Site::new().await;
    let chosen = "fd00:10::a:b:c:1";
    let web = site.guest(WEB_GUEST, WEB, "fd00:10::5", &[]).await;
    let db = site.guest(DB_GUEST, DB, "fd00:10::6", &[]).await;
    site.pass().await;
    for guest in [&web, &db] {
        guest.run(&format!("ip addr add {chosen}/64 dev eth0 nodad"));
    }
    assert!(web.reaches_from(chosen, FRIEND6, 80));
    let table = || says("nft list table bridge velstra-antispoof");
    let before = table();
    let third = "projects/p1/ports/third";
    let _third = site
        .guest("projects/p1/instances/third", third, "fd00:10::7", &[])
        .await;
    site.pass().await;
    assert!(!before.contains(&tap_of(third)) && table().contains(&tap_of(third)));
    // The other one speaks first.
    assert!(!db.reaches_from(chosen, FRIEND6, 80), "{}", table());
    assert!(web.reaches_from(chosen, FRIEND6, 80));
    // And it does not begin anew with every table.
    assert!(!table().contains("expires 1h"), "{}", table());
}

/// Nor can it be had while the node cannot set up the segment again.
#[tokio::test]
async fn a_chosen_address_stays_its_owners_while_ip_refuses_the_segment() {
    if !in_a_namespace("a_chosen_address_stays_its_owners_while_ip_refuses_the_segment") {
        return;
    }
    let site = Site::new().await;
    let chosen = "fd00:10::a:b:c:1";
    let web = site.guest(WEB_GUEST, WEB, "fd00:10::5", &[]).await;
    let db = site.guest(DB_GUEST, DB, "fd00:10::6", &[]).await;
    site.pass().await;
    for guest in [&web, &db] {
        guest.run(&format!("ip addr add {chosen}/64 dev eth0 nodad"));
    }
    assert!(web.reaches_from(chosen, FRIEND6, 80));
    let _ip = Refusing::new("ip", "addr replace fd00:10::1/64");
    for _ in 0..2 {
        site.pass().await;
        assert!(!db.reaches_from(chosen, FRIEND6, 80));
        assert!(web.reaches_from(chosen, FRIEND6, 80));
    }
}

/// The node remembers every neighbour it hears of, and has room for so many.
#[tokio::test]
async fn a_guest_chooses_only_so_many_addresses() {
    if !in_a_namespace("a_guest_chooses_only_so_many_addresses") {
        return;
    }
    let site = Site::new().await;
    let db = site.guest(DB_GUEST, DB, "fd00:10::6", &[]).await;
    site.pass().await;
    db.run(
        "for i in $(seq 1000 1199); do ip addr add fd00:10::$i/64 dev eth0 nodad;
         ping -c 1 -W 1 -I fd00:10::$i fd00:10::1 >/dev/null & done; wait",
    );
    let heard = says("ip -6 neigh show");
    let of = heard.matches("fd00:10::1").count();
    assert!((1..=64).contains(&of), "{of}: {heard}");
    assert!(db.reaches_from("fd00:10::6", FRIEND6, 80));
}

/// A neighbour's default route is an address of the node nobody gave out either.
#[tokio::test]
async fn a_guest_does_not_answer_for_the_router() {
    if !in_a_namespace("a_guest_does_not_answer_for_the_router") {
        return;
    }
    let site = Site::new().await;
    let web = site.guest(WEB_GUEST, WEB, "fd00:10::5", &[]).await;
    let db = site.guest(DB_GUEST, DB, "fd00:10::6", &[]).await;
    let agent = first_hop(&site.store, &site.vmm);
    agent.resync().await;
    // A new bridge gets this address a moment after its first guest is on it.
    tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
    agent.resync().await;
    let router = link_local_of(&bridge_of(WEB));
    web.run(&format!(
        "ip -6 route replace default via {router} dev eth0"
    ));
    assert!(web.reaches(FRIEND6, 80));
    let of_the_router = || {
        let known = web.says(&format!("ip -6 neigh show {router}"));
        let mut words = known.split_whitespace();
        words.by_ref().find(|word| *word == "lladdr");
        words.next().unwrap().to_string()
    };
    let was = of_the_router();
    // "It is me", to everybody and over whatever they knew.
    db.claims(&router, &mac_of(DB));
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert_eq!(of_the_router(), was);
    assert!(web.reaches(FRIEND6, 80));
}

#[tokio::test]
async fn a_port_without_an_address_sends_nothing_but_the_question_for_one() {
    if !in_a_namespace("a_port_without_an_address_sends_nothing_but_the_question_for_one") {
        return;
    }
    let site = Site::new().await;
    run("ip addr add 169.254.169.254/32 dev lo");
    let _metadata = serve_here(80);
    let asked = record_here(67);
    let web = site.guest(WEB_GUEST, WEB, "10.0.0.5", &[]).await;
    site.change_port(WEB, |spec| spec.address = None).await;
    site.pass().await;
    assert!(!web.reaches(FRIEND, 80));
    assert!(!web.reaches("169.254.169.254", 80));
    assert!(!site.lets_in(FRIEND, "10.0.0.5"));
    // As a client asks that has none yet, and as no client asks.
    web.is_answered(68, "255.255.255.255", 67, &dhcp_for(WEB));
    web.run("ip addr flush dev eth0 scope global; ip route add default dev eth0");
    web.is_answered(68, "255.255.255.255", 67, &dhcp_for(WEB));
    web.is_answered(68, "255.255.255.255", 67, &dhcp_for(DB));
    let only = format!("0.0.0.0 {}", dhcp_for(WEB));
    assert_eq!(asked.heard(), [only], "{}", counted_for(&web, WEB));
}

fn to_range(cidr: &str) -> SecurityRule {
    SecurityRule {
        direction: Direction::Egress,
        ..from_range(cidr)
    }
}

/// Two guests on one segment never pass the node's routing, and each has its own
/// say: what the one lets in does not decide what the other may send.
#[tokio::test]
async fn neighbours_are_judged_by_the_rules_of_both() {
    if !in_a_namespace("neighbours_are_judged_by_the_rules_of_both") {
        return;
    }
    for (here, there, all) in [
        ("10.0.0.5", "10.0.0.6", "0.0.0.0/0"),
        ("fd00:10::5", "fd00:10::6", "::/0"),
    ] {
        for routed in [false, true] {
            bridged_frames_are_routed_ones(routed);
            let host = if here.contains(':') { 128 } else { 32 };
            let site = Site::new().await;
            let group = |id| format!("projects/p1/security-groups/{id}");
            let rules = [
                ("open", vec![from_range(all), to_range(all)]),
                ("not-out", vec![from_range(all), to_range("192.0.2.0/24")]),
                ("other", vec![from_range("192.0.2.0/24"), to_range(all)]),
                ("this", vec![from_range(&format!("{there}/{host}"))]),
                ("members", vec![from_group(&group("open"))]),
            ];
            for (id, rules) in rules {
                create_security_group(&site.store, &group(id), rules).await;
            }
            let _web = site.guest(WEB_GUEST, WEB, here, &[&group("open")]).await;
            let db = site.guest(DB_GUEST, DB, there, &[&group("open")]).await;
            let agent = first_hop(&site.store, &site.vmm);
            for (webs, dbs, from, passes) in [
                ("open", "open", there, true),
                ("open", "not-out", there, false),
                ("other", "open", there, false),
                ("this", "open", there, true),
                // From whichever of its addresses the guest picks by itself.
                ("members", "open", "", true),
                ("members", "not-out", "", false),
            ] {
                let case = format!("{here} {webs} {dbs}, br_netfilter {routed}");
                for (port, id) in [(WEB, webs), (DB, dbs)] {
                    site.change_port(port, |s| s.security_groups = vec![group(id)])
                        .await;
                }
                agent.resync().await;
                assert_eq!(db.reaches_from(from, here, 80), passes, "{case}");
            }
        }
    }
}

async fn balance(site: &Site) {
    let balancers: TypedStore<LoadBalancerSpec, LoadBalancerStatus> =
        TypedStore::new(site.store.clone(), CELL, "load-balancers");
    let spec = LoadBalancerSpec {
        network: V4.network.into(),
        subnet: V4.name.into(),
        vip: Some("10.0.0.9".into()),
        listeners: vec![Listener {
            protocol: Service::Tcp,
            port: 8443,
            member_port: 80,
        }],
        members: vec![WEB.into()],
        session_affinity: false,
        draining: Default::default(),
    };
    let name = "projects/p1/load-balancers/lb";
    let balancer = Resource::new(meta(name), spec, LoadBalancerStatus::default());
    balancers
        .create(&balancer, &Writer::controller("test"))
        .await
        .unwrap();
}

/// The balancer asks the rules of the member behind it and of the guest in front
/// of it, and a rule that is gone is gone there too.
// The balancer runs beside the test, which waits for it.
#[tokio::test(flavor = "multi_thread")]
async fn a_balancer_asks_the_rules_of_both() {
    if !in_a_namespace("a_balancer_asks_the_rules_of_both") {
        return;
    }
    let site = Site::new().await;
    let _ssh = serve_here(SSH);
    let shut = "projects/p1/security-groups/shut";
    let both = vec![from_range("203.0.113.9/32"), from_range("10.0.0.6/32")];
    create_security_group(&site.store, RULES, both).await;
    let nobody = "192.0.2.0/24";
    create_security_group(
        &site.store,
        shut,
        vec![from_range(nobody), to_range(nobody)],
    )
    .await;
    let _web = site.guest(WEB_GUEST, WEB, "10.0.0.5", &[RULES]).await;
    let db = site.guest(DB_GUEST, DB, "10.0.0.6", &[]).await;
    balance(&site).await;
    let agent = first_hop(&site.store, &site.vmm);
    // Once for the addresses, and once more for what answers behind them.
    agent.resync().await;
    agent.resync().await;
    let through = |from| site.outside.reaches_from(from, "10.0.0.9", 8443);
    assert!(through(FRIEND) && db.reaches("10.0.0.9", 8443));
    assert!(!through(STRANGER));
    assert!(!db.reaches("10.0.0.9", SSH));

    site.change_port(DB, |s| s.security_groups = vec![shut.into()])
        .await;
    agent.resync().await;
    assert!(!db.reaches("10.0.0.9", 8443));

    site.change_port(WEB, |s| s.security_groups = vec![shut.into()])
        .await;
    agent.resync().await;
    assert!(!through(FRIEND));
}

/// A restart of the service that loads the machine's own rules empties the whole
/// ruleset first.
#[tokio::test]
async fn tables_somebody_took_away_come_back() {
    if !in_a_namespace("tables_somebody_took_away_come_back") {
        return;
    }
    let site = Site::new().await;
    let _ssh = serve_here(SSH);
    create_security_group(&site.store, RULES, vec![from_range("203.0.113.9/32")]).await;
    let web = site.guest(WEB_GUEST, WEB, "10.0.0.5", &[RULES]).await;
    let agent = first_hop(&site.store, &site.vmm);
    agent.resync().await;
    assert!(!site.lets_in(STRANGER, "10.0.0.5"));
    run("nft flush ruleset");
    assert!(site.lets_in(STRANGER, "10.0.0.5"));
    agent.resync().await;
    assert!(site.lets_in(FRIEND, "10.0.0.5"));
    assert!(!site.lets_in(STRANGER, "10.0.0.5"));
    assert!(!web.reaches("10.0.0.1", SSH));
}

/// An accept of the operator's own ends the operator's chain and not the packet.
#[tokio::test]
async fn what_the_operator_accepts_opens_none_of_it() {
    if !in_a_namespace("what_the_operator_accepts_opens_none_of_it") {
        return;
    }
    let site = Site::new().await;
    let _ssh = serve_here(SSH);
    run("nft add table inet own");
    for (when, priority) in [("before", -300), ("after", 300)] {
        for hook in ["input", "forward"] {
            run(&format!(
                "nft 'add chain inet own {hook}-{when} {{ type filter hook {hook} priority \
                 {priority}; policy accept; }}; add rule inet own {hook}-{when} accept'"
            ));
        }
    }
    let web = site.guest(WEB_GUEST, WEB, "10.0.0.5", &[]).await;
    let (guest, port) = ("projects/p2/instances/db", "projects/p2/ports/db");
    let _db = site.guest_on(THEIRS4, guest, port, "10.1.0.6", &[]).await;
    site.pass().await;
    assert!(web.reaches(FRIEND, 80));
    assert!(!web.reaches("10.0.0.1", SSH) && !web.reaches("10.1.0.6", 80));
}

/// On a node that is not the first hop the tap itself is an interface of the
/// machine, with an address the kernel gave it.
#[tokio::test]
async fn a_tap_that_leads_nowhere_does_not_lead_to_the_node() {
    if !in_a_namespace("a_tap_that_leads_nowhere_does_not_lead_to_the_node") {
        return;
    }
    let site = Site::new().await;
    let _ssh = serve_here(SSH);
    let web = site.guest(WEB_GUEST, WEB, "fd00:10::5", &[]).await;
    run("sysctl -qw net.ipv6.conf.all.forwarding=1");
    bare_tap(&site.store, &site.vmm).resync().await;
    assert!(site.vmm.is_running(WEB_GUEST));
    let tap = link_local_of(&tap_of(WEB));
    assert!(!web.reaches(&format!("{tap}%eth0"), SSH));
    assert!(!web.pings(&format!("{tap}%eth0")));
}

/// On a network of the machine's own nobody here hands out addresses, and the
/// rules are entered by the tap.
#[tokio::test]
async fn rules_hold_on_a_bridge_of_the_operators() {
    if !in_a_namespace("rules_hold_on_a_bridge_of_the_operators") {
        return;
    }
    let site = Site::new().await;
    run("ip link add br-lan type bridge; ip link set br-lan up");
    let lan = Host::behind("lan0", "02:00:00:00:02:09");
    run("ip link set lan0 master br-lan; ip link set lan0 up");
    lan.run("ip addr add 192.168.7.9/24 dev eth0; ip addr add 192.168.7.10/24 dev eth0");
    site.put_on_bridge("br-lan").await;
    create_security_group(&site.store, RULES, vec![from_range("192.168.7.9/32")]).await;
    let web = site.guest(WEB_GUEST, WEB, "10.0.0.5", &[RULES]).await;
    web.run("ip addr add 192.168.7.5/24 dev eth0");
    site.change_port(WEB, |spec| spec.address = None).await;
    site.pass().await;
    assert!(site.vmm.is_running(WEB_GUEST));
    assert!(lan.reaches_from("192.168.7.9", "192.168.7.5", 80));
    assert!(!lan.reaches_from("192.168.7.10", "192.168.7.5", 80));
}
