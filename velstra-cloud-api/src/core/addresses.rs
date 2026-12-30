//! The addresses people choose, held against what their subnet has promised already
//! and against what the machines of the cell need themselves.
//!
//! A pin is taken as it is: `ipam::assign` returns the moment it sees one, because an
//! address once given is never moved. So whatever is wrong with it has to be said here,
//! and an answer that cannot be had is no permission.

use std::net::IpAddr;

use serde_json::Value;
use velstra_cloud_model::{
    ipam,
    loadbalancer::LoadBalancer,
    meta::ResourceName,
    network::{Cidr, host_address},
    reconcile::LOCAL_NETWORK_DATAPATH,
    resources::{FloatingIp, Node, Port, Subnet},
};
use velstra_cloud_store::Admission;

use super::{Api, governing_project};
use crate::{
    auth::Identity,
    error::{ApiError, ApiResult, Code},
};

/// The field an object of this kind pins its address in, and its name on the wire.
fn pin_of(kind: &str) -> Option<(&'static str, &'static str)> {
    match kind {
        "ports" | "floatingips" => Some(("address", "spec.address")),
        "load-balancers" => Some(("vip", "spec.vip")),
        _ => None,
    }
}

fn text<'a>(spec: &'a Value, key: &str) -> &'a str {
    spec.get(key).and_then(Value::as_str).unwrap_or_default()
}

/// Whether a change moves what an object holds: its address, or the subnet of it.
pub(super) fn moves(kind: &str, stored: &Value, after: &Value) -> bool {
    pin_of(kind).is_some_and(|(field, _)| {
        let mut both = ["subnet", field].into_iter();
        both.any(|key| after.get(key) != stored.get(key))
    })
}

/// Everything that has an address in one subnet, in every project.
struct GivenOut {
    ports: Vec<Port>,
    floating: Vec<FloatingIp>,
    balancers: Vec<LoadBalancer>,
    /// Held by objects that cannot be read as a whole.
    unread: Vec<IpAddr>,
}

impl GivenOut {
    fn each(&self) -> impl Iterator<Item = (String, &str, Option<IpAddr>)> {
        let ports = self.ports.iter();
        let ports = ports.map(|p| (&p.meta.name, &p.spec.subnet, &p.spec.address));
        let floating = self.floating.iter();
        let floating = floating.map(|f| (&f.meta.name, &f.spec.subnet, &f.spec.address));
        let balancers = self.balancers.iter();
        let balancers = balancers.map(|l| (&l.meta.name, &l.spec.subnet, &l.spec.vip));
        let all = ports.chain(floating).chain(balancers);
        all.map(|(name, subnet, address)| {
            let address = address.as_deref().and_then(host_address);
            (name.to_string(), subnet.as_str(), address)
        })
    }

    /// Who has this address, except for the one that asks.
    fn holder_of(&self, subnet: &str, address: IpAddr, but: &str) -> Option<String> {
        self.each()
            .find(|(name, on, at)| name != but && *on == subnet && *at == Some(address))
            .map(|(name, ..)| name)
    }

    fn addresses(&self, subnet: &str) -> Vec<IpAddr> {
        let read = self.each().filter(|(_, on, _)| *on == subnet);
        read.filter_map(|(.., at)| at)
            .chain(self.unread.iter().copied())
            .collect()
    }
}

