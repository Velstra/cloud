//! What a node that is its guests' first hop lets through, judged by packets.

mod common;
mod wires;

use common::*;
use velstra_cloud_model::{
    handover::{TAKES_THE_GUEST, is_accepted},
    meta::ConditionStatus,
    migration::{MigrationMode, MigrationStatus},
    security::{Direction, SecurityRule},
};
use velstra_cloud_nodeagent::fake::FakeNetwork;
use wires::{
    Host, NODE, Refusing, bare_tap, first_hop, first_hop_reading, in_a_namespace, run, says,
    site::*, tap_of,
};

/// The two ends of the scale, and the proof that this bench can tell an open
/// port from a shut one.
#[tokio::test]
async fn a_port_without_groups_is_open_and_a_rule_lets_in_whom_it_names() {
    if !in_a_namespace("a_port_without_groups_is_open_and_a_rule_lets_in_whom_it_names") {
        return;
    }
    let site = Site::new().await;
    create_security_group(&site.store, RULES, vec![from_range("203.0.113.9/32")]).await;
    let _open = site.guest(DB_GUEST, DB, "10.0.0.6", &[]).await;
    let web = site.guest(WEB_GUEST, WEB, "10.0.0.5", &[RULES]).await;
    site.pass().await;
    assert!(site.vmm.is_running(WEB_GUEST) && site.vmm.is_running(DB_GUEST));
    assert!(site.lets_in(FRIEND, "10.0.0.6") && site.lets_in(STRANGER, "10.0.0.6"));
    assert!(site.lets_in(FRIEND, "10.0.0.5"));
    assert!(!site.lets_in(STRANGER, "10.0.0.5"));
    // And nobody said anything about what it may reach.
    assert!(web.reaches(STRANGER, 80));
}

#[tokio::test]
async fn a_rule_from_a_group_with_nobody_in_it_lets_nobody_in() {
    if !in_a_namespace("a_rule_from_a_group_with_nobody_in_it_lets_nobody_in") {
        return;
    }
    let site = Site::new().await;
    create_security_group(&site.store, FRIENDS, Vec::new()).await;
    create_security_group(&site.store, RULES, vec![from_friends()]).await;
    let web = site.guest(WEB_GUEST, WEB, "10.0.0.5", &[RULES]).await;
    site.pass().await;
    assert!(site.vmm.is_running(WEB_GUEST));
    assert!(!site.lets_in(STRANGER, "10.0.0.5"));
    assert!(web.reaches(FRIEND, 80));
}

/// Outward it is the same question with the other answer to get wrong.
#[tokio::test]
async fn a_rule_to_a_group_with_nobody_in_it_lets_nothing_out() {
    if !in_a_namespace("a_rule_to_a_group_with_nobody_in_it_lets_nothing_out") {
        return;
    }
    let site = Site::new().await;
    let to_friends = SecurityRule {
        direction: Direction::Egress,
        ..from_friends()
    };
    create_security_group(&site.store, FRIENDS, Vec::new()).await;
    create_security_group(&site.store, RULES, vec![to_friends]).await;
    let web = site.guest(WEB_GUEST, WEB, "10.0.0.5", &[RULES]).await;
    site.pass().await;
    assert!(!web.reaches(FRIEND, 80));
    site.elsewhere("friend", FRIEND, &[FRIENDS]).await;
    site.pass().await;
    assert!(web.reaches(FRIEND, 80));
    assert!(!web.reaches(STRANGER, 80));
    assert!(site.lets_in(STRANGER, "10.0.0.5"));
}

#[tokio::test]
async fn a_port_that_names_a_group_that_is_not_there_is_shut() {
    if !in_a_namespace("a_port_that_names_a_group_that_is_not_there_is_shut") {
        return;
    }
    let site = Site::new().await;
    let web = site.guest(WEB_GUEST, WEB, "10.0.0.5", &[RULES]).await;
    site.pass().await;
    assert!(!site.lets_in(STRANGER, "10.0.0.5"));
    assert!(!web.reaches(FRIEND, 80));
}

