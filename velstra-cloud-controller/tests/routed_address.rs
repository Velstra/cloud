//! A routed address is bound to the port that its record names, and to no other.
//!
//! What counts is what the agent of the node is told: which addresses a guest may use.

mod common;
#[path = "common/fabric.rs"]
mod fabric;
#[path = "common/site.rs"]
mod site;

use std::time::Duration;

use common::CELL;
use site::*;
use velstra_cloud_controller::{floating_ip::FloatingIpController, runner::sweep};
use velstra_cloud_fabric::pb::{self, velstra_control_client::VelstraControlClient};
use velstra_cloud_model::{
    access::Writer,
    meta::{Condition, Timestamp},
    public::Delivery,
    resources::*,
};
use velstra_cloud_store::TypedStore;

const FIP: &str = "projects/p1/floatingips/routed";
const ADDRESS: &str = "10.41.0.20";
const OTHER_PORT: &str = "projects/p1/ports/db";
const OWN: &str = "vt-own";
const OTHER: &str = "vt-db";

struct Routed {
    site: Site,
    floating: TypedStore<FloatingIpSpec, FloatingIpStatus>,
    controller: FloatingIpController,
}

impl Routed {
    /// Two ports of the project, and an address that is bound to the first.
    async fn new(base: u16) -> Option<Self> {
        let mut site = Site::new(base).await?;
        site.port(OTHER_PORT, "10.41.0.12", OTHER).await;
        let floating = site.cell.of("floatingips");
        let controller = Self::controller(&site);
        let spec = FloatingIpSpec {
            subnet: SUBNET.into(),
            address: Some(ADDRESS.into()),
            port: OWN_PORT.into(),
            delivery: Delivery::Routed,
            ..Default::default()
        };
        let status = FloatingIpStatus::default();
        site.cell.put("floatingips", FIP, spec, status).await;
        let me = Self {
            site,
            floating,
            controller,
        };
        me.pass().await;
        assert_eq!(me.settled().await, "Held By The Guest");
        me.is_held_by(ADDRESS, &[OWN]).await;
        Some(me)
    }

    fn controller(site: &Site) -> FloatingIpController {
        FloatingIpController::new(
            site.cell.0.clone(),
            CELL,
            site.cell.of("floatingips"),
            site.cell.of("subnets"),
            site.cell.of("ports"),
            site.cell.of("load-balancers"),
            site.at_the_fabric(),
        )
    }

    async fn pass(&self) {
        sweep(&self.controller, &self.floating).await.unwrap();
    }

    async fn settled(&self) -> String {
        settle(&self.controller, &self.floating, FIP, "Allocated").await
    }

    async fn record(&self) -> FloatingIp {
        self.floating.get(FIP).await.unwrap().unwrap()
    }

    /// The record as it was, as if what the passes since then wrote had not arrived.
    async fn forget(&self, before: &FloatingIp) {
        let mut old = self.record().await;
        old.status = before.status.clone();
        self.site.cell.replace("floatingips", &old).await;
    }

