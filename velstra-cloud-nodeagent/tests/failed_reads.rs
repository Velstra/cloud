//! What an agent does while the cell cannot be read.
//!
//! One rule, held against every collection it reads: a read that fails says
//! nothing about the cell, so nothing about a running guest changes.

mod common;

use std::time::Duration;

use common::{scene::*, *};
use velstra_cloud_model::{
    access::Writer,
    assignment::Assignee,
    meta::{ConditionStatus, Timestamp},
    share::Share,
};
use velstra_cloud_nodeagent::Fault;

/// Every collection a pass reads.
const READ: [&str; 14] = [
    "ports",
    "security-groups",
    "networks",
    "subnets",
    "images",
    "instances",
    "migrations",
    "attachments",
    "load-balancers",
    "floatingips",
    "captures",
    "bgp-peers",
    "ceph-clusters",
    "nodes",
];

#[tokio::test]
async fn a_read_that_fails_changes_nothing_about_a_running_guest() {
    for kind in READ {
        let cell = Cell::new().await;
        let agent = cell.agent();
        agent.resync().await;
        agent.resync().await;
        let before = cell.seen(&agent);
        assert!(before.running && before.wired);
        assert_eq!(before.rules.as_ref().map(Vec::len), Some(1), "{before:?}");
        assert_eq!(before.told.len(), 1);

        cell.flaky.stop_answering(kind);
        let first = agent.resync().await;
        assert_eq!(cell.seen(&agent), before, "one failed read of {kind}");
        for _ in 0..4 {
            agent.resync().await;
        }
        assert_eq!(cell.seen(&agent), before, "five failed reads of {kind}");
        // A cell without Ceph is told apart from one that cannot be asked by
        // nobody, and the pass has never counted it.
        if !["ceph-clusters", "bgp-peers"].contains(&kind) {
            assert!(first.failures > 0, "{kind} failed and nothing says so");
        }

        cell.flaky.answer_again();
        let after = agent.resync().await;
        assert_eq!(after.failures, 0, "{kind}: {after:?}");
        assert_eq!(cell.seen(&agent), before, "{kind} answers again");
    }
}

/// The harder half: the agent was restarted, and has nothing to remember.
#[tokio::test]
async fn an_agent_that_starts_into_a_failing_read_leaves_the_guest_as_it_found_it() {
    for kind in READ {
        let cell = Cell::new().await;
        let earlier = cell.agent();
        earlier.resync().await;
        earlier.resync().await;
        let before = cell.seen(&earlier);

        cell.flaky.stop_answering(kind);
        let agent = cell.agent();
        for _ in 0..3 {
            agent.resync().await;
        }
        let now = cell.seen(&agent);
        // What the metadata service answers is this process's own and starts
        // empty; everything that is on the machine is as it was.
        assert_eq!(
            Seen {
                told: before.told.clone(),
                ..now
            },
            before,
            "{kind} did not answer a new agent"
        );

        cell.flaky.answer_again();
        agent.resync().await;
        assert_eq!(cell.seen(&agent), before, "{kind} answers again");
    }
}

#[tokio::test]
async fn an_object_that_cannot_be_read_is_not_an_object_that_is_gone() {
    for (kind, name) in [
        ("security-groups", GROUP),
        ("ports", PORT),
        ("instances", GUEST),
        ("networks", "projects/p1/networks/n1"),
        ("subnets", "projects/p1/subnets/s1"),
        ("images", IMAGE),
        ("floatingips", "projects/p1/floatingips/f1"),
        ("load-balancers", "projects/p1/load-balancers/lb"),
    ] {
        let cell = Cell::new().await;
        let agent = cell.agent();
        agent.resync().await;
        agent.resync().await;
        let before = cell.seen(&agent);

        let good = cell.garble(kind, name).await;
        for _ in 0..3 {
            agent.resync().await;
        }
        assert_eq!(cell.seen(&agent), before, "{name} became unreadable");
        let said = node_condition(&cell).await.expect("nothing on the node");
        assert_eq!(said.status, ConditionStatus::False);
        assert!(said.message.contains(name), "{said:?}");

        cell.overwrite(kind, name, good).await;
        agent.resync().await;
        assert_eq!(cell.seen(&agent), before);
        assert_eq!(
            node_condition(&cell).await.unwrap().status,
            ConditionStatus::True
        );
    }
}