/// The members of a group are let in wherever they run, and nobody else is.
#[tokio::test]
async fn the_members_of_a_group_on_other_nodes_are_let_in() {
    if !in_a_namespace("the_members_of_a_group_on_other_nodes_are_let_in") {
        return;
    }
    let site = Site::new().await;
    create_security_group(&site.store, FRIENDS, Vec::new()).await;
    create_security_group(&site.store, RULES, vec![from_friends()]).await;
    let _web = site.guest(WEB_GUEST, WEB, "10.0.0.5", &[RULES]).await;
    site.elsewhere("friend", FRIEND, &[FRIENDS]).await;
    site.pass().await;
    assert!(site.lets_in(FRIEND, "10.0.0.5"));
    assert!(!site.lets_in(STRANGER, "10.0.0.5"));

    // One more of them on this node takes nothing away from the others.
    create_port_in_groups(&site.store, DB, "10.0.0.6", NODE, &[FRIENDS]).await;
    site.pass().await;
    assert!(site.lets_in(FRIEND, "10.0.0.5"));
    assert!(!site.lets_in(STRANGER, "10.0.0.5"));
}

/// Written with the length of its subnet, a member's address is still one
/// address.
#[tokio::test]
async fn a_member_lets_in_itself_and_not_its_subnet() {
    if !in_a_namespace("a_member_lets_in_itself_and_not_its_subnet") {
        return;
    }
    let site = Site::new().await;
    create_security_group(&site.store, FRIENDS, Vec::new()).await;
    create_security_group(&site.store, RULES, vec![from_friends()]).await;
    let _web = site.guest(WEB_GUEST, WEB, "10.0.0.5", &[RULES]).await;
    site.elsewhere("friend", "203.0.113.9/24", &[FRIENDS]).await;
    site.pass().await;
    assert!(site.lets_in(FRIEND, "10.0.0.5"));
    assert!(!site.lets_in(STRANGER, "10.0.0.5"));
}

#[tokio::test]
async fn ipv6_is_judged_the_same_way() {
    if !in_a_namespace("ipv6_is_judged_the_same_way") {
        return;
    }
    let site = Site::new().await;
    create_security_group(&site.store, FRIENDS, Vec::new()).await;
    create_security_group(&site.store, RULES, vec![from_friends()]).await;
    let _web = site.guest(WEB_GUEST, WEB, "fd00:10::5", &[RULES]).await;
    let _open = site.guest(DB_GUEST, DB, "fd00:10::6", &[]).await;
    site.pass().await;
    assert!(site.vmm.is_running(WEB_GUEST));
    assert!(site.lets_in(FRIEND6, "fd00:10::6"));
    assert!(!site.lets_in(FRIEND6, "fd00:10::5"));
    site.elsewhere("friend", FRIEND6, &[FRIENDS]).await;
    site.pass().await;
    assert!(site.lets_in(FRIEND6, "fd00:10::5"));
    assert!(!site.lets_in(STRANGER6, "fd00:10::5"));
}

/// `nft` takes a table whole or not at all, and still what one tenant wrote is
/// that tenant's.
#[tokio::test]
async fn a_rule_nft_cannot_read_costs_no_other_port_its_rules() {
    if !in_a_namespace("a_rule_nft_cannot_read_costs_no_other_port_its_rules") {
        return;
    }
    let site = Site::new().await;
    create_security_group(&site.store, RULES, vec![from_range("203.0.113.9/32")]).await;
    let odd = "projects/p1/security-groups/odd";
    create_security_group(&site.store, odd, vec![from_range("203.0.0.0/+8")]).await;
    let _web = site.guest(WEB_GUEST, WEB, "10.0.0.5", &[RULES]).await;
    let _db = site.guest(DB_GUEST, DB, "10.0.0.6", &[odd]).await;
    site.pass().await;
    assert!(site.lets_in(FRIEND, "10.0.0.5"));
    assert!(!site.lets_in(STRANGER, "10.0.0.5"));
    assert!(!site.lets_in(STRANGER, "10.0.0.6"));
}