    /// Which guests may use this address, by their taps. Fabric works out what it tells
    /// a node after it has taken a write, so this waits for it.
    async fn is_held_by(&self, address: &str, taps: &[&str]) {
        let mut last = Vec::new();
        let mut in_a_row = 0;
        for _ in 0..200 {
            if let Some(now) = self.holders(address).await {
                in_a_row = if now == taps { in_a_row + 1 } else { 0 };
                last = now;
            }
            if in_a_row == 5 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("{address} is held by {last:?} and not by {taps:?}");
    }

    async fn holders(&self, address: &str) -> Option<Vec<String>> {
        let nodes = self.site.fabric.nodes.clone();
        let mut client = VelstraControlClient::connect(nodes).await.unwrap();
        let node = pb::NodeRequest {
            node_id: HOST.into(),
            has_config: false,
        };
        // Not in the first moment after its start.
        let told = client.get_config(node).await.ok()?.into_inner();
        let has_it = |i: &pb::InterfaceAssignment| i.bind_addresses.iter().any(|a| a == address);
        let its = told.interfaces.into_iter().filter(has_it);
        let mut its: Vec<String> = its.map(|i| i.name).collect();
        its.sort();
        Some(its)
    }

    async fn remove_from_fabric(&mut self, tap: &str) {
        let all = self.site.client.list_ports(pb::ListPortsRequest {}).await;
        let all = all.unwrap().into_inner().ports;
        let id = all.into_iter().find(|p| p.tap == tap).unwrap().id;
        let request = pb::RemovePortRequest { id };
        self.site.client.remove_port(request).await.unwrap();
    }
}

#[tokio::test]
async fn an_address_goes_with_its_port() {
    let Some(me) = Routed::new(20971).await else {
        return;
    };

    change(&me.floating, FIP, |fip| fip.port = OTHER_PORT.into()).await;
    assert_eq!(me.settled().await, "Held By The Guest");
    me.is_held_by(ADDRESS, &[OTHER]).await;

    change(&me.floating, FIP, |fip| fip.port = String::new()).await;
    assert_eq!(me.settled().await, "Held");
    me.is_held_by(ADDRESS, &[]).await;
    assert_eq!(me.record().await.status.associated, "");

    // A port that is nowhere yet: the last one does not keep the address meanwhile.
    change(&me.floating, FIP, |fip| fip.port = OWN_PORT.into()).await;
    assert_eq!(me.settled().await, "Held By The Guest");
    let nowhere = PortSpec {
        network: BLUE.into(),
        subnet: SUBNET.into(),
        address: Some("10.41.0.13".into()),
        ..Default::default()
    };
    let new = "projects/p1/ports/new";
    let status = PortStatus::default();
    me.site.cell.put("ports", new, nowhere, status).await;
    change(&me.floating, FIP, |fip| fip.port = new.into()).await;
    assert_eq!(me.settled().await, "NoPort");
    me.is_held_by(ADDRESS, &[]).await;

    // Another address, and one that is translated instead.
    change(&me.floating, FIP, |fip| fip.port = OWN_PORT.into()).await;
    assert_eq!(me.settled().await, "Held By The Guest");
    change(&me.floating, FIP, |fip| {
        fip.address = Some("10.41.0.21".into())
    })
    .await;
    assert_eq!(me.settled().await, "Held By The Guest");
    me.is_held_by(ADDRESS, &[]).await;
    me.is_held_by("10.41.0.21", &[OWN]).await;
    change(&me.floating, FIP, |fip| fip.delivery = Delivery::Nat).await;
    assert_eq!(me.settled().await, "Forwarding");
    change(&me.floating, FIP, |fip| fip.delivery = Delivery::Routed).await;
    assert_eq!(me.settled().await, "Held By The Guest");
    me.is_held_by("10.41.0.21", &[OWN]).await;
}

/// An address that was given up, and that another took before this one was looked at.
#[tokio::test]
async fn an_address_that_is_somebody_elses_by_now_stays_there() {
    const SECOND: &str = "projects/p1/floatingips/second";
    let Some(me) = Routed::new(20954).await else {
        return;
    };
    let mut spec = me.record().await.spec;
    change(&me.floating, FIP, |fip| {
        fip.address = Some("10.41.0.21".into())
    })
    .await;
    spec.port = OTHER_PORT.into();
    let status = FloatingIpStatus::default();
    me.site.cell.put("floatingips", SECOND, spec, status).await;
    program(&me.controller, &me.floating, SECOND).await;
    me.is_held_by(ADDRESS, &[OTHER]).await;

    // Only this one: a pass over the other would put it right again.
    program(&me.controller, &me.floating, FIP).await;
    me.is_held_by("10.41.0.21", &[OWN]).await;
    me.is_held_by(ADDRESS, &[OTHER]).await;
}

/// An address that was given up goes to a new port as its own. The last guest loses it,
/// and the port keeps it.
#[tokio::test]
async fn an_address_that_is_a_ports_own_by_now_is_the_ports() {
    let Some(mut me) = Routed::new(20957).await else {
        return;
    };
    change(&me.floating, FIP, |fip| {
        fip.address = Some("10.41.0.21".into())
    })
    .await;
    me.site
        .port("projects/p1/ports/new", ADDRESS, "vt-new")
        .await;
    me.is_held_by(ADDRESS, &["vt-new", OWN]).await;
    for _ in 0..2 {
        assert_eq!(me.settled().await, "Held By The Guest");
        me.is_held_by("10.41.0.21", &[OWN]).await;
        me.is_held_by(ADDRESS, &["vt-new"]).await;
    }
}

/// Bound to another port, and stopped before that was written down. The next controller
/// finds a record that says otherwise, whatever is asked of it by then.
#[tokio::test]
async fn a_record_that_is_behind_is_not_believed() {
    let Some(me) = Routed::new(20977).await else {
        return;
    };
    let before = me.record().await;
    change(&me.floating, FIP, |fip| fip.port = OTHER_PORT.into()).await;
    me.pass().await;
    me.forget(&before).await;
    me.is_held_by(ADDRESS, &[OTHER]).await;

    let me = Routed {
        controller: Routed::controller(&me.site),
        ..me
    };
    change(&me.floating, FIP, |fip| fip.port = OWN_PORT.into()).await;
    assert_eq!(me.settled().await, "Held By The Guest");
    me.is_held_by(ADDRESS, &[OWN]).await;

    // Nothing was ever written down.
    let mut empty = me.record().await;
    empty.status = FloatingIpStatus::default();
    me.forget(&empty).await;
    assert_eq!(me.settled().await, "Held By The Guest");
    me.is_held_by(ADDRESS, &[OWN]).await;
    me.forget(&empty).await;
    change(&me.floating, FIP, |fip| fip.port = String::new()).await;
    assert_eq!(me.settled().await, "Held");
    me.is_held_by(ADDRESS, &[]).await;

    // Or it is deleted then.
    change(&me.floating, FIP, |fip| fip.port = OWN_PORT.into()).await;
    me.pass().await;
    let mut deleting = me.record().await;
    deleting.status = FloatingIpStatus::default();
    deleting.meta.deleted_at = Some(Timestamp::now());
    me.site.cell.replace("floatingips", &deleting).await;
    me.pass().await;
    me.is_held_by(ADDRESS, &[]).await;
}

/// What an older controller wrote names no port, and says the same whether the last
/// port was taken off or not.
#[tokio::test]
async fn a_record_of_before_is_looked_into() {
    let Some(me) = Routed::new(20991).await else {
        return;
    };
    let as_before = |reason: &str, message: &str, associated: &str, at: u64| FloatingIpStatus {
        observed_generation: at,
        conditions: vec![Condition::new(
            "Allocated",
            velstra_cloud_model::meta::ConditionStatus::True,
            reason,
            message,
            at,
        )],
        associated: associated.into(),
        ..Default::default()
    };
    let write = async |status: FloatingIpStatus, port: &str| {
        let mut old = me.record().await;
        old.spec.port = port.into();
        old.status = status;
        old.meta.generation += 1;
        me.site.cell.replace("floatingips", &old).await;
    };

    let at = me.record().await.meta.generation + 1;
    let kept = "allocated and bound to nothing, which is an address kept for later";
    write(as_before("Held", kept, "", at), "").await;
    me.is_held_by(ADDRESS, &[OWN]).await;
    me.pass().await;
    me.is_held_by(ADDRESS, &[]).await;

    // It says that the guest has it, and means the one of the port before this one.
    change(&me.floating, FIP, |fip| fip.port = OWN_PORT.into()).await;
    me.pass().await;
    let at = me.record().await.meta.generation + 1;
    let status = as_before("Held By The Guest", "", ADDRESS, at);
    write(status, OTHER_PORT).await;
    assert_eq!(me.settled().await, "Held By The Guest");
    me.is_held_by(ADDRESS, &[OTHER]).await;
}

/// Fabric forgets the address with the port it was bound to.
#[tokio::test]
async fn a_port_that_comes_back_gets_its_address_back() {
    let Some(mut me) = Routed::new(20997).await else {
        return;
    };
    let ports = me.site.cell.of::<PortSpec, PortStatus>("ports");
    let writer = Writer::controller("test");

    // The node does not say where the port is, and Fabric does.
    let mut port = ports.get(OWN_PORT).await.unwrap().unwrap();
    port.status = PortStatus::default();
    me.site.cell.replace("ports", &port).await;
    assert_eq!(me.settled().await, "Held By The Guest");
    me.is_held_by(ADDRESS, &[OWN]).await;

    // Removed and made again between two passes, with nothing to see in the record.
    me.remove_from_fabric(OWN).await;
    let own = ports.get(OWN_PORT).await.unwrap().unwrap();
    ports
        .delete(OWN_PORT, own.meta.revision, &writer)
        .await
        .unwrap();
    me.site.port(OWN_PORT, "10.41.0.10", OWN).await;
    me.is_held_by(ADDRESS, &[]).await;
    assert_eq!(me.settled().await, "Held By The Guest");
    me.is_held_by(ADDRESS, &[OWN]).await;

    // Under the same name with another address it is another port, also while the first
    // one is still on Fabric.
    let own = ports.get(OWN_PORT).await.unwrap().unwrap();
    ports
        .delete(OWN_PORT, own.meta.revision, &writer)
        .await
        .unwrap();
    me.site.port(OWN_PORT, "10.41.0.14", "vt-again").await;
    assert_eq!(me.settled().await, "Held By The Guest");
    me.is_held_by(ADDRESS, &["vt-again"]).await;

    // Deleted for good.
    me.remove_from_fabric("vt-again").await;
    let own = ports.get(OWN_PORT).await.unwrap().unwrap();
    ports
        .delete(OWN_PORT, own.meta.revision, &writer)
        .await
        .unwrap();
    assert_eq!(me.settled().await, "NoPort");
    assert_eq!(me.record().await.status.associated, "");
}
