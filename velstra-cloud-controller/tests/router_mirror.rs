//! Two tenant networks route to each other because a router said so.
//!
//! The same shape as `network_mirror`, and for the same reason: a routed
//! context that exists only in the control plane's model is a tenant who
//! declared a router and got no routing. So this test declares **nothing** on
//! the fabric. It starts a real fabric, runs the two controllers, and asks the
//! fabric what it knows.
//!
//! It also exercises the pair together, which is the arrangement that actually
//! ships: the network controller says what a VNI is, and only then can the
//! router controller say that two VNIs route.

use std::{path::PathBuf, process::Child, sync::Arc, time::Duration};

use velstra_cloud_controller::{network::NetworkController, router::RouterController, sweep};
use velstra_cloud_fabric::pb;
use velstra_cloud_model::{
    meta::{Meta, Placement, ResourceName, Timestamp},
    network::{gateway_mac_for, l3_vni_for},
    resources::{
        FABRIC_RELEASE_FINALIZER, NetworkSpec, NetworkStatus, Resource, RouterSpec, RouterStatus,
        SubnetSpec, SubnetStatus,
    },
};
use velstra_cloud_store::{MemoryStore, Store, TypedStore};

const CELL: &str = "cell-1";
const ROUTER: &str = "projects/p1/routers/core";
const EDGE: &str = "projects/p1/routers/edge";
const BLUE: (&str, u32) = ("projects/p1/networks/blue", 6001);
const GREEN: (&str, u32) = ("projects/p1/networks/green", 6002);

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
    async fn start(binary: &PathBuf) -> Option<Self> {
        Self::member(binary, 20971, &["--bootstrap"]).await
    }

    /// One member of a cluster. Without `--bootstrap` it waits for a leader that it
    /// never hears of, and answers reads from the little it knows.
    async fn member(binary: &PathBuf, listen: u16, more: &[&str]) -> Option<Self> {
        // Its own ports, so every fixture in this crate can exist at once.
        let (admin, raft) = (listen + 1, listen + 2);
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
                "--listen",
                &format!("127.0.0.1:{listen}"),
                "--admin-listen",
                &format!("127.0.0.1:{admin}"),
                "--raft-listen",
                &format!("127.0.0.1:{raft}"),
            ])
            .args(more)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .ok()?;
        let me = Self {
            child,
            admin: format!("http://127.0.0.1:{admin}"),
        };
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

type Routers = TypedStore<RouterSpec, RouterStatus>;

async fn create_router(routers: &Routers, name: &str, networks: &[&str]) {
    let spec = RouterSpec {
        networks: networks.iter().map(|n| n.to_string()).collect(),
    };
    routers
        .create(
            &Resource::new(meta(name), spec, RouterStatus::default()),
            &velstra_cloud_model::access::Writer::controller("test"),
        )
        .await
        .unwrap();
}

/// What the API does with a delete: the record stays until its finalizers are off.
async fn mark_deleted(routers: &Routers, name: &str) {
    let mut router = routers.get(name).await.unwrap().unwrap();
    assert!(router.meta.has_finalizer(FABRIC_RELEASE_FINALIZER));
    router.meta.deleted_at = Some(Timestamp::now());
    routers
        .update(
            &router,
            &velstra_cloud_model::access::Writer::controller("test"),
        )
        .await
        .unwrap();
}

/// The names of the routed contexts the fabric holds.
async fn routed(fabric: &Fabric) -> Vec<String> {
    let mut client = velstra_cloud_fabric::connect(&fabric.admin).await.unwrap();
    let known = client.list_ip_vrfs(pb::ListIpVrfsRequest {}).await.unwrap();
    let known = known.into_inner().ip_vrfs;
    known.into_iter().map(|vrf| vrf.name).collect()
}

