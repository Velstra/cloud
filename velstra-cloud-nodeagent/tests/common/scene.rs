//! One guest on one node, in a group, behind a balancer, with a public address,
//! and ways to break what the node reads about it.

use std::{path::PathBuf, sync::Arc};

use velstra_cloud_model::{
    access::Writer,
    loadbalancer::{LoadBalancer, LoadBalancerSpec, LoadBalancerStatus},
    resources::{FloatingIp, FloatingIpSpec, FloatingIpStatus},
    security::{Direction, PortRange, Protocol, Remote, ResolvedRule, SecurityRule},
};
use velstra_cloud_nodeagent::{Agent, FakeDatapath, FakeVmm, Fault, GuestView, localnet::LocalNet};
use velstra_cloud_store::{Expect, Store, TypedStore};

use super::*;

pub const NODE: &str = "node-a";
pub const GUEST: &str = "projects/p1/instances/running";
pub const PORT: &str = "projects/p1/ports/running";
pub const OTHER: &str = "projects/p1/instances/second";
pub const OTHER_PORT: &str = "projects/p1/ports/second";
pub const GROUP: &str = "projects/p1/security-groups/web";
pub const FRIENDS: &str = "projects/p1/security-groups/friends";

pub fn https_from(remote: Remote) -> SecurityRule {
    SecurityRule {
        direction: Direction::Ingress,
        protocol: Protocol::Tcp,
        ports: Some(PortRange { from: 443, to: 443 }),
        remote,
    }
}

/// A cell with one guest on one node, in a group, behind a balancer, with a
/// public address.
pub struct Cell {
    pub store: Arc<dyn Store>,
    pub flaky: Arc<Brittle>,
    pub vmm: FakeVmm,
    pub datapath: FakeDatapath,
    /// What outlives the agent on this machine.
    pub disk: tempfile::TempDir,
}