/// The same for whatever else `nft` may refuse one day: that port is shut, its
/// guest is not started, and the others get their rules.
#[tokio::test]
async fn a_port_nft_refuses_is_shut_and_the_others_get_their_rules() {
    if !in_a_namespace("a_port_nft_refuses_is_shut_and_the_others_get_their_rules") {
        return;
    }
    let site = Site::new().await;
    create_security_group(&site.store, RULES, vec![from_range("203.0.113.9/32")]).await;
    let odd = "projects/p1/security-groups/odd";
    create_security_group(&site.store, odd, vec![from_range("203.0.112.0/20")]).await;
    let _web = site.guest(WEB_GUEST, WEB, "10.0.0.5", &[RULES]).await;
    let _db = site.guest(DB_GUEST, DB, "10.0.0.6", &[odd]).await;
    let agent = first_hop(&site.store, &site.vmm);
    {
        let _nft = Refusing::new("nft", "203.0.112.0/20");
        agent.resync().await;
        assert!(site.vmm.is_running(WEB_GUEST));
        assert!(!site.vmm.is_running(DB_GUEST));
        assert!(site.lets_in(FRIEND, "10.0.0.5"));
        assert!(!site.lets_in(STRANGER, "10.0.0.5"));
        assert!(!site.lets_in(FRIEND, "10.0.0.6"));
        // Said on the node, and not as if it could filter nobody.
        let said = read_node(&site.store, NODE).await.status.conditions;
        let said = condition(&said, "GuestsFiltered");
        assert_eq!(said.reason, "PortsShut");
        assert!(said.message.contains(DB) && !said.message.contains(WEB));
    }
    agent.resync().await;
    assert!(site.vmm.is_running(DB_GUEST));
    assert!(site.lets_in(FRIEND, "10.0.0.6"));
}

/// A subnet no node can be the gateway of. The API takes none, but one may be there.
const NOWHERE6: Subnet = Subnet {
    name: "projects/p2/subnets/nowhere6",
    gateway: "ff05::1",
    ..THEIRS6
};
/// One `ip` puts on a bridge without a word.
const NOWHERE4: Subnet = Subnet {
    name: "projects/p2/subnets/nowhere4",
    gateway: "127.7.0.1",
    ..THEIRS4
};

/// A segment that cannot be set up is its own trouble: its guests do not start, and
/// the node goes on taking the guests of everybody else.
#[tokio::test]
async fn a_segment_that_cannot_be_set_up_costs_no_other_its_guests() {
    if !in_a_namespace("a_segment_that_cannot_be_set_up_costs_no_other_its_guests") {
        return;
    }
    let site = Site::new().await;
    let lost = [
        (
            NOWHERE6,
            "projects/p2/ports/lost6",
            "projects/p2/instances/lost6",
            "ff05::5",
        ),
        (
            NOWHERE4,
            "projects/p2/ports/lost4",
            "projects/p2/instances/lost4",
            "127.7.0.5",
        ),
    ];
    let mut wires = Vec::new();
    for (subnet, port, guest, address) in lost {
        create_subnet(&site.store, subnet).await;
        wires.push(site.plug(subnet, guest, port, address, &[]).await);
    }
    let _web = site.guest(WEB_GUEST, WEB, "10.0.0.5", &[]).await;
    let agent = first_hop(&site.store, &site.vmm);
    for _ in 0..2 {
        agent.resync().await;
        assert!(site.vmm.is_running(WEB_GUEST));
        assert!(site.lets_in(FRIEND, "10.0.0.5"));
        let node = read_node(&site.store, NODE).await;
        let said = condition(&node.status.conditions, "GuestsFiltered");
        assert_eq!(said.reason, "PortsShut", "{}", said.message);
        assert!(!said.message.contains(WEB), "{}", said.message);
        for (_, port, guest, _) in lost {
            assert!(!site.vmm.is_running(guest));
            assert!(said.message.contains(port), "{}", said.message);
        }
        for has_rules in [false, true] {
            assert_eq!(
                velstra_cloud_model::filtering::cannot_take(&node, has_rules),
                None
            );
        }
    }
    assert!(!says("ip addr").contains("127.7.0.1"));
    assert!(!says("nft list ruleset").contains("127.7.0.0/24"));
}

