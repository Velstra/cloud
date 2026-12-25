//! A node with an uplink and a cell behind it, for the tests that judge by
//! packets.

use std::sync::Arc;

use velstra_cloud_model::{
    access::Writer,
    resources::{NetworkSpec, NetworkStatus, PortSpec, Resource, SubnetSpec, SubnetStatus},
    security::{Direction, PortRange, Protocol, Remote, SecurityRule},
};
use velstra_cloud_nodeagent::fake::FakeVmm;
use velstra_cloud_store::{Store, TypedStore};

use super::{Host, NODE, first_hop, run, tap_of};
use crate::common::*;

pub const WEB: &str = "projects/p1/ports/web";
pub const DB: &str = "projects/p1/ports/db";
pub const WEB_GUEST: &str = "projects/p1/instances/web";
pub const DB_GUEST: &str = "projects/p1/instances/db";
pub const FRIENDS: &str = "projects/p1/security-groups/friends";
pub const RULES: &str = "projects/p1/security-groups/rules";
/// Two machines beyond this node's uplink.
pub const FRIEND: &str = "203.0.113.9";
pub const STRANGER: &str = "203.0.113.10";
pub const FRIEND6: &str = "2001:db8:113::9";
pub const STRANGER6: &str = "2001:db8:113::10";

/// A node with an uplink, and a cell with one subnet on it.
pub struct Site {
    pub store: Arc<dyn Store>,
    pub vmm: FakeVmm,
    pub outside: Host,
}

