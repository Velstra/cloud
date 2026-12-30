//! The fabric learns about a tenant network from the control plane.
//!
//! This is the gap that made tenant isolation designed-but-not-in-force: the
//! node agent called `create_port` with a VNI, fabric answered `unknown network
//! vni`, and nothing above the nodes had ever said what that VNI was. It passed
//! in the node agent's own test only because that test declared the network
//! itself — its fixture said so out loud, and the gap stayed open anyway.
//!
//! So this test declares **nothing** on the fabric. It starts a real fabric,
//! runs the controller once, and asks the fabric what it knows. If the mirror
//! does not happen, there is nothing there to find.

use std::{path::PathBuf, process::Child, sync::Arc, time::Duration};

use velstra_cloud_controller::{network::NetworkController, sweep};
use velstra_cloud_fabric::pb;
use velstra_cloud_model::{
    meta::{Condition, Meta, Placement, ResourceName, condition},
    resources::{NetworkSpec, NetworkStatus, Resource, SubnetSpec, SubnetStatus},
};
use velstra_cloud_store::{MemoryStore, Store, TypedStore};

const CELL: &str = "cell-1";
const VNI: u32 = 5001;
const NETWORK: &str = "projects/p1/networks/blue";

fn controller_binary() -> Option<PathBuf> {
    for candidate in [
        "../../fabric/target/debug/velstra-controller",
        "../fabric/target/debug/velstra-controller",
    ] {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(candidate);
        if path.exists() {
            return Some(path);
        }
    }
    None
}

/// A fabric controller that stops when it drops.
struct Fabric {
    child: Child,
    admin: String,
}

impl Drop for Fabric {
    fn drop(&mut self) {
        let _ = self.child.kill();
    }
}

/// Whether nothing is already listening here.
///
/// Checked before spawning, because the failure it prevents is silent: a
/// fixture whose port is taken does not fail to start — it connects to
/// whatever *is* there and tests against somebody else's state.
///
/// **20950–20999 belongs to `velstra-cloud-controller`**; the node agent crate
/// has 20900–20949. `cargo test` runs test binaries concurrently, and when the
/// two ranges overlapped this produced three different intermittent failures
/// in three different files, each looking like a bug in whatever it hit.
fn port_is_free(port: u16) -> bool {
    std::net::TcpListener::bind(("127.0.0.1", port)).is_ok()
}