impl Api {
    /// Refuse an address the subnet named cannot give, or that is not there to be given.
    ///
    /// A port may be made before its subnet: it says so and gets its address when the
    /// subnet arrives. One that names its address may not, because nobody can say yet
    /// whether that address is one of the subnet's.
    ///
    /// What comes back is the watermark of the range, read before anything is counted
    /// against it. The allocators commit against the same one, so a pin and an
    /// allocation that both find this address free cannot both be written.
    pub(super) async fn refuse_an_address_this_subnet_cannot_give(
        &self,
        name: &ResourceName,
        spec: &Value,
    ) -> ApiResult<Option<Admission>> {
        let Some((field, wire)) = pin_of(name.collection()) else {
            return Ok(None);
        };
        let pinned = text(spec, field);
        if pinned.is_empty() {
            return Ok(None);
        }
        let Ok(wanted) = pinned.parse::<IpAddr>() else {
            let why = format!("`{pinned}` is not an address. It is written without a prefix");
            return Err(ApiError::invalid(why).at(wire));
        };
        let subnet_name = text(spec, "subnet");
        if subnet_name.is_empty() {
            return Err(ApiError::invalid(format!(
                "{pinned} is chosen without a subnet to take it from. Name the subnet as well"
            ))
            .at("spec.subnet"));
        }
        let cell = &self.inner.placement.cell;
        let range = Admission::ipam(self.inner.store.as_ref(), cell, subnet_name).await?;
        let subnet = self.the_subnet_to_pin_in(subnet_name, pinned).await?;
        if let Err(why) = subnet.spec.holds(wanted) {
            return Err(ApiError::invalid(format!(
                "{pinned} is not an address of {subnet_name}: {why}. An address from another \
                 range is one nothing on this segment can reach"
            ))
            .at(wire));
        }
        let refused = |why: String| ApiError::new(Code::FailedPrecondition, why).at(wire);
        if self.a_machine_needs(wanted).await? || self.is_beside_its_node(name, wanted).await? {
            return Err(refused(format!(
                "{pinned} is in use by this cell itself and is given to nobody. Choose another"
            )));
        }
        let given = self.given_out(&subnet).await?;
        if let Some(holder) = given.holder_of(subnet_name, wanted, &name.to_string()) {
            // The holder's name is for those of its own project.
            let holder = ResourceName::parse(&holder)
                .ok()
                .filter(|holder| governing_project(holder) == governing_project(name))
                .map_or("somebody else's".to_string(), |holder| {
                    format!("{holder}'s")
                });
            return Err(refused(format!(
                "{pinned} is already {holder}. One address belongs to one thing on a segment — \
                 two would answer for each other's traffic, and neither reliably."
            )));
        }
        if given.unread.contains(&wanted) {
            return Err(refused(format!("{pinned} is already somebody else's")));
        }
        if host_address(&subnet.spec.gateway) == Some(wanted) {
            return Err(refused(format!(
                "{pinned} is {subnet_name}'s own gateway. A guest holding it is a guest \
                 answering for the way off the segment, which takes the segment down."
            )));
        }
        let mut reserved = subnet.spec.reserved.iter();
        if reserved.any(|r| host_address(r) == Some(wanted)) {
            return Err(refused(format!(
                "{pinned} is one of {subnet_name}'s reserved addresses."
            )));
        }
        Ok(Some(range))
    }

    /// The address of a floating IP is one of its subnet. So the subnet stays while there
    /// is an address, in the record or still where it was put to use.
    pub(super) async fn refuse_another_subnet(
        &self,
        name: &ResourceName,
        spec: &Value,
    ) -> ApiResult<()> {
        let Some(asked) = spec.get("subnet") else {
            return Ok(());
        };
        let stored: FloatingIp = self.typed(name).await?;
        let (subnet, status) = (&stored.spec.subnet, &stored.status);
        let has_none = stored.spec.address.is_none()
            && status.associated.is_empty()
            && status.fabric_id.is_empty();
        if has_none || asked.as_str() == Some(subnet) {
            return Ok(());
        }
        Err(ApiError::invalid(format!(
            "a floating IP keeps its subnet once it has an address, and this one is of {subnet}. \
             Create a new floating IP in the other subnet, and delete this one when nothing \
             uses its address any more"
        ))
        .at("spec.subnet"))
    }