/// A list answered from a copy that is behind.
#[tokio::test]
async fn an_object_missing_from_a_list_is_asked_for_before_it_is_taken_to_be_gone() {
    for name in [PORT, GUEST] {
        let cell = Cell::new().await;
        let agent = cell.agent();
        agent.resync().await;
        agent.resync().await;
        let before = cell.seen(&agent);

        cell.flaky.lag_behind_on(name);
        for _ in 0..3 {
            let pass = agent.resync().await;
            assert_eq!(pass.failures, 0, "{pass:?}");
        }
        assert_eq!(cell.seen(&agent), before, "{name} was not in the list");
        assert_eq!(
            read_port(&cell.store, PORT).await.status.node.as_deref(),
            Some(NODE)
        );
    }
}

#[tokio::test]
async fn failing_reads_are_said_on_the_node_from_the_third_on() {
    for kind in ["security-groups", "ports"] {
        let cell = Cell::new().await;
        let agent = cell.agent();
        agent.resync().await;
        assert!(node_condition(&cell).await.is_none());

        cell.flaky.stop_answering(kind);
        agent.resync().await;
        agent.resync().await;
        assert!(node_condition(&cell).await.is_none(), "{kind}");
        agent.resync().await;
        let said = node_condition(&cell).await.expect("three in a row");
        assert_eq!(said.status, ConditionStatus::False);
        assert_eq!(said.reason, "ReadsFailing");
        assert!(said.message.contains(&kind.replace('-', " ")), "{said:?}");

        cell.flaky.answer_again();
        agent.resync().await;
        assert_eq!(
            node_condition(&cell).await.unwrap().status,
            ConditionStatus::True
        );
    }
}

/// A guest nobody has started yet has nothing to keep. It begins closed.
#[tokio::test]
async fn a_new_guest_whose_groups_cannot_be_read_starts_closed_and_opens_later() {
    let cell = Cell::new().await;
    cell.flaky.stop_answering("security-groups");
    let agent = cell.agent();
    agent.resync().await;
    assert!(cell.vmm.is_running(GUEST));
    assert_eq!(cell.datapath.rules_programmed(PORT), Some(vec![]));

    cell.flaky.answer_again();
    agent.resync().await;
    assert_eq!(cell.datapath.rules_programmed(PORT).unwrap().len(), 1);
}

#[tokio::test]
async fn a_new_guest_does_not_wait_for_what_it_has_no_part_in() {
    for kind in ["load-balancers", "floatingips", "captures", "ceph-clusters"] {
        let cell = Cell::new().await;
        let agent = cell.agent();
        agent.resync().await;
        cell.flaky.stop_answering(kind);
        cell.add_second_guest().await;
        agent.resync().await;
        assert!(
            cell.vmm.is_running(OTHER),
            "{kind} kept a guest from starting"
        );
        assert_eq!(cell.datapath.rules_programmed(OTHER_PORT).unwrap().len(), 1);
    }
}

/// An image nobody could look up is not "no image": the guest waits for it, and
/// gets no empty disk under its name.
#[tokio::test]
async fn a_new_guest_whose_image_cannot_be_looked_up_gets_no_empty_disk() {
    let cell = Cell::new().await;
    cell.flaky.stop_answering("images");
    let agent = cell.agent();
    agent.resync().await;
    assert!(!cell.vmm.is_running(GUEST));
    assert_eq!(cell.vmm.count(Fault::Disk, GUEST), 0);
    let stored = read_instance(&cell.store, GUEST).await;
    let said = condition(&stored.status.conditions, "HostActions");
    assert!(said.message.contains("cannot be read"), "{said:?}");

    cell.flaky.answer_again();
    agent.resync().await;
    assert!(cell.vmm.is_running(GUEST));
}

/// A node stops its guests when nobody has heard from it for long enough. A
/// node that says it is alive has been heard from, whatever it cannot read.
#[tokio::test]
async fn a_node_that_still_reports_does_not_stop_its_guests_over_a_list() {
    let cell = Cell::new().await;
    let nodes = nodes(&cell.store);
    let mut node = read_node(&cell.store, NODE).await;
    node.spec.fence_after_s = 60;
    node.meta.generation += 1;
    nodes
        .update(&node, &Writer::controller("test"))
        .await
        .unwrap();
    cell.may_be_recovered(GUEST).await;
    let agent = cell.agent();
    agent.resync().await;

    cell.flaky.stop_answering("ports");
    for _ in 0..3 {
        agent.pretend_last_report_was(Duration::from_secs(50));
        agent.resync().await;
        assert!(cell.vmm.is_running(GUEST), "stopped over a list of ports");
        assert!(agent.last_heard().age(Timestamp::now()).as_secs() < 20);
    }

    // Cut off altogether is another matter, and what the deadline is for.
    cell.flaky.stop_answering("nodes");
    agent.pretend_last_report_was(Duration::from_secs(600));
    agent.resync().await;
    assert!(!cell.vmm.is_running(GUEST));
}

