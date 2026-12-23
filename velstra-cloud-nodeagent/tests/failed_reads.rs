//! What an agent does while the cell cannot be read.
//!
//! One rule, held against every collection it reads: a read that fails says
//! nothing about the cell, so nothing about a running guest changes.

mod common;

use std::{path::PathBuf, sync::Arc, time::Duration};

use common::*;
use velstra_cloud_model::{
    access::Writer,
    loadbalancer::{LoadBalancer, LoadBalancerSpec, LoadBalancerStatus},
    meta::ConditionStatus,
    resources::{FloatingIp, FloatingIpSpec, FloatingIpStatus},
    security::{Direction, PortRange, Protocol, Remote, ResolvedRule, SecurityRule},
};
use velstra_cloud_nodeagent::{Agent, FakeDatapath, FakeVmm, Fault, GuestView, localnet::LocalNet};
use velstra_cloud_store::{Expect, Store, TypedStore};

const NODE: &str = "node-a";
const GUEST: &str = "projects/p1/instances/running";
const PORT: &str = "projects/p1/ports/running";
const OTHER: &str = "projects/p1/instances/second";
const OTHER_PORT: &str = "projects/p1/ports/second";
const GROUP: &str = "projects/p1/security-groups/web";
const FRIENDS: &str = "projects/p1/security-groups/friends";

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

fn https_from(remote: Remote) -> SecurityRule {
    SecurityRule {
        direction: Direction::Ingress,
        protocol: Protocol::Tcp,
        ports: Some(PortRange { from: 443, to: 443 }),
        remote,
    }
}

/// A cell with one guest on one node, in a group, behind a balancer, with a
/// public address.
struct Cell {
    store: Arc<dyn Store>,
    flaky: Arc<Brittle>,
    vmm: FakeVmm,
    datapath: FakeDatapath,
}

impl Cell {
    async fn new() -> Self {
        let inner = store();
        let flaky = Brittle::wrapping(inner.clone());
        create_node(&inner, NODE).await;
        create_network(&inner, "10.0.0.0/24", "10.0.0.1").await;
        create_security_group(
            &inner,
            GROUP,
            vec![
                https_from(Remote::Cidr("0.0.0.0/0".into())),
                https_from(Remote::Group(FRIENDS.into())),
            ],
        )
        .await;
        create_security_group(&inner, FRIENDS, vec![]).await;
        create_port_in_groups(&inner, PORT, "10.0.0.5/24", NODE, &[GROUP]).await;
        create_instance(&inner, GUEST, Some(NODE), Some(NODE), &[PORT]).await;
        create_public_address(&inner).await;
        create_balancer(&inner).await;
        Self {
            store: inner,
            flaky,
            vmm: FakeVmm::new(),
            datapath: FakeDatapath::new().holding_rules_elsewhere(),
        }
    }

    /// An agent on this node, as if just started.
    fn agent(&self) -> Agent {
        node_agent(self.flaky.clone(), NODE, &self.vmm, &self.datapath)
    }

    async fn add_second_guest(&self) {
        create_port_in_groups(&self.store, OTHER_PORT, "10.0.0.6/24", NODE, &[GROUP]).await;
        create_instance(&self.store, OTHER, Some(NODE), Some(NODE), &[OTHER_PORT]).await;
    }

    /// Make a stored object one this build cannot read, or put it back.
    async fn overwrite(&self, kind: &str, name: &str, with: Vec<u8>) -> Vec<u8> {
        let key = velstra_cloud_store::key_for(CELL, kind, name);
        let entry = self.store.get(&key).await.unwrap().expect(name);
        self.store
            .put(&key, with, Expect::Revision(entry.revision))
            .await
            .unwrap();
        entry.value
    }

    async fn garble(&self, kind: &str, name: &str) -> Vec<u8> {
        self.overwrite(kind, name, b"{\"meta\":\"from another time\"}".to_vec())
            .await
    }

    fn seen(&self, agent: &Agent) -> Seen {
        Seen {
            running: self.vmm.is_running(GUEST),
            starts: self.vmm.count(Fault::Start, GUEST),
            rules: self.datapath.rules_programmed(PORT),
            wired: self.datapath.is_programmed(PORT),
            images: self.vmm.cached_images().into_iter().collect(),
            told: agent
                .guests()
                .all()
                .iter()
                .map(|view| (**view).clone())
                .collect(),
        }
    }
}