const T_GUEST: &str = "projects/p2/instances/t";
const T: &str = "projects/p2/ports/t";

/// What the node says of its filter, which keeps no guest away from it.
async fn said_and_takes_guests(site: &Site) -> (String, String) {
    let node = read_node(&site.store, NODE).await;
    for has_rules in [false, true] {
        let cannot = velstra_cloud_model::filtering::cannot_take(&node, has_rules);
        assert_eq!(cannot, None);
    }
    let said = condition(&node.status.conditions, "GuestsFiltered");
    (said.reason.clone(), said.message.clone())
}

/// A segment that worked goes on when `ip` refuses to set it up again: a busy node
/// must not cut off who is running there. What is new on it waits.
#[tokio::test]
async fn a_segment_that_worked_stays_open_while_ip_refuses_it() {
    if !in_a_namespace("a_segment_that_worked_stays_open_while_ip_refuses_it") {
        return;
    }
    let site = Site::new().await;
    let _web = site.guest(WEB_GUEST, WEB, "10.0.0.5", &[]).await;
    let guest = site.guest_on(THEIRS4, T_GUEST, T, "10.1.0.5", &[]).await;
    let agent = first_hop(&site.store, &site.vmm);
    agent.resync().await;
    let works = || {
        site.lets_in(FRIEND, "10.0.0.5")
            && site.lets_in(FRIEND, "10.1.0.5")
            && guest.reaches(FRIEND, 80)
            && says("nft list ruleset").contains("ip saddr 10.1.0.0/24")
    };
    assert!(works());
    let (new_guest, new) = ("projects/p2/instances/new", "projects/p2/ports/new");
    let newcomer = {
        let _ip = Refusing::new("ip", "addr replace 10.1.0.1/24");
        // The next agent knows it as well as the one that set it up.
        for agent in [&agent, &first_hop(&site.store, &site.vmm)] {
            agent.resync().await;
            assert!(works());
            let (reason, message) = said_and_takes_guests(&site).await;
            assert_eq!(reason, "SegmentsHeld");
            assert!(message.contains(THEIRS4.name) && !message.contains("shut"));
        }
        let newcomer = site
            .guest_on(THEIRS4, new_guest, new, "10.1.0.6", &[])
            .await;
        agent.resync().await;
        assert!(works());
        assert!(!site.vmm.is_running(new_guest));
        assert!(!newcomer.reaches(FRIEND, 80) && !guest.reaches("10.1.0.6", 80));
        let (reason, message) = said_and_takes_guests(&site).await;
        assert_eq!(reason, "PortsShut");
        assert!(message.contains(new) && !message.contains(&format!("{T}:")));
        assert!(message.contains("go on as they were"), "{message}");
        newcomer
    };
    agent.resync().await;
    assert!(works() && newcomer.reaches(FRIEND, 80) && guest.reaches("10.1.0.6", 80));
    assert!(site.vmm.is_running(new_guest));
}