    async fn the_subnet_to_pin_in(&self, subnet: &str, pinned: &str) -> ApiResult<Subnet> {
        let name = ResourceName::parse(subnet).map_err(ApiError::from)?;
        let found: ApiResult<Subnet> = self.typed(&name).await;
        found.map_err(|error| match error.code {
            Code::NotFound => ApiError::new(
                Code::FailedPrecondition,
                format!(
                    "there is no {subnet} yet, so {pinned} cannot be one of its addresses. Make \
                     the subnet first, or leave the address out"
                ),
            )
            .at("spec.subnet"),
            _ => error,
        })
    }

    /// Whether the nodes of the cell reach each other, or something they all need, at
    /// this address. The node looks for itself as well.
    async fn a_machine_needs(&self, address: IpAddr) -> ApiResult<bool> {
        let (nodes, unread): (Vec<Node>, _) = self.every_readable("nodes").await?;
        if !unread.is_empty() {
            tracing::warn!(nodes = ?unread, "cannot be read, so their addresses are not kept from being chosen");
        }
        let host = Cidr::host(address);
        Ok(nodes.iter().any(|node| {
            let mut own = node.status.addresses();
            let kept = node.status.host_networks.iter();
            let mut kept = kept.filter(|on| on.interface.is_empty());
            own.any(|at| at == address)
                || kept.any(|on| Cidr::parse(&on.range).is_ok_and(|range| range == host))
        }))
    }

    /// Whether the node that runs this port is on a network with this address itself, so
    /// that the address leads to a machine there and not to the guest. For anything else
    /// than a port the node that carries it decides.
    async fn is_beside_its_node(&self, port: &ResourceName, at: IpAddr) -> ApiResult<bool> {
        if port.collection() != "ports" {
            return Ok(false);
        }
        let port: Port = match self.typed(port).await {
            Ok(port) => port,
            Err(error) if error.code == Code::NotFound => return Ok(false),
            Err(error) => return Err(error),
        };
        let Some(node) = port.status.node.as_deref() else {
            return Ok(false);
        };
        let (nodes, _): (Vec<Node>, _) = self.every_readable("nodes").await?;
        let its = |n: &&Node| n.meta.name.to_string() == node || n.meta.name.id() == node;
        let is_on = nodes.iter().find(its).is_some_and(|node| {
            node.status.datapath == LOCAL_NETWORK_DATAPATH
                && node.status.has_an_interface_on(&Cidr::host(at))
        });
        if !is_on {
            return Ok(false);
        }
        let network = self.the_network(&port.spec.network).await?;
        Ok(network.is_none_or(|n| n.spec.host_bridge.is_empty()))
    }

    /// Refuse a balancer a member that it could not be led to: one with an address no
    /// guest may have, and one on a bridge of the machines. Those it has already are left
    /// to the nodes, which look on every pass.
    pub(super) async fn refuse_members_out_of_place(
        &self,
        balancer: &ResourceName,
        spec: &Value,
        stored: Option<&LoadBalancer>,
    ) -> ApiResult<()> {
        let members = spec.get("members").and_then(Value::as_array);
        let members = members.into_iter().flatten().filter_map(Value::as_str);
        let has = |member: &str| {
            stored.is_some_and(|lb| lb.spec.members.iter().any(|m| m.as_str() == member))
        };
        for member in members.filter(|member| !has(member)) {
            // One of another project is not talked about here.
            let Ok(name) = ResourceName::parse(member) else {
                continue;
            };
            if name.project() != balancer.project() {
                continue;
            }
            let port: Port = match self.typed(&name).await {
                Ok(port) => port,
                // It is waited for.
                Err(error) if error.code == Code::NotFound => continue,
                Err(error) => return Err(error),
            };
            if let Some(why) = self.why_no_balancer_reaches(&name, &port).await? {
                let why = format!("{member} cannot be a member: {why}");
                return Err(ApiError::new(Code::FailedPrecondition, why).at("spec.members"));
            }
        }
        Ok(())
    }