// ---- the node that is its guests' first hop ------------------------------

/// Whether the firewall was written, and written without this guest's rule.
fn opened(done: &str) -> bool {
    done.contains("table inet") && !done.contains("443")
}

#[tokio::test]
async fn the_first_hop_is_left_as_it_is_while_a_read_fails() {
    for kind in READ {
        let cell = Cell::new().await;
        let machine = Machine::new(&format!("known-{kind}"));
        let agent = first_hop_agent(&cell, &machine);
        agent.resync().await;
        let built = machine.done();
        assert!(built.contains("443"), "no firewall was written: {built}");
        assert!(
            built.contains("10.0.0.9/32"),
            "no balancer address: {built}"
        );
        assert!(built.contains("203.0.113.7"), "no public address: {built}");
        agent.resync().await;
        let settled = machine.done();

        cell.flaky.stop_answering(kind);
        for _ in 0..4 {
            agent.resync().await;
            let done = machine.done();
            // The same steps as on a pass that read everything, or none.
            assert!(
                done.is_empty() || done == settled,
                "{kind} did not answer, and this was done:\n{done}\ninstead of:\n{settled}"
            );
        }
    }
}

/// A guest with rules on a machine that cannot apply them does not start, the
/// machine says why, and what is running is not touched.
#[tokio::test]
async fn a_node_that_cannot_filter_starts_no_guest_with_rules_and_says_so() {
    type Break = fn(&Machine, bool);
    let cases: [(&str, Break, &str); 2] = [
        (
            "ModuleMissing",
            Machine::tracks_bridges,
            "nf_conntrack_bridge",
        ),
        ("NotWritten", Machine::has_nft, "nftables"),
    ];
    for (reason, works, named) in cases {
        let cell = Cell::new().await;
        let machine = Machine::new(&format!("cannot-{reason}"));
        first_hop_agent(&cell, &machine).resync().await;
        assert!(cell.vmm.is_running(GUEST));
        let told = async || read_node(&cell.store, NODE).await.status.conditions;
        assert!(told().await.iter().all(|c| c.kind != "GuestsFiltered"));

        works(&machine, false);
        cell.add_second_guest().await;
        let agent = first_hop_agent(&cell, &machine);
        for _ in 0..3 {
            agent.resync().await;
        }
        assert!(!cell.vmm.is_running(OTHER), "{reason}");
        assert!(cell.vmm.is_running(GUEST), "{reason}");
        let said = told().await;
        let said = condition(&said, "GuestsFiltered");
        assert_eq!(
            (said.status, said.reason.as_str()),
            (ConditionStatus::False, reason)
        );
        assert!(said.message.contains(named), "{said:?}");

        works(&machine, true);
        for _ in 0..3 {
            agent.resync().await;
        }
        assert!(cell.vmm.is_running(OTHER), "{reason}");
        let said = told().await;
        assert_eq!(
            condition(&said, "GuestsFiltered").status,
            ConditionStatus::True
        );
    }
}

#[tokio::test]
async fn a_new_agent_does_not_rewrite_a_firewall_it_cannot_work_out() {
    for kind in READ {
        let cell = Cell::new().await;
        let machine = Machine::new(&format!("new-{kind}"));
        first_hop_agent(&cell, &machine).resync().await;
        machine.done();

        cell.flaky.stop_answering(kind);
        cell.add_second_guest().await;
        let agent = first_hop_agent(&cell, &machine);
        for _ in 0..3 {
            agent.resync().await;
            let done = machine.done();
            assert!(!opened(&done), "{kind} did not answer:\n{done}");
            assert!(!done.contains(" del "), "{kind} did not answer:\n{done}");
        }
        // With no way to put anything in front of it, no wire for the new one.
        if kind == "security-groups" {
            assert!(!cell.datapath.is_programmed(OTHER_PORT));
            let stored = read_instance(&cell.store, OTHER).await;
            let said = condition(&stored.status.conditions, "HostActions");
            assert!(said.message.contains("cannot be read"), "{said:?}");
        }
        if kind == "load-balancers" {
            assert!(
                cell.vmm.is_running(OTHER),
                "a balancer kept a guest waiting"
            );
        }

        cell.flaky.answer_again();
        agent.resync().await;
        agent.resync().await;
        assert!(cell.vmm.is_running(OTHER), "{kind} answers again");
    }
}

