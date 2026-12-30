//! What leads to another project comes off the fabric where it is programmed already.
//!
//! The controllers put nothing there for an object that names something of another
//! project. What is there from before is the subject here, on a real fabric:
//! `reconcile` is called without the question that the loop asks first.

mod common;
#[path = "common/fabric.rs"]
mod fabric;

use common::{CELL, Cell};
use fabric::Fabric;
use velstra_cloud_controller::{
    Reconciler, floating_ip::FloatingIpController, load_balancer::LoadBalancerController,
    network::NetworkController, router::RouterController, runner::sweep,
};
use velstra_cloud_fabric::{Connected, pb};
use velstra_cloud_model::{
    access::Writer,
    loadbalancer::{Listener, LoadBalancerSpec, LoadBalancerStatus, Protocol},
    meta::{Timestamp, condition},
    public::Delivery,
    references::NOT_OF_THIS_PROJECT,
    resources::*,
};
use velstra_cloud_store::TypedStore;

const HOST: &str = "node-a";
const BLUE: &str = "projects/p1/networks/blue";
const GREEN: &str = "projects/p1/networks/green";
const THEIRS: &str = "projects/p2/networks/blue";
const NETWORKS: [(&str, &str, u32); 3] = [
    (BLUE, "10.41.0", 7101),
    (GREEN, "10.42.0", 7102),
    (THEIRS, "10.43.0", 7103),
];
const SUBNET: &str = "projects/p1/subnets/blue";
const OWN_PORT: &str = "projects/p1/ports/web";
const THEIR_PORT: &str = "projects/p2/ports/web";

/// Three networks of two projects, and a port of each project on the first of them.
struct Site {
    cell: Cell,
    fabric: Fabric,
    client: Connected,
}

impl Site {
    async fn new(base: u16) -> Option<Self> {
        let fabric = Fabric::start(base).await?;
        let cell = Cell::new();
        for (name, range, vni) in NETWORKS {
            let spec = NetworkSpec {
                vni,
                mtu: 1500,
                ..Default::default()
            };
            cell.put("networks", name, spec, NetworkStatus::default())
                .await;
            let spec = SubnetSpec {
                network: name.into(),
                cidr: format!("{range}.0/24"),
                gateway: format!("{range}.1"),
                ..Default::default()
            };
            let subnet = name.replace("networks", "subnets");
            cell.put("subnets", &subnet, spec, SubnetStatus::default())
                .await;
        }
        let client = velstra_cloud_fabric::connect(&fabric.admin).await.unwrap();
        let mut site = Self {
            cell,
            fabric,
            client,
        };
        let networks = NetworkController::new(
            site.cell.0.clone(),
            CELL,
            site.cell.of("subnets"),
            site.at_the_fabric(),
        );
        for _ in 0..2 {
            sweep(&networks, &site.cell.of("networks")).await.unwrap();
        }
        let host = pb::HostSpec {
            id: HOST.into(),
            vtep: "10.10.0.1".into(),
            underlay_iface: "eth0".into(),
            underlay_mac: "02:00:00:00:00:01".into(),
            encap: pb::Encap::Vxlan as i32,
            ..Default::default()
        };
        site.client.add_host(host).await.unwrap();
        site.port(OWN_PORT, "10.41.0.10", "vt-own").await;
        site.port(THEIR_PORT, "10.41.0.11", "vt-theirs").await;
        Some(site)
    }

    fn at_the_fabric(&self) -> Option<String> {
        Some(self.fabric.admin.clone())
    }

    async fn port(&mut self, name: &str, address: &str, tap: &str) {
        let spec = PortSpec {
            network: BLUE.into(),
            subnet: SUBNET.into(),
            address: Some(address.into()),
            ..Default::default()
        };
        let status = PortStatus {
            node: Some(HOST.into()),
            tap_device: Some(tap.into()),
            ..Default::default()
        };
        self.cell.put("ports", name, spec, status).await;
        let port = pb::CreatePortRequest {
            network: NETWORKS[0].2,
            host: HOST.into(),
            tap: tap.into(),
            ip: address.into(),
            policy: None,
            mac: None,
            security_group: None,
            router: false,
        };
        self.client.create_port(port).await.unwrap();
    }

    async fn routed(&mut self) -> Vec<pb::IpVrfSpec> {
        let all = self.client.list_ip_vrfs(pb::ListIpVrfsRequest {}).await;
        all.unwrap().into_inner().ip_vrfs
    }

    async fn floating(&mut self) -> Vec<pb::FloatingIpInfo> {
        let all = self.client.list_floating_ips(pb::ListFloatingIpsRequest {});
        all.await.unwrap().into_inner().floating_ips
    }

    async fn balanced(&mut self) -> Vec<pb::LoadBalancerSpec> {
        let all = self
            .client
            .list_load_balancers(pb::ListLoadBalancersRequest {});
        all.await.unwrap().into_inner().load_balancers
    }
}