impl Site {
    pub async fn new() -> Self {
        let store = store();
        create_node(&store, NODE).await;
        create_network(&store, "10.0.0.0/24", "10.0.0.1").await;
        ensure_segment(&store, THEIRS4.name).await;
        for subnet in [V6, THEIRS4, THEIRS6] {
            create_subnet(&store, subnet).await;
        }
        let outside = Host::behind("up0", "02:00:00:00:01:09");
        run("ip addr add 203.0.113.1/24 dev up0; ip link set up0 up;
             ip addr add 2001:db8:113::1/64 dev up0 nodad;
             ip route add default via 203.0.113.254;
             ip -6 route add default via 2001:db8:113::fe");
        outside.address(&format!("{FRIEND}/24"), "203.0.113.1");
        outside.address(&format!("{FRIEND6}/64"), "2001:db8:113::1");
        outside.run(&format!(
            "ip addr add {STRANGER}/24 dev eth0; ip addr add {STRANGER6}/64 dev eth0 nodad"
        ));
        outside.serve(80);
        Self {
            store,
            vmm: FakeVmm::new(),
            outside,
        }
    }

    /// A guest with one port in these groups, serving on 80. An IPv6 address puts
    /// it on the IPv6 subnet.
    pub async fn guest(&self, guest: &str, port: &str, address: &str, groups: &[&str]) -> Host {
        let subnet = if address.contains(':') { V6 } else { V4 };
        self.guest_on(subnet, guest, port, address, groups).await
    }

    pub async fn guest_on(
        &self,
        subnet: Subnet,
        guest: &str,
        port: &str,
        address: &str,
        groups: &[&str],
    ) -> Host {
        let host = self.plug(subnet, guest, port, address, groups).await;
        host.address(&format!("{address}/{}", subnet.prefix_len), subnet.gateway);
        host.serve(80);
        host
    }

    /// The same without anything set up inside the guest.
    pub async fn plug(
        &self,
        subnet: Subnet,
        guest: &str,
        port: &str,
        address: &str,
        groups: &[&str],
    ) -> Host {
        create_port_in_groups(&self.store, port, address, NODE, groups).await;
        self.change_port(port, |spec| {
            spec.network = subnet.network.into();
            spec.subnet = subnet.name.into();
            spec.mac = Some(mac_of(port));
        })
        .await;
        create_instance(&self.store, guest, Some(NODE), Some(NODE), &[port]).await;
        Host::behind(&format!("w{}", tap_of(port)), &mac_of(port))
    }

    /// Say that the network of [`V4`] is this bridge of the machine's own.
    pub async fn put_on_bridge(&self, bridge: &str) {
        let networks: TypedStore<NetworkSpec, NetworkStatus> =
            TypedStore::new(self.store.clone(), CELL, "networks");
        let mut network = networks.get(V4.network).await.unwrap().unwrap();
        network.spec.host_bridge = bridge.into();
        network.meta.generation += 1;
        networks
            .update(&network, &Writer::controller("test"))
            .await
            .unwrap();
    }

    pub async fn change_port(&self, port: &str, change: impl FnOnce(&mut PortSpec)) {
        let mut stored = read_port(&self.store, port).await;
        let before = stored.spec.clone();
        change(&mut stored.spec);
        if stored.spec == before {
            return;
        }
        stored.meta.generation += 1;
        ports(&self.store)
            .update(&stored, &Writer::controller("test"))
            .await
            .unwrap();
    }

    /// Give a subnet that is there another gateway.
    pub async fn move_gateway(&self, subnet: Subnet, gateway: &str) {
        let subnets: TypedStore<SubnetSpec, SubnetStatus> =
            TypedStore::new(self.store.clone(), CELL, "subnets");
        let mut stored = subnets.get(subnet.name).await.unwrap().unwrap();
        stored.spec.gateway = gateway.into();
        stored.meta.generation += 1;
        subnets
            .update(&stored, &Writer::controller("test"))
            .await
            .unwrap();
    }

    /// A port on another node that has one of the addresses outside.
    pub async fn elsewhere(&self, id: &str, address: &str, groups: &[&str]) {
        let name = format!("projects/p1/ports/{id}");
        create_port_in_groups(&self.store, &name, address, "node-elsewhere", groups).await;
    }

    pub async fn pass(&self) {
        first_hop(&self.store, &self.vmm).resync().await;
    }

    pub fn lets_in(&self, from: &str, to: &str) -> bool {
        self.outside.reaches_from(from, to, 80)
    }
}

#[derive(Clone, Copy)]
pub struct Subnet {
    pub name: &'static str,
    pub network: &'static str,
    pub gateway: &'static str,
    pub prefix_len: u8,
}

pub const V4: Subnet = Subnet {
    name: "projects/p1/subnets/s1",
    network: "projects/p1/networks/n1",
    gateway: "10.0.0.1",
    prefix_len: 24,
};
pub const V6: Subnet = Subnet {
    name: "projects/p1/subnets/s6",
    gateway: "fd00:10::1",
    prefix_len: 64,
    ..V4
};
/// Another project's, on its own network.
pub const THEIRS4: Subnet = Subnet {
    name: "projects/p2/subnets/s1",
    network: "projects/p2/networks/n1",
    gateway: "10.1.0.1",
    ..V4
};
pub const THEIRS6: Subnet = Subnet {
    name: "projects/p2/subnets/s6",
    gateway: "fd00:11::1",
    prefix_len: 64,
    ..THEIRS4
};

/// Each port its own: a bridge that sees one MAC on two wires sends to either.
pub fn mac_of(port: &str) -> String {
    let sum: u8 = port
        .bytes()
        .fold(0, |a, b| a.wrapping_mul(31).wrapping_add(b));
    format!("52:54:00:12:34:{sum:02x}")
}

pub async fn create_subnet(store: &Arc<dyn Store>, subnet: Subnet) {
    let subnets: TypedStore<SubnetSpec, SubnetStatus> =
        TypedStore::new(store.clone(), CELL, "subnets");
    let spec = SubnetSpec {
        network: subnet.network.into(),
        cidr: format!("{}/{}", subnet.gateway, subnet.prefix_len),
        gateway: subnet.gateway.into(),
        dns: Vec::new(),
        reserved: Vec::new(),
    };
    subnets
        .create(
            &Resource::new(meta(subnet.name), spec, SubnetStatus::default()),
            &Writer::controller("test"),
        )
        .await
        .unwrap();
}

pub fn web_from(remote: Remote) -> SecurityRule {
    SecurityRule {
        direction: Direction::Ingress,
        protocol: Protocol::Tcp,
        ports: Some(PortRange { from: 80, to: 80 }),
        remote,
    }
}

pub fn from_friends() -> SecurityRule {
    from_group(FRIENDS)
}

pub fn from_group(group: &str) -> SecurityRule {
    web_from(Remote::Group(group.into()))
}

pub fn from_range(cidr: &str) -> SecurityRule {
    web_from(Remote::Cidr(cidr.into()))
}