/// When `ip` does not even say who is on the segment, those who had their rules go on,
/// and nobody starts on a wire that leads nowhere.
#[tokio::test]
async fn a_newcomer_waits_while_nobody_can_say_who_is_on_the_segment() {
    if !in_a_namespace("a_newcomer_waits_while_nobody_can_say_who_is_on_the_segment") {
        return;
    }
    let site = Site::new().await;
    let guest = site.guest_on(THEIRS4, T_GUEST, T, "10.1.0.5", &[]).await;
    let agent = first_hop(&site.store, &site.vmm);
    agent.resync().await;
    let works = || site.lets_in(FRIEND, "10.1.0.5") && guest.reaches(FRIEND, 80);
    assert!(works());
    let (new_guest, new) = ("projects/p2/instances/new", "projects/p2/ports/new");
    let newcomer = {
        let both = "addr replace 10.1.0.1/24'*|*'addr show type bridge";
        let _ip = Refusing::new("ip", both);
        let newcomer = site
            .guest_on(THEIRS4, new_guest, new, "10.1.0.6", &[])
            .await;
        for agent in [&agent, &first_hop(&site.store, &site.vmm)] {
            for _ in 0..2 {
                agent.resync().await;
                assert!(works());
                assert!(!site.vmm.is_running(new_guest));
                let table = says("nft list table bridge velstra-antispoof");
                let closed = format!("iifname \"{}\" counter", tap_of(new));
                assert!(table.contains(&closed), "{table}");
            }
        }
        newcomer
    };
    agent.resync().await;
    assert!(works() && newcomer.reaches(FRIEND, 80));
    assert!(site.vmm.is_running(new_guest));
}

/// It stays open only with its rules: what `nft` refuses is shut there as anywhere.
#[tokio::test]
async fn a_segment_that_goes_on_is_judged_by_the_rules_of_now() {
    if !in_a_namespace("a_segment_that_goes_on_is_judged_by_the_rules_of_now") {
        return;
    }
    let site = Site::new().await;
    create_security_group(&site.store, RULES, vec![from_range("203.0.113.9/32")]).await;
    let odd = "projects/p1/security-groups/odd";
    create_security_group(&site.store, odd, vec![from_range("203.0.112.0/20")]).await;
    let _web = site.guest(WEB_GUEST, WEB, "10.0.0.5", &[]).await;
    let agent = first_hop(&site.store, &site.vmm);
    agent.resync().await;
    assert!(site.lets_in(STRANGER, "10.0.0.5"));
    let _ip = Refusing::new("ip", "addr replace 10.0.0.1/24");
    let in_group = |group: &str| {
        let groups = vec![group.to_string()];
        site.change_port(WEB, |spec| spec.security_groups = groups)
    };
    in_group(RULES).await;
    agent.resync().await;
    assert!(site.lets_in(FRIEND, "10.0.0.5") && !site.lets_in(STRANGER, "10.0.0.5"));
    let _nft = Refusing::new("nft", "203.0.112.0/20");
    in_group(odd).await;
    agent.resync().await;
    assert!(!site.lets_in(FRIEND, "10.0.0.5"));
    let (reason, message) = said_and_takes_guests(&site).await;
    assert_eq!(reason, "PortsShut");
    assert!(message.contains(WEB), "{message}");
}

/// The gateway its guests know stays until the new one is there, and nobody else can
/// take its address.
#[tokio::test]
async fn a_gateway_that_cannot_be_moved_stays_where_it_is() {
    if !in_a_namespace("a_gateway_that_cannot_be_moved_stays_where_it_is") {
        return;
    }
    let site = Site::new().await;
    let guest = site.guest_on(THEIRS4, T_GUEST, T, "10.1.0.5", &[]).await;
    let (six, port6) = ("projects/p2/instances/t6", "projects/p2/ports/t6");
    let guest6 = site.guest_on(THEIRS6, six, port6, "fd00:11::5", &[]).await;
    let agent = first_hop(&site.store, &site.vmm);
    agent.resync().await;
    let works = || guest.reaches(FRIEND, 80) && guest6.reaches(FRIEND6, 80);
    assert!(works());
    let held = |address: &str| says("ip addr").contains(&format!("{address}/"));
    let no_guests = |address: &str| {
        let table = says("nft list table bridge velstra-antispoof");
        table.contains(&format!("{address},")) || table.contains(&format!("{address} "))
    };
    for (subnet, old, new) in [
        (THEIRS4, "10.1.0.1", "10.1.0.254"),
        (THEIRS6, "fd00:11::1", "fd00:11::fe"),
    ] {
        site.move_gateway(subnet, new).await;
        {
            let _ip = Refusing::new("ip", &format!("addr replace {new}/"));
            for _ in 0..2 {
                agent.resync().await;
                assert!(works() && held(old) && !held(new));
                assert!(subnet.prefix_len == 24 || no_guests(old));
            }
        }
        agent.resync().await;
        assert!(!held(old) && held(new));
    }
}