/// As a controller did that did not ask whose the names are.
async fn program<R: Reconciler>(c: &R, store: &TypedStore<R::Spec, R::Status>, name: &str) {
    for _ in 0..3 {
        let object = store.get(name).await.unwrap().unwrap();
        c.reconcile(name, Some(&object)).await.unwrap();
    }
}

/// One pass of the loop, and one more that has nothing left to do. What it says then.
async fn settle<R: Reconciler>(
    c: &R,
    store: &TypedStore<R::Spec, R::Status>,
    name: &str,
    kind: &str,
) -> String
where
    R::Status: std::fmt::Debug,
{
    sweep(c, store).await.unwrap();
    let said = store.get(name).await.unwrap().unwrap();
    sweep(c, store).await.unwrap();
    let after = store.get(name).await.unwrap().unwrap();
    assert_eq!(said.meta.revision, after.meta.revision, "written again");
    let conditions = serde_json::to_value(&after.status).unwrap()["conditions"].clone();
    let conditions: Vec<velstra_cloud_model::meta::Condition> =
        serde_json::from_value(conditions).unwrap();
    condition(&conditions, kind).unwrap().reason.clone()
}

async fn change<S, T>(store: &TypedStore<S, T>, name: &str, change: impl FnOnce(&mut S))
where
    S: Assigned + serde::Serialize + serde::de::DeserializeOwned + PartialEq + Send + Sync,
    T: serde::Serialize + serde::de::DeserializeOwned + PartialEq + Observed + Send + Sync,
{
    let mut object = store.get(name).await.unwrap().unwrap();
    change(&mut object.spec);
    object.meta.generation += 1;
    let writer = Writer::controller("test");
    store.update(&object, &writer).await.unwrap();
}

/// The leg to the other project comes off. The router and its own legs stay.
#[tokio::test]
async fn a_router_keeps_its_own_legs() {
    const ROUTER: &str = "projects/p1/routers/core";
    let Some(mut site) = Site::new(20951).await else {
        return;
    };
    let routers = site.cell.of::<RouterSpec, RouterStatus>("routers");
    let c = RouterController::new(
        site.cell.0.clone(),
        CELL,
        site.cell.of("networks"),
        site.at_the_fabric(),
    );
    let spec = |networks: &[&str]| RouterSpec {
        networks: networks.iter().map(|n| n.to_string()).collect(),
    };
    let all = spec(&[BLUE, GREEN, THEIRS]);
    site.cell
        .put("routers", ROUTER, all, RouterStatus::default())
        .await;

    // Nothing is put there that was not. What may be there from before is guarded.
    sweep(&c, &routers).await.unwrap();
    assert_eq!(site.routed().await, []);
    let router = routers.get(ROUTER).await.unwrap().unwrap();
    assert!(router.meta.has_finalizer(FABRIC_RELEASE_FINALIZER));

    program(&c, &routers, ROUTER).await;
    assert_eq!(site.routed().await[0].networks, [7101, 7102, 7103]);
    let said = settle(&c, &routers, ROUTER, "Routed").await;
    assert_eq!(site.routed().await[0].networks, [7101, 7102]);
    assert_eq!(said, NOT_OF_THIS_PROJECT);

    change(&routers, ROUTER, |router| *router = spec(&[THEIRS])).await;
    program(&c, &routers, ROUTER).await;
    settle(&c, &routers, ROUTER, "Routed").await;
    assert_eq!(site.routed().await[0].networks, [0u32; 0]);

    change(&routers, ROUTER, |router| *router = spec(&[BLUE, GREEN])).await;
    settle(&c, &routers, ROUTER, "Routed").await;
    assert_eq!(site.routed().await[0].networks, [7101, 7102]);

    // Deleted while it names one of them, it goes like any other.
    change(&routers, ROUTER, |router| *router = spec(&[BLUE, THEIRS])).await;
    settle(&c, &routers, ROUTER, "Routed").await;
    let mut router = routers.get(ROUTER).await.unwrap().unwrap();
    router.meta.deleted_at = Some(Timestamp::now());
    let writer = Writer::controller("test");
    routers.update(&router, &writer).await.unwrap();
    for _ in 0..2 {
        sweep(&c, &routers).await.unwrap();
    }
    assert_eq!(site.routed().await, []);
    assert!(routers.get(ROUTER).await.unwrap().is_none());
}