impl Fabric {
    /// On three ports from `first`, so that this fixture, another test's and the
    /// node agent's can all exist.
    async fn start(binary: &PathBuf, first: u16) -> Option<Self> {
        let (listen, admin, raft) = (first, first + 1, first + 2);
        for port in [listen, admin, raft] {
            assert!(
                port_is_free(port),
                "127.0.0.1:{port} is already listening. This fixture would connect to it and \
                 test against somebody else's fabric — which is how an intermittent failure \
                 that looks like a bug in the code under test is really a port collision."
            );
        }
        let _ = std::process::Command::new("ip")
            .args(["link", "set", "lo", "up"])
            .status();
        let child = std::process::Command::new(binary)
            .args([
                "serve",
                "--node-id",
                "1",
                "--peer",
                &format!("1=127.0.0.1:{raft}"),
                "--bootstrap",
                "--listen",
                &format!("127.0.0.1:{listen}"),
                "--admin-listen",
                &format!("127.0.0.1:{admin}"),
                "--raft-listen",
                &format!("127.0.0.1:{raft}"),
            ])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .ok()?;
        let me = Self {
            child,
            admin: format!("http://127.0.0.1:{admin}"),
        };
        // Asked, not slept for.
        for _ in 0..80 {
            if velstra_cloud_fabric::connect(&me.admin).await.is_ok() {
                return Some(me);
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        None
    }
}

fn meta(name: &str) -> Meta {
    Meta::new(
        ResourceName::parse(name).unwrap(),
        Placement::new("eu-central", CELL),
    )
}

#[tokio::test]
async fn a_tenant_network_reaches_the_fabric_without_anybody_declaring_it() {
    let Some(binary) = controller_binary() else {
        eprintln!("skipped: build the fabric controller first (cargo build in ../fabric)");
        return;
    };
    let Some(fabric) = Fabric::start(&binary, 20961).await else {
        eprintln!("skipped: the fabric controller would not start here");
        return;
    };

    let raw: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let networks: TypedStore<NetworkSpec, NetworkStatus> =
        TypedStore::new(raw.clone(), CELL, "networks");
    let subnets: TypedStore<SubnetSpec, SubnetStatus> =
        TypedStore::new(raw.clone(), CELL, "subnets");

    networks
        .create(
            &Resource::new(
                meta(NETWORK),
                NetworkSpec {
                    host_bridge: String::new(),
                    vni: VNI,
                    mtu: 1500,
                    external: false,
                    announce: Default::default(),
                },
                NetworkStatus::default(),
            ),
            &velstra_cloud_model::access::Writer::controller("test"),
        )
        .await
        .unwrap();
    subnets
        .create(
            &Resource::new(
                meta("projects/p1/subnets/s1"),
                SubnetSpec {
                    network: NETWORK.into(),
                    cidr: "10.20.0.0/24".into(),
                    gateway: "10.20.0.1".into(),
                    dns: vec![],
                    reserved: vec![],
                },
                SubnetStatus::default(),
            ),
            &velstra_cloud_model::access::Writer::controller("test"),
        )
        .await
        .unwrap();

    let mut client = velstra_cloud_fabric::connect(&fabric.admin).await.unwrap();

    // A host, which is the one thing a node genuinely does state about itself —
    // the test stands in for a node agent here, and only for that.
    client
        .add_host(pb::HostSpec {
            id: "node-a".into(),
            vtep: "10.10.0.1".into(),
            underlay_iface: "eth0".into(),
            underlay_mac: "02:00:00:00:00:01".into(),
            encap: pb::Encap::Vxlan as i32,
            srv6_locator: String::new(),
            udp_port: 0,
            underlay_mtu: 0,
        })
        .await
        .expect("declaring a host");

    // The proof is a port, because the port is what was broken: before anything
    // mirrored a network, this is where a real cell stopped, with
    // `unknown network vni`.
    let port = |tap: &str| pb::CreatePortRequest {
        network: VNI,
        host: "node-a".into(),
        tap: tap.into(),
        ip: "10.20.0.10".into(),
        policy: None,
        // No opinion: fabric derives it from the address, which is what a caller
        // without a platform-assigned MAC gets.
        mac: None,
        security_group: None,
        router: false,
    };

    let before = client.create_port(port("tap-before")).await;
    let refusal = before
        .expect_err("the fabric accepted a port for a network nobody had declared")
        .message()
        .to_string();
    assert!(
        refusal.contains("unknown network"),
        "the precondition this test is about is not the one that failed: {refusal}"
    );

    // Now the controller says what the network is. Nothing else does.
    let controller = NetworkController::new(
        raw.clone(),
        CELL,
        subnets.clone(),
        Some(fabric.admin.clone()),
    );
    sweep(&controller, &networks).await.unwrap(); // install release guard
    sweep(&controller, &networks).await.unwrap(); // mirror network

    let created = client
        .create_port(port("tap-after"))
        .await
        .expect("a port still could not be created after the network was mirrored")
        .into_inner();

    // And the network says so about itself, so an operator sees it without
    // asking the fabric.
    let after = networks.get(NETWORK).await.unwrap().unwrap();
    let said = format!("{:?}", after.status.conditions);
    assert!(
        said.contains("Mirrored"),
        "the network does not record that it reached the fabric: {said}"
    );

    // Restated on the next pass rather than refused — the whole reason
    // `add_network` stopped being create-only.
    sweep(&controller, &networks)
        .await
        .expect("a second pass must restate, not fail");

    // A deletion must retain the VNI until Fabric releases it. The subnet is
    // already gone from Cloud, but the controller still has to retire its
    // Fabric IPAM reservation before the guarded network record can disappear.
    client
        .remove_port(pb::RemovePortRequest { id: created.id })
        .await
        .unwrap();
    let subnet = subnets
        .get("projects/p1/subnets/s1")
        .await
        .unwrap()
        .unwrap();
    subnets
        .delete(
            "projects/p1/subnets/s1",
            subnet.meta.revision,
            &velstra_cloud_model::access::Writer::controller("test"),
        )
        .await
        .unwrap();
    let mut network = networks.get(NETWORK).await.unwrap().unwrap();
    assert!(
        network
            .meta
            .has_finalizer(velstra_cloud_model::resources::FABRIC_RELEASE_FINALIZER)
    );
    network.meta.deleted_at = Some(velstra_cloud_model::meta::Timestamp::now());
    networks
        .update(
            &network,
            &velstra_cloud_model::access::Writer::controller("test"),
        )
        .await
        .unwrap();
    assert!(networks.get(NETWORK).await.unwrap().is_some());
    let disconnected = NetworkController::new(
        raw.clone(),
        CELL,
        subnets.clone(),
        Some("http://127.0.0.1:20964".into()),
    );
    sweep(&disconnected, &networks).await.unwrap();
    assert!(
        networks
            .get(NETWORK)
            .await
            .unwrap()
            .unwrap()
            .meta
            .has_finalizer(velstra_cloud_model::resources::FABRIC_RELEASE_FINALIZER),
        "a disconnected Fabric must not be treated as a successful release"
    );
    sweep(&controller, &networks).await.unwrap(); // release guard
    sweep(&controller, &networks).await.unwrap(); // delete record
    assert!(networks.get(NETWORK).await.unwrap().is_none());
    let refusal = client
        .create_port(port("tap-after-delete"))
        .await
        .expect_err("Fabric still held a network after Cloud deleted it");
    assert!(refusal.message().contains("unknown network"));
}

/// The number was two networks' before, and the younger one was on the fabric
/// with it. What it left there goes also when the older one cannot be put there
/// itself, and the older one says so while it stays.
#[tokio::test]
async fn an_old_subnet_under_the_number_goes_when_the_network_has_two_of_its_own() {
    let Some(binary) = controller_binary() else {
        eprintln!("skipped: build the fabric controller first (cargo build in ../fabric)");
        return;
    };
    let Some(fabric) = Fabric::start(&binary, 20965).await else {
        eprintln!("skipped: the fabric controller would not start here");
        return;
    };
    let raw: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let networks: TypedStore<NetworkSpec, NetworkStatus> =
        TypedStore::new(raw.clone(), CELL, "networks");
    let subnets: TypedStore<SubnetSpec, SubnetStatus> =
        TypedStore::new(raw.clone(), CELL, "subnets");
    let writer = velstra_cloud_model::access::Writer::controller("test");
    let network = NetworkSpec {
        vni: VNI,
        mtu: 1500,
        ..Default::default()
    };
    let network = Resource::new(meta(NETWORK), network, NetworkStatus::default());
    networks.create(&network, &writer).await.unwrap();
    for (name, range) in [("s1", "10.20.0"), ("s2", "10.21.0")] {
        let subnet = SubnetSpec {
            network: NETWORK.into(),
            cidr: format!("{range}.0/24"),
            gateway: format!("{range}.1"),
            ..Default::default()
        };
        let name = meta(&format!("projects/p1/subnets/{name}"));
        let subnet = Resource::new(name, subnet, SubnetStatus::default());
        subnets.create(&subnet, &writer).await.unwrap();
    }

    let mut client = velstra_cloud_fabric::connect(&fabric.admin).await.unwrap();
    let theirs = "projects/p2/subnets/s";
    client
        .add_network(pb::NetworkSpec {
            vni: VNI,
            name: "projects/p2/networks/red".into(),
            subnet: "10.30.0.0/24".into(),
            default_action: pb::Action::Drop as i32,
            drop_icmp: false,
            inbound_default: pb::InboundDefault::Unspecified as i32,
            strict_link_local: false,
        })
        .await
        .unwrap();
    // One of its own is there as well, from when it was the only one.
    for (id, range) in [(theirs, "10.30.0"), ("projects/p1/subnets/s1", "10.20.0")] {
        client
            .add_subnet(pb::SubnetSpec {
                id: id.into(),
                vni: VNI,
                cidr: format!("{range}.0/24"),
                gateway: format!("{range}.1"),
                ..Default::default()
            })
            .await
            .unwrap();
    }
    let held = client
        .allocate_address(pb::AllocateAddressRequest {
            subnet_id: theirs.into(),
            ..Default::default()
        })
        .await
        .unwrap()
        .into_inner();

    let controller = NetworkController::new(raw, CELL, subnets, Some(fabric.admin.clone()));
    sweep(&controller, &networks).await.unwrap(); // install release guard
    sweep(&controller, &networks).await.unwrap();
    let said = why_not_mirrored(&networks).await;
    assert_eq!(said.reason, "CleanupFailed", "{said:?}");
    assert!(
        said.message
            .contains("another subnet under this network's number")
    );
    assert!(said.message.contains("2 subnets"), "{said:?}");
    assert!(!said.message.contains("p2"), "{said:?}");

    client
        .release_address(pb::ReleaseAddressRequest {
            subnet_id: theirs.into(),
            addr: held.addr,
        })
        .await
        .unwrap();
    sweep(&controller, &networks).await.unwrap();
    let said = why_not_mirrored(&networks).await;
    assert_eq!(said.reason, "Unmirrorable", "{said:?}");
    let left = client.list_subnets(pb::ListSubnetsRequest {}).await;
    let left = left.unwrap().into_inner().subnets;
    let left: Vec<_> = left.iter().map(|s| s.id.as_str()).collect();
    assert_eq!(left, ["projects/p1/subnets/s1"]);
}

async fn why_not_mirrored(networks: &TypedStore<NetworkSpec, NetworkStatus>) -> Condition {
    let network = networks.get(NETWORK).await.unwrap().unwrap();
    condition(&network.status.conditions, "Mirrored")
        .unwrap()
        .clone()
}