/// A bridge without an address of its own takes the lowest of its wires, and a guest
/// that joins would change the address its neighbours know their gateway by.
#[tokio::test]
async fn a_guest_that_joins_leaves_the_others_their_gateway() {
    if !in_a_namespace("a_guest_that_joins_leaves_the_others_their_gateway") {
        return;
    }
    let site = Site::new().await;
    let wire = |port: &str, mac: &str| run(&format!("ip link set w{} address {mac}", tap_of(port)));
    let web = site.guest(WEB_GUEST, WEB, "10.0.0.5", &[]).await;
    let db = site.guest(DB_GUEST, DB, "10.0.0.6", &[]).await;
    wire(WEB, "02:00:00:00:00:20");
    wire(DB, "02:00:00:00:00:30");
    site.pass().await;
    assert!(web.reaches(FRIEND, 80) && db.reaches(FRIEND, 80));
    let third = "projects/p1/ports/third";
    let _third = site
        .guest("projects/p1/instances/third", third, "10.0.0.7", &[])
        .await;
    wire(third, "02:00:00:00:00:01");
    site.pass().await;
    assert!(web.reaches(FRIEND, 80) && db.reaches(FRIEND, 80));
}

/// A guest waits for its rules, however long they take.
#[tokio::test]
async fn a_guest_does_not_start_before_its_rules_are_in_force() {
    if !in_a_namespace("a_guest_does_not_start_before_its_rules_are_in_force") {
        return;
    }
    let site = Site::new().await;
    create_security_group(&site.store, RULES, vec![from_range("203.0.113.9/32")]).await;
    let _web = site.guest(WEB_GUEST, WEB, "10.0.0.5", &[RULES]).await;
    {
        let _nft = Refusing::new("nft", "velstra-filter");
        let agent = first_hop(&site.store, &site.vmm);
        // The second pass finds the wire programmed, and still no rules.
        for _ in 0..2 {
            agent.resync().await;
            assert!(!site.vmm.is_running(WEB_GUEST));
        }
        let status = read_instance(&site.store, WEB_GUEST).await.status;
        let said = condition(&status.conditions, "HostActions");
        assert!(said.message.contains(WEB), "{}", said.message);
    }
    site.pass().await;
    assert!(site.vmm.is_running(WEB_GUEST));
    assert!(!site.lets_in(STRANGER, "10.0.0.5"));
}

/// Nor is one stopped elsewhere for a node that cannot put its rules in force.
#[tokio::test]
async fn a_cold_move_waits_until_its_rules_can_be_in_force() {
    if !in_a_namespace("a_cold_move_waits_until_its_rules_can_be_in_force") {
        return;
    }
    let mut site = Site::new().await;
    site.vmm = FakeNetwork::new().host(NODE);
    create_security_group(&site.store, RULES, vec![from_range("203.0.113.9/32")]).await;
    let from = "node-b";
    create_node(&site.store, from).await;
    create_port_in_groups(&site.store, WEB, "10.0.0.5", from, &[RULES]).await;
    create_instance(&site.store, WEB_GUEST, Some(from), Some(from), &[WEB]).await;
    let _wire = Host::behind(&format!("w{}", tap_of(WEB)), &mac_of(WEB));
    let migration = "projects/p1/migrations/m";
    let (mode, status) = (MigrationMode::Reboot, MigrationStatus::default());
    create_migration(&site.store, migration, WEB_GUEST, from, NODE, mode, status).await;
    let agent = first_hop(&site.store, &site.vmm);
    {
        let _nft = Refusing::new("nft", "velstra-filter");
        for _ in 0..3 {
            agent.resync().await;
        }
        let status = read_migration(&site.store, migration).await.status;
        let said = condition(&status.conditions, TAKES_THE_GUEST);
        assert_eq!(said.status, ConditionStatus::False);
        let why = format!("the rules of {WEB} are not in force");
        assert!(said.message.contains(&why), "{}", said.message);
    }
    agent.resync().await;
    let said = read_migration(&site.store, migration).await;
    assert!(is_accepted(&said), "{:?}", said.status.conditions);
}