#[tokio::test]
async fn a_floating_ip_lets_go_of_the_port_of_another_project() {
    const FIP: &str = "projects/p1/floatingips/front";
    let Some(mut site) = Site::new(20954).await else {
        return;
    };
    let floating = site
        .cell
        .of::<FloatingIpSpec, FloatingIpStatus>("floatingips");
    let c = FloatingIpController::new(
        site.cell.0.clone(),
        CELL,
        floating.clone(),
        site.cell.of("subnets"),
        site.cell.of("ports"),
        site.cell.of("load-balancers"),
        site.at_the_fabric(),
    );
    let spec = FloatingIpSpec {
        subnet: SUBNET.into(),
        address: Some("10.41.0.20".into()),
        port: THEIR_PORT.into(),
        ..Default::default()
    };
    site.cell
        .put("floatingips", FIP, spec, FloatingIpStatus::default())
        .await;
    sweep(&c, &floating).await.unwrap();
    assert_eq!(site.floating().await, []);

    program(&c, &floating, FIP).await;
    assert_eq!(site.floating().await[0].assoc_fixed, "10.41.0.11");
    let said = settle(&c, &floating, FIP, "Allocated").await;
    assert_eq!(site.floating().await, []);
    assert_eq!(said, NOT_OF_THIS_PROJECT);

    change(&floating, FIP, |fip| fip.port = OWN_PORT.into()).await;
    settle(&c, &floating, FIP, "Allocated").await;
    assert_eq!(site.floating().await[0].assoc_fixed, "10.41.0.10");
}

/// The fabric does not list the addresses of a port, and refuses to bind one twice.
#[tokio::test]
async fn a_routed_address_lets_go_of_the_port_of_another_project() {
    const FIP: &str = "projects/p1/floatingips/routed";
    let Some(site) = Site::new(20957).await else {
        return;
    };
    let floating = site
        .cell
        .of::<FloatingIpSpec, FloatingIpStatus>("floatingips");
    let c = FloatingIpController::new(
        site.cell.0.clone(),
        CELL,
        floating.clone(),
        site.cell.of("subnets"),
        site.cell.of("ports"),
        site.cell.of("load-balancers"),
        site.at_the_fabric(),
    );
    let spec = FloatingIpSpec {
        subnet: SUBNET.into(),
        address: Some("10.41.0.20".into()),
        port: THEIR_PORT.into(),
        delivery: Delivery::Routed,
        ..Default::default()
    };
    site.cell
        .put("floatingips", FIP, spec, FloatingIpStatus::default())
        .await;
    program(&c, &floating, FIP).await;
    let bound = floating.get(FIP).await.unwrap().unwrap();
    assert_eq!(bound.status.associated, "10.41.0.20", "{:?}", bound.status);

    let said = settle(&c, &floating, FIP, "Allocated").await;
    assert_eq!(said, NOT_OF_THIS_PROJECT);
    let after = floating.get(FIP).await.unwrap().unwrap();
    assert_eq!(after.status.associated, "");

    change(&floating, FIP, |fip| fip.port = OWN_PORT.into()).await;
    let said = settle(&c, &floating, FIP, "Allocated").await;
    assert_eq!(said, "Held By The Guest");
}

#[tokio::test]
async fn a_balancer_with_a_member_of_another_project_serves_nobody() {
    const LB: &str = "projects/p1/load-balancers/front";
    let Some(mut site) = Site::new(20994).await else {
        return;
    };
    let balancers = site
        .cell
        .of::<LoadBalancerSpec, LoadBalancerStatus>("load-balancers");
    let c = LoadBalancerController::new(
        site.cell.0.clone(),
        CELL,
        balancers.clone(),
        site.cell.of("networks"),
        site.cell.of("subnets"),
        site.cell.of("ports"),
        site.cell.of("nodes"),
        site.cell.of("floatingips"),
        site.at_the_fabric(),
    );
    let spec = LoadBalancerSpec {
        network: BLUE.into(),
        subnet: SUBNET.into(),
        vip: Some("10.41.0.9".into()),
        listeners: vec![Listener {
            protocol: Protocol::Tcp,
            port: 443,
            member_port: 8080,
        }],
        members: vec![OWN_PORT.into(), THEIR_PORT.into()],
        ..Default::default()
    };
    site.cell
        .put("load-balancers", LB, spec, LoadBalancerStatus::default())
        .await;
    sweep(&c, &balancers).await.unwrap();
    assert_eq!(site.balanced().await, []);

    program(&c, &balancers, LB).await;
    assert_eq!(site.balanced().await[0].members.len(), 2);
    let said = settle(&c, &balancers, LB, "Ready").await;
    assert_eq!(site.balanced().await, []);
    assert_eq!(said, NOT_OF_THIS_PROJECT);
    let after = balancers.get(LB).await.unwrap().unwrap();
    assert!(after.status.vip.is_empty() && after.status.listeners.is_empty());

    change(&balancers, LB, |lb| lb.members = vec![OWN_PORT.into()]).await;
    settle(&c, &balancers, LB, "Ready").await;
    assert_eq!(site.balanced().await[0].members.len(), 1);
}