#[tokio::test]
async fn a_new_agent_that_cannot_read_the_group_of_a_guest_leaves_its_firewall() {
    for (kind, name) in [("security-groups", GROUP), ("ports", PORT)] {
        let cell = Cell::new().await;
        let machine = Machine::new(&format!("garbled-{kind}"));
        first_hop_agent(&cell, &machine).resync().await;
        machine.done();

        cell.garble(kind, name).await;
        let agent = first_hop_agent(&cell, &machine);
        for _ in 0..3 {
            agent.resync().await;
            let done = machine.done();
            assert!(!opened(&done) && !done.contains(" del "), "{name}:\n{done}");
        }
        assert!(cell.vmm.is_running(GUEST) && cell.datapath.is_programmed(PORT));
    }
}

/// Nothing failed here: the group a rule admits is read, and nobody is in it.
/// "Nobody" is what the firewall then has to say, and not nothing.
#[tokio::test]
async fn a_rule_that_admits_an_empty_group_closes_the_port() {
    let cell = Cell::new().await;
    let machine = Machine::new("empty-group");
    let closed = "projects/p1/security-groups/closed";
    create_security_group(
        &cell.store,
        closed,
        vec![https_from(velstra_cloud_model::security::Remote::Group(
            FRIENDS.into(),
        ))],
    )
    .await;
    create_port_in_groups(&cell.store, OTHER_PORT, "10.0.0.6/24", NODE, &[closed]).await;
    create_instance(&cell.store, OTHER, Some(NODE), Some(NODE), &[OTHER_PORT]).await;
    first_hop_agent(&cell, &machine).resync().await;
    let done = machine.done();
    let inbound = done
        .lines()
        .find(|l| l.contains("ip daddr 10.0.0.6") && l.contains("jump"))
        .unwrap_or_else(|| panic!("inbound is judged by nobody:\n{done}"));
    let chain = inbound.split_whitespace().last().unwrap();
    assert!(
        done.contains(&format!("chain {chain} {{\n    counter drop")),
        "{done}"
    );
}

/// Put this object on another node, and leave of it what the API tells this one.
async fn give_to_another(cell: &Cell, kind: &str, name: &str) {
    let share = Share::empty(Assignee::Node(NODE.into()));
    let key = velstra_cloud_store::key_for(CELL, kind, name);
    let entry = cell.store.get(&key).await.unwrap().unwrap();
    let mut document: serde_json::Value = serde_json::from_slice(&entry.value).unwrap();
    document["spec"]["node"] = "node-b".into();
    document["status"]["node"] = "node-b".into();
    let short = share.shorten(kind, &document).unwrap();
    cell.overwrite(kind, name, short.to_string().into_bytes())
        .await;
}

/// Of a port that is another node's by now an agent is told whose it is, and not
/// which groups it is in. While its tap is still here it lets nothing through.
#[tokio::test]
async fn a_port_that_is_another_nodes_is_not_taken_for_one_without_rules() {
    let cell = Cell::new().await;
    let machine = Machine::new("anothers");
    let agent = first_hop_agent(&cell, &machine);
    agent.resync().await;
    assert!(machine.done().contains("443"));
    give_to_another(&cell, "ports", PORT).await;
    give_to_another(&cell, "instances", GUEST).await;
    agent.resync().await;
    let done = machine.done();
    assert!(
        done.contains("iifname \"vt-running\" counter drop"),
        "{done}"
    );
    assert!(!done.contains("203.0.113.7"), "{done}");
}

/// The same with a guest beside it that nobody can read, and that may be the one
/// that uses it: what is in force stays.
#[tokio::test]
async fn a_port_told_in_short_that_may_be_in_use_keeps_its_rules() {
    let cell = Cell::new().await;
    let machine = Machine::new("anothers-in-use");
    first_hop_agent(&cell, &machine).resync().await;
    machine.done();
    give_to_another(&cell, "ports", PORT).await;
    cell.garble("instances", GUEST).await;
    let agent = first_hop_agent(&cell, &machine);
    agent.resync().await;
    let done = machine.done();
    assert!(!opened(&done), "{done}");
}