/// The rules do not wait for the rest of the first hop, and what fails there for the
/// whole node is not taken for the trouble of one segment.
#[tokio::test]
async fn a_node_that_cannot_translate_still_gets_its_rules() {
    if !in_a_namespace("a_node_that_cannot_translate_still_gets_its_rules") {
        return;
    }
    let site = Site::new().await;
    create_security_group(&site.store, RULES, vec![from_range("203.0.113.9/32")]).await;
    let _web = site.guest(WEB_GUEST, WEB, "10.0.0.5", &[RULES]).await;
    let _nft = Refusing::new("nft", "type nat hook postrouting");
    site.pass().await;
    let node = read_node(&site.store, NODE).await;
    let said = condition(&node.status.conditions, "GuestsFiltered");
    assert_eq!(said.reason, "NotWritten", "{}", said.message);
    let table = says("nft list table inet velstra-filter");
    assert!(table.contains("203.0.113.9 tcp dport 80"), "{table}");
}

/// A new agent on a node whose guests are running: what was shut stays shut the
/// whole time, and what was open and allowed goes on.
#[tokio::test]
async fn a_new_agent_opens_nothing_and_cuts_nothing_that_is_allowed() {
    if !in_a_namespace("a_new_agent_opens_nothing_and_cuts_nothing_that_is_allowed") {
        return;
    }
    let site = Site::new().await;
    create_security_group(&site.store, FRIENDS, Vec::new()).await;
    create_security_group(&site.store, RULES, vec![from_friends()]).await;
    site.elsewhere("friend", FRIEND, &[FRIENDS]).await;
    let _web = site.guest(WEB_GUEST, WEB, "10.0.0.5", &[RULES]).await;
    site.pass().await;
    let mut talk = site.outside.talk_to("10.0.0.5", 80);
    assert!(talk.goes_on());
    let vmm = site.vmm.clone();
    let store = site.store.clone();
    let passes = std::thread::spawn(move || {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        for _ in 0..5 {
            runtime.block_on(first_hop(&store, &vmm).resync());
        }
    });
    let mut tried = 0;
    while !passes.is_finished() || tried < 5 {
        assert!(!site.lets_in(STRANGER, "10.0.0.5"), "attempt {tried}");
        assert!(talk.goes_on(), "attempt {tried}");
        tried += 1;
    }
    passes.join().unwrap();
}

/// The tables a node has from version 0.1.0, for one guest with one rule.
fn tables_of_0_1_0(port: &str, address: &str, from: &str) -> String {
    let (tap, mac) = (tap_of(port), mac_of(port));
    format!(
        "flush ruleset
         table bridge velstra-antispoof {{
           chain claims {{
             type filter hook prerouting priority dstnat; policy accept;
             iifname \"{tap}\" jump claim-{tap}
           }}
           chain claim-{tap} {{
             ether saddr != {mac} counter drop
             arp operation request arp saddr ip {address} counter accept
             arp operation reply arp saddr ip {address} counter accept
             ip saddr {address} counter accept
             ip saddr 0.0.0.0 udp dport 67 counter accept
             counter drop
           }}
         }}
         table inet velstra-filter {{
           chain forward {{
             type filter hook forward priority filter; policy accept;
             ct state established,related counter accept
             ip daddr {address} jump {tap}-in
           }}
           chain {tap}-in {{
             ip saddr {from} tcp dport 80 counter accept
             counter drop
           }}
         }}"
    )
}