    async fn why_no_balancer_reaches(
        &self,
        name: &ResourceName,
        port: &Port,
    ) -> ApiResult<Option<&'static str>> {
        let network = self.the_network(&port.spec.network).await?;
        if network.is_some_and(|n| !n.spec.host_bridge.is_empty()) {
            return Ok(Some(
                "it is on a bridge of the machines, and no balancer leads there",
            ));
        }
        let Some(address) = port.spec.address.as_deref().and_then(host_address) else {
            return Ok(None);
        };
        let subnet = ResourceName::parse(&port.spec.subnet).map_err(ApiError::from)?;
        let is_held = match self.typed::<_, _>(&subnet).await {
            Ok(subnet) => {
                let subnet: Subnet = subnet;
                subnet.spec.holds(address).is_ok()
            }
            Err(error) if error.code == Code::NotFound => false,
            Err(error) => return Err(error),
        };
        let is_the_guests = is_held
            && !self.a_machine_needs(address).await?
            && !self.is_beside_its_node(name, address).await?;
        Ok((!is_the_guests).then_some("its address is not one a guest may have. Give it another"))
    }

    /// Read whole and in every project: the subnets of the cell are used by all.
    async fn given_out(&self, subnet: &Subnet) -> ApiResult<GivenOut> {
        let (ports, unread_ports) = self.every_readable("ports").await?;
        let (floating, unread_floating) = self.every_readable("floatingips").await?;
        let (balancers, unread_balancers) = self.every_readable("load-balancers").await?;
        let known = subnet.spec.reserved.len();
        let beside =
            ipam::beside_unread(subnet, &unread_ports, &unread_floating, &unread_balancers);
        let beside = beside.map_err(|holder| {
            tracing::warn!(%holder, subnet = %subnet.meta.name, "may have an address in this subnet and cannot be read, so none is chosen there");
            ApiError::new(
                Code::FailedPrecondition,
                format!(
                    "something that may have an address in {} cannot be read, so it is not \
                     known which are free",
                    subnet.meta.name
                ),
            )
        })?;
        let unread = beside.spec.reserved[known..].iter();
        Ok(GivenOut {
            ports,
            floating,
            balancers,
            unread: unread.filter_map(|at| host_address(at)).collect(),
        })
    }

    /// Refuse another range for a subnet while something in it has an address that would
    /// be outside. The watermark that comes back is the one of the pins.
    pub(super) async fn refuse_a_range_without_what_is_given_out(
        &self,
        name: &ResourceName,
        change: &Value,
    ) -> ApiResult<Option<Admission>> {
        let Ok(range) = Cidr::parse(text(change, "cidr")) else {
            return Ok(None);
        };
        let cell = &self.inner.placement.cell;
        let subnet = name.to_string();
        let turn = Admission::ipam(self.inner.store.as_ref(), cell, &subnet).await?;
        let stored: Subnet = self.typed(name).await?;
        if stored.spec.cidr == text(change, "cidr") {
            return Ok(None);
        }
        let given = self.given_out(&stored).await?.addresses(&subnet);
        let left: Vec<_> = given.iter().filter(|at| !range.contains(**at)).collect();
        if let Some(first) = left.first() {
            return Err(ApiError::new(
                Code::FailedPrecondition,
                format!(
                    "{first} is in use in {subnet} and is not in {}. So it is with {} in all. \
                     Make another subnet for that range, or free them first",
                    range.range(),
                    left.len()
                ),
            )
            .at("spec.cidr"));
        }
        Ok(Some(turn))
    }

    /// A balancer in a public range has a public address like any other.
    pub(super) async fn refuse_a_public_vip_this_project_was_not_given(
        &self,
        spec: &Value,
        project: Option<&str>,
        who: &Identity,
    ) -> ApiResult<()> {
        match self.external_of(text(spec, "subnet")).await? {
            Some((true, _)) => {
                self.refuse_a_public_address_this_project_was_not_given(project, who)
                    .await
            }
            _ => Ok(()),
        }
    }
}