impl Cell {
    pub async fn new() -> Self {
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
            disk: tempfile::tempdir().unwrap(),
        }
    }

    /// An agent on this node, as if just started.
    pub fn agent(&self) -> Agent {
        node_agent(self.flaky.clone(), NODE, &self.vmm, &self.datapath).pretend_no_networks()
    }

    /// The same, with a disk: it knows what an earlier agent knew.
    pub fn agent_with_disk(&self) -> Agent {
        self.agent_that_shares(true)
    }

    /// And other nodes have the directory of its guests as well, or not.
    pub fn agent_that_shares(&self, is_shared: bool) -> Agent {
        let mut config = velstra_cloud_nodeagent::AgentConfig::new(NODE, REGION, CELL);
        config.shared_state = is_shared;
        config.guests_file = Some(self.disk.path().join("guests.json"));
        Agent::new(
            self.flaky.clone(),
            config,
            Arc::new(self.vmm.clone()),
            Arc::new(self.datapath.clone()),
        )
        .pretend_no_networks()
    }

    /// Recovery starts this guest on another node if this one is lost and the other one
    /// has its disk.
    pub async fn may_be_recovered(&self, guest: &str) {
        edit_instance(&self.store, guest, |spec| {
            spec.on_node_loss = velstra_cloud_model::ha::OnNodeLoss::Restart
        })
        .await;
    }

    pub async fn add_second_guest(&self) {
        create_port_in_groups(&self.store, OTHER_PORT, "10.0.0.6/24", NODE, &[GROUP]).await;
        create_instance(&self.store, OTHER, Some(NODE), Some(NODE), &[OTHER_PORT]).await;
    }

    /// Make a stored object one this build cannot read, or put it back.
    pub async fn overwrite(&self, kind: &str, name: &str, with: Vec<u8>) -> Vec<u8> {
        let key = velstra_cloud_store::key_for(CELL, kind, name);
        let entry = self.store.get(&key).await.unwrap().expect(name);
        self.store
            .put(&key, with, Expect::Revision(entry.revision))
            .await
            .unwrap();
        entry.value
    }

    pub async fn garble(&self, kind: &str, name: &str) -> Vec<u8> {
        self.overwrite(kind, name, b"{\"meta\":\"from another time\"}".to_vec())
            .await
    }

    /// Make a stored object one this build cannot read as a whole and can still
    /// read all but one field of.
    pub async fn spoil(&self, kind: &str, name: &str, with: serde_json::Value) -> Vec<u8> {
        let key = velstra_cloud_store::key_for(CELL, kind, name);
        let entry = self.store.get(&key).await.unwrap().expect(name);
        let mut document: serde_json::Value = serde_json::from_slice(&entry.value).unwrap();
        for (field, value) in with.as_object().unwrap() {
            document["spec"][field] = value.clone();
        }
        self.overwrite(kind, name, serde_json::to_vec(&document).unwrap())
            .await
    }

    pub fn seen(&self, agent: &Agent) -> Seen {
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
pub struct Seen {
    pub running: bool,
    pub starts: usize,
    pub rules: Option<Vec<ResolvedRule>>,
    pub wired: bool,
    pub images: Vec<String>,
    pub told: Vec<GuestView>,
}

pub const PUBLIC: &str = "subnets/public-v4";

/// The cell's public range, 203.0.113.0/24, on an external network.
pub async fn create_public_range(store: &Arc<dyn Store>) {
    let writer = Writer::controller("test");
    let network = NetworkSpec {
        host_bridge: String::new(),
        vni: 4710,
        mtu: 1450,
        external: true,
        announce: Default::default(),
    };
    TypedStore::<NetworkSpec, NetworkStatus>::new(store.clone(), CELL, "networks")
        .create(
            &Resource::new(meta("networks/public"), network, NetworkStatus::default()),
            &writer,
        )
        .await
        .unwrap();
    let subnet = SubnetSpec {
        network: "networks/public".into(),
        cidr: "203.0.113.0/24".into(),
        gateway: String::new(),
        dns: Vec::new(),
        reserved: Vec::new(),
    };
    TypedStore::<SubnetSpec, SubnetStatus>::new(store.clone(), CELL, "subnets")
        .create(
            &Resource::new(meta(PUBLIC), subnet, SubnetStatus::default()),
            &writer,
        )
        .await
        .unwrap();
}

pub async fn create_public_address(store: &Arc<dyn Store>) {
    create_public_range(store).await;
    let floating: TypedStore<FloatingIpSpec, FloatingIpStatus> =
        TypedStore::new(store.clone(), CELL, "floatingips");
    floating
        .create(
            &FloatingIp::new(
                meta("projects/p1/floatingips/f1"),
                FloatingIpSpec {
                    subnet: PUBLIC.into(),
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

pub async fn create_balancer(store: &Arc<dyn Store>) {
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

pub async fn node_condition(cell: &Cell) -> Option<velstra_cloud_model::meta::Condition> {
    read_node(&cell.store, NODE)
        .await
        .status
        .conditions
        .iter()
        .find(|c| c.kind == "CellRead")
        .cloned()
}

/// `ip` and `nft` as files that note what they were asked.
pub struct Machine {
    pub dir: PathBuf,
}

impl Machine {
    pub fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("failed-reads-{name}-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("settings/ipv4")).unwrap();
        std::fs::create_dir_all(dir.join("modules/nf_conntrack_bridge")).unwrap();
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
            velstra_cloud_nodeagent::fake::write_script(&path, body);
        }
        Self { dir }
    }

    /// Whether the kernel can follow a connection across a bridge.
    pub fn tracks_bridges(&self, can: bool) {
        let module = self.dir.join("modules/nf_conntrack_bridge");
        match can {
            true => std::fs::create_dir_all(module).unwrap(),
            false => std::fs::remove_dir(module).unwrap(),
        }
    }

    /// Have `nft` there or not.
    pub fn has_nft(&self, has: bool) {
        let (here, away) = (self.dir.join("nft"), self.dir.join("nft.away"));
        match has {
            true => std::fs::rename(away, here).unwrap(),
            false => std::fs::rename(here, away).unwrap(),
        }
    }

    pub fn first_hop(&self) -> LocalNet {
        LocalNet::in_dir("vt", &self.dir)
    }

    /// Everything done to the machine since this was last asked.
    pub fn done(&self) -> String {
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

pub fn first_hop_agent(cell: &Cell, machine: &Machine) -> Agent {
    cell.agent().with_first_hop(machine.first_hop())
}