/// An upgraded agent finds the tables of the version before it and connections that
/// go through them.
#[tokio::test]
async fn an_upgrade_goes_from_one_firewall_to_the_next_without_a_gap() {
    if !in_a_namespace("an_upgrade_goes_from_one_firewall_to_the_next_without_a_gap") {
        return;
    }
    let site = Site::new().await;
    create_security_group(&site.store, RULES, vec![from_range("203.0.113.9/32")]).await;
    let web = site.guest(WEB_GUEST, WEB, "10.0.0.5", &[RULES]).await;
    site.pass().await;
    let before = tables_of_0_1_0(WEB, "10.0.0.5", FRIEND);
    run(&format!("nft -f - <<\"END\"\n{before}\nEND"));
    assert!(!says("nft list tables").contains("velstra-host"));
    let mut from_outside = site.outside.talk_to("10.0.0.5", 80);
    let mut from_the_guest = web.talk_to(FRIEND, 80);
    assert!(from_outside.goes_on() && from_the_guest.goes_on());

    let vmm = site.vmm.clone();
    let store = site.store.clone();
    let passes = std::thread::spawn(move || {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let agent = first_hop(&store, &vmm);
        for _ in 0..3 {
            runtime.block_on(agent.resync());
        }
    });
    let mut tried = 0;
    while !passes.is_finished() || tried < 5 {
        assert!(!site.lets_in(STRANGER, "10.0.0.5"), "attempt {tried}");
        assert!(from_outside.goes_on(), "attempt {tried}");
        assert!(from_the_guest.goes_on(), "attempt {tried}");
        tried += 1;
    }
    passes.join().unwrap();
    assert!(says("nft list tables").contains("velstra-host"));
    assert!(site.lets_in(FRIEND, "10.0.0.5"));
}

/// An agent that starts while nobody can tell it the groups knows nothing about
/// what its guests may do, and that is not the same as "anything".
#[tokio::test]
async fn groups_nobody_can_read_change_nothing_and_start_nobody() {
    if !in_a_namespace("groups_nobody_can_read_change_nothing_and_start_nobody") {
        return;
    }
    let site = Site::new().await;
    create_security_group(&site.store, RULES, vec![from_range("203.0.113.9/32")]).await;
    let _web = site.guest(WEB_GUEST, WEB, "10.0.0.5", &[RULES]).await;
    site.pass().await;
    let _db = site.guest(DB_GUEST, DB, "10.0.0.6", &[RULES]).await;
    let cell = ApiShaped::new(site.store.clone(), NODE).without_groups();
    let agent = first_hop_reading(&site.store, &site.vmm, cell);
    for _ in 0..2 {
        agent.resync().await;
        assert!(site.vmm.is_running(WEB_GUEST));
        assert!(!site.vmm.is_running(DB_GUEST));
        assert!(site.lets_in(FRIEND, "10.0.0.5"));
        assert!(!site.lets_in(STRANGER, "10.0.0.5"));
    }
    site.pass().await;
    assert!(site.vmm.is_running(DB_GUEST));
}

/// A node that only gives a wire refuses a port with rules, and one whose rules
/// come to nothing has rules.
#[tokio::test]
async fn a_bare_tap_refuses_a_port_that_would_have_to_be_shut() {
    if !in_a_namespace("a_bare_tap_refuses_a_port_that_would_have_to_be_shut") {
        return;
    }
    let site = Site::new().await;
    create_security_group(&site.store, FRIENDS, Vec::new()).await;
    create_security_group(&site.store, RULES, vec![from_friends()]).await;
    let _web = site.guest(WEB_GUEST, WEB, "10.0.0.5", &[RULES]).await;
    let _db = site.guest(DB_GUEST, DB, "10.0.0.6", &[]).await;
    let agent = bare_tap(&site.store, &site.vmm);
    for _ in 0..2 {
        agent.resync().await;
        assert!(site.vmm.is_running(DB_GUEST));
        assert!(!site.vmm.is_running(WEB_GUEST));
    }
}