/// Everything about the running guest that a reader of the cell could spoil.
#[derive(Clone, Debug, PartialEq)]
struct Seen {
    running: bool,
    starts: usize,
    rules: Option<Vec<ResolvedRule>>,
    wired: bool,
    images: Vec<String>,
    told: Vec<GuestView>,
}

async fn create_public_address(store: &Arc<dyn Store>) {
    let floating: TypedStore<FloatingIpSpec, FloatingIpStatus> =
        TypedStore::new(store.clone(), CELL, "floatingips");
    floating
        .create(
            &FloatingIp::new(
                meta("projects/p1/floatingips/f1"),
                FloatingIpSpec {
                    port: PORT.into(),
                    address: Some("203.0.113.7".into()),
                    delivery: velstra_cloud_model::public::Delivery::Routed,
                    ..Default::default()
                },
                FloatingIpStatus::default(),
            ),
            &Writer::controller("test"),
        )
        .await
        .unwrap();
}

async fn create_balancer(store: &Arc<dyn Store>) {
    let balancers: TypedStore<LoadBalancerSpec, LoadBalancerStatus> =
        TypedStore::new(store.clone(), CELL, "load-balancers");
    balancers
        .create(
            &LoadBalancer::new(
                meta("projects/p1/load-balancers/lb"),
                LoadBalancerSpec {
                    subnet: "projects/p1/subnets/s1".into(),
                    vip: Some("10.0.0.9".into()),
                    ..Default::default()
                },
                LoadBalancerStatus::default(),
            ),
            &Writer::controller("test"),
        )
        .await
        .unwrap();
}

async fn node_condition(cell: &Cell) -> Option<velstra_cloud_model::meta::Condition> {
    read_node(&cell.store, NODE)
        .await
        .status
        .conditions
        .iter()
        .find(|c| c.kind == "CellRead")
        .cloned()
}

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
    let agent = cell.agent();
    agent.resync().await;

    cell.flaky.stop_answering("ports");
    for _ in 0..3 {
        agent.pretend_last_report_was(Duration::from_secs(600));
        agent.resync().await;
        assert!(cell.vmm.is_running(GUEST), "stopped over a list of ports");
    }

    // Cut off altogether is another matter, and what the deadline is for.
    cell.flaky.stop_answering("nodes");
    agent.pretend_last_report_was(Duration::from_secs(600));
    agent.resync().await;
    assert!(!cell.vmm.is_running(GUEST));
}

// ---- the node that is its guests' first hop ------------------------------

/// `ip` and `nft` as files that note what they were asked.
struct Machine {
    dir: PathBuf,
}

impl Machine {
    fn new(name: &str) -> Self {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("failed-reads-{name}-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("settings/ipv4")).unwrap();
        let log = dir.join("log");
        for (tool, body) in [
            // A machine without anything on it, as far as it says.
            (
                "ip",
                format!("#!/bin/sh\necho \"ip $*\" >> {}\n", log.display()),
            ),
            (
                "nft",
                format!(
                    "#!/bin/sh\ncase \"$*\" in *list*) exit 1;; esac\n{{ echo \"nft $*\"; cat; }} >> {}\n",
                    log.display()
                ),
            ),
        ] {
            let path = dir.join(tool);
            std::fs::write(&path, body).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        Self { dir }
    }

    fn first_hop(&self) -> LocalNet {
        LocalNet::in_dir("vt", &self.dir)
    }

    /// Everything done to the machine since this was last asked.
    fn done(&self) -> String {
        let log = self.dir.join("log");
        let said = std::fs::read_to_string(&log).unwrap_or_default();
        let _ = std::fs::remove_file(&log);
        said.lines()
            // Looking is not doing.
            .filter(|l| !l.contains("show"))
            .map(|l| format!("{l}\n"))
            .collect()
    }
}

impl Drop for Machine {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn first_hop_agent(cell: &Cell, machine: &Machine) -> Agent {
    node_agent(cell.flaky.clone(), NODE, &cell.vmm, &cell.datapath)
        .with_first_hop(machine.first_hop())
}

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