#[tokio::test]
async fn a_router_makes_two_tenant_networks_route_on_the_real_fabric() {
    let Some(binary) = controller_binary() else {
        eprintln!("skipped: build the fabric controller first (cargo build in ../fabric)");
        return;
    };
    let Some(fabric) = Fabric::start(&binary).await else {
        eprintln!("skipped: the fabric controller would not start here");
        return;
    };

    let raw: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let networks: TypedStore<NetworkSpec, NetworkStatus> =
        TypedStore::new(raw.clone(), CELL, "networks");
    let subnets: TypedStore<SubnetSpec, SubnetStatus> =
        TypedStore::new(raw.clone(), CELL, "subnets");
    let routers: TypedStore<RouterSpec, RouterStatus> =
        TypedStore::new(raw.clone(), CELL, "routers");

    for (i, (name, vni)) in [BLUE, GREEN].into_iter().enumerate() {
        networks
            .create(
                &Resource::new(
                    meta(name),
                    NetworkSpec {
                        host_bridge: String::new(),
                        vni,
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
                    meta(&format!("projects/p1/subnets/s{i}")),
                    SubnetSpec {
                        network: name.into(),
                        cidr: format!("10.3{i}.0.0/24"),
                        gateway: format!("10.3{i}.0.1"),
                        dns: vec![],
                        reserved: vec![],
                    },
                    SubnetStatus::default(),
                ),
                &velstra_cloud_model::access::Writer::controller("test"),
            )
            .await
            .unwrap();
    }
    create_router(&routers, ROUTER, &[BLUE.0, GREEN.0]).await;

    let mut client = velstra_cloud_fabric::connect(&fabric.admin).await.unwrap();
    assert!(
        client
            .list_ip_vrfs(pb::ListIpVrfsRequest {})
            .await
            .unwrap()
            .into_inner()
            .ip_vrfs
            .is_empty(),
        "the fabric already knew a routed context nobody had declared"
    );

    // The networks first — a router may only route VNIs the fabric knows, so a
    // router mirrored before its networks is refused, which is the fabric
    // catching exactly the mistake it should.
    let net_controller = NetworkController::new(
        raw.clone(),
        CELL,
        subnets.clone(),
        Some(fabric.admin.clone()),
    );
    let router_controller = RouterController::new(
        raw.clone(),
        CELL,
        networks.clone(),
        Some(fabric.admin.clone()),
    );

    sweep(&router_controller, &routers).await.unwrap(); // install release guard
    sweep(&router_controller, &routers).await.unwrap();
    let early = routers.get(ROUTER).await.unwrap().unwrap();
    assert!(
        format!("{:?}", early.status.conditions).contains("Refused"),
        "a router over networks the fabric had never heard of claimed to be routed: {:?}",
        early.status.conditions
    );

    sweep(&net_controller, &networks).await.unwrap(); // install release guard
    sweep(&net_controller, &networks).await.unwrap(); // mirror network and subnet
    sweep(&router_controller, &routers).await.unwrap();

    // The proof: the fabric holds one routed context, over both VNIs, with the
    // numbers derived from the router's name — not numbers this test chose and
    // then read back.
    let vrfs = client
        .list_ip_vrfs(pb::ListIpVrfsRequest {})
        .await
        .unwrap()
        .into_inner()
        .ip_vrfs;
    assert_eq!(vrfs.len(), 1, "{vrfs:?}");
    let vrf = &vrfs[0];
    assert_eq!(vrf.name, ROUTER);
    assert_eq!(vrf.l3_vni, l3_vni_for(ROUTER));
    assert_eq!(vrf.gateway_mac, gateway_mac_for(ROUTER));
    let mut got = vrf.networks.clone();
    got.sort_unstable();
    assert_eq!(got, vec![BLUE.1, GREEN.1]);

    // And the router says so about itself, with the numbers an operator needs
    // to recognise the gateway in an ARP table.
    let after = routers.get(ROUTER).await.unwrap().unwrap();
    assert!(
        format!("{:?}", after.status.conditions).contains("Routed"),
        "the router does not record that it reached the fabric: {:?}",
        after.status.conditions
    );
    assert_eq!(after.status.l3_vni, l3_vni_for(ROUTER));
    assert_eq!(after.status.gateway_mac, gateway_mac_for(ROUTER));

    // Restated on the next pass rather than refused — the reason `add_ip_vrf`
    // stopped being create-only in two ways at once.
    sweep(&router_controller, &routers)
        .await
        .expect("a second pass must restate, not fail");
    assert_eq!(
        client
            .list_ip_vrfs(pb::ListIpVrfsRequest {})
            .await
            .unwrap()
            .into_inner()
            .ip_vrfs
            .len(),
        1,
        "a second pass created a second routed context"
    );

    // A deleted router stays until the fabric has let its routed context go. A
    // fabric that does not answer has not.
    mark_deleted(&routers, ROUTER).await;
    let disconnected = RouterController::new(
        raw.clone(),
        CELL,
        networks.clone(),
        Some("http://127.0.0.1:20974".into()),
    );
    sweep(&disconnected, &routers).await.unwrap();
    let kept = routers.get(ROUTER).await.unwrap().expect("the record went");
    assert!(kept.meta.has_finalizer(FABRIC_RELEASE_FINALIZER));
    assert_eq!(routed(&fabric).await, [ROUTER]);

    // Nor has a member that does not list it, because it is not up to date.
    let behind = Fabric::member(&binary, 20975, &[]).await.unwrap();
    assert!(routed(&behind).await.is_empty());
    let asks_it = Some(behind.admin.clone());
    let asks_it = RouterController::new(raw.clone(), CELL, networks.clone(), asks_it);
    sweep(&asks_it, &routers).await.unwrap();
    let kept = routers.get(ROUTER).await.unwrap().expect("the record went");
    assert!(kept.meta.has_finalizer(FABRIC_RELEASE_FINALIZER));

    sweep(&router_controller, &routers).await.unwrap(); // release guard
    assert!(
        routed(&fabric).await.is_empty(),
        "the fabric still routes a tenant whose router is gone"
    );
    sweep(&router_controller, &routers).await.unwrap(); // delete record
    assert!(routers.get(ROUTER).await.unwrap().is_none());

    // Numbers come from names, so two routers can want the same one. The fabric
    // refuses the second, and deleting that one takes nothing from the first.
    let first = pb::IpVrfSpec {
        l3_vni: l3_vni_for(EDGE),
        name: ROUTER.into(),
        gateway_mac: gateway_mac_for(ROUTER),
        networks: vec![BLUE.1],
    };
    client.add_ip_vrf(first).await.unwrap();
    create_router(&routers, EDGE, &[GREEN.0]).await;
    sweep(&router_controller, &routers).await.unwrap(); // install release guard
    sweep(&router_controller, &routers).await.unwrap();
    let refused = routers.get(EDGE).await.unwrap().unwrap();
    assert!(format!("{:?}", refused.status.conditions).contains("Refused"));
    mark_deleted(&routers, EDGE).await;
    sweep(&router_controller, &routers).await.unwrap(); // release guard
    sweep(&router_controller, &routers).await.unwrap(); // delete record
    assert!(routers.get(EDGE).await.unwrap().is_none());
    assert_eq!(routed(&fabric).await, [ROUTER]);
}
