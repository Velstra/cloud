//! Networks and ports of two projects, on a real fabric.

#![allow(dead_code)] // each test binary uses its own part of it

use velstra_cloud_controller::{Reconciler, network::NetworkController, runner::sweep};
use velstra_cloud_fabric::{Connected, pb};
use velstra_cloud_model::{access::Writer, meta::condition, resources::*};
use velstra_cloud_store::TypedStore;

use crate::{
    common::{CELL, Cell},
    fabric::Fabric,
};

pub const HOST: &str = "node-a";
pub const BLUE: &str = "projects/p1/networks/blue";
pub const GREEN: &str = "projects/p1/networks/green";
pub const THEIRS: &str = "projects/p2/networks/blue";
pub const NETWORKS: [(&str, &str, u32); 3] = [
    (BLUE, "10.41.0", 7101),
    (GREEN, "10.42.0", 7102),
    (THEIRS, "10.43.0", 7103),
];
pub const SUBNET: &str = "projects/p1/subnets/blue";
pub const OWN_PORT: &str = "projects/p1/ports/web";
pub const THEIR_PORT: &str = "projects/p2/ports/web";

/// Three networks of two projects, and a port of each project on the first of them.
pub struct Site {
    pub cell: Cell,
    pub fabric: Fabric,
    pub client: Connected,
}

impl Site {
    pub async fn new(base: u16) -> Option<Self> {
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

    pub fn at_the_fabric(&self) -> Option<String> {
        Some(self.fabric.admin.clone())
    }

    pub async fn port(&mut self, name: &str, address: &str, tap: &str) {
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

    pub async fn routed(&mut self) -> Vec<pb::IpVrfSpec> {
        let all = self.client.list_ip_vrfs(pb::ListIpVrfsRequest {}).await;
        all.unwrap().into_inner().ip_vrfs
    }

    pub async fn floating(&mut self) -> Vec<pb::FloatingIpInfo> {
        let all = self.client.list_floating_ips(pb::ListFloatingIpsRequest {});
        all.await.unwrap().into_inner().floating_ips
    }

    pub async fn balanced(&mut self) -> Vec<pb::LoadBalancerSpec> {
        let all = self
            .client
            .list_load_balancers(pb::ListLoadBalancersRequest {});
        all.await.unwrap().into_inner().load_balancers
    }
}

/// As a controller did that did not ask whose the names are.
pub async fn program<R: Reconciler>(c: &R, store: &TypedStore<R::Spec, R::Status>, name: &str) {
    for _ in 0..3 {
        let object = store.get(name).await.unwrap().unwrap();
        c.reconcile(name, Some(&object)).await.unwrap();
    }
}

/// One pass of the loop, and one more that has nothing left to do. What it says then.
pub async fn settle<R: Reconciler>(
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

pub async fn change<S, T>(store: &TypedStore<S, T>, name: &str, change: impl FnOnce(&mut S))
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
