//! The addresses that projects ask for, and which of them this node may carry.
//!
//! The address of a load balancer and a routed public one are more than a rule here. They
//! become an address or a route of this machine, a listener, a line for its routing
//! daemon, and something a guest may send from. One that is this machine's own, or leads
//! to something it needs, would take the machine off its network.
//!
//! So they are judged in one place, before any of that sees them: [`CellView::judged`].
//! The view gives out the ones that may be carried and no others.

use std::{
    collections::{BTreeMap, BTreeSet},
    net::IpAddr,
};

use velstra_cloud_model::{
    network::{Cidr, host_address},
    resources::Port,
    unread::Told,
};

use super::reading::CellView;
use crate::{
    keeping::Kept,
    localnet::{Itself, With},
};

/// What an address is held against.
#[derive(Clone, Debug, Default)]
pub(super) struct Place {
    /// `None` while the machine does not say.
    pub itself: Option<Itself>,
    pub kept: Kept,
    /// What this node carries for its guests already.
    pub carried: BTreeSet<IpAddr>,
}

/// An address somebody asks for.
pub(super) struct Asked {
    /// The object that does.
    pub name: String,
    pub address: IpAddr,
    /// The subnet it names. `None` when nobody can tell.
    pub subnet: Option<String>,
    /// It is announced beyond the cell, which only an address of a public range is.
    pub is_announced: bool,
}

impl Asked {
    /// `None` for an object without an address, and for one with a text that is none.
    pub fn of(name: &str, address: Option<&str>, subnet: Told<&str>) -> Option<Self> {
        Some(Self {
            name: name.to_string(),
            address: host_address(address?)?,
            subnet: match subnet {
                Told::Is(subnet) => Some(subnet.to_string()),
                Told::Nothing => Some(String::new()),
                Told::Unknown => None,
            },
            is_announced: false,
        })
    }

    pub fn announced(self) -> Self {
        Self {
            is_announced: true,
            ..self
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Verdict {
    Free,
    /// Why this node does not carry it.
    Refused(String),
    /// Something it depends on cannot be read.
    Unknown(String),
}

impl Place {
    /// Why no guest, balancer or public address may ever be this one: the machine would
    /// lose itself, its router or something it has to reach.
    pub fn is_needed(&self, address: IpAddr) -> Option<String> {
        let itself = self.itself.as_ref();
        if itself.is_some_and(|i| i.addresses.contains(&address)) {
            return Some("it is an address of this node".to_string());
        }
        if itself.is_some_and(|i| i.routers.contains(&address)) {
            return Some("it is a router of this node".to_string());
        }
        match self.kept.needed_in(&Cidr::host(address)) {
            Some(With::Needed(_, what)) => Some(format!("this node reaches {what} there")),
            _ => None,
        }
    }

    /// Why an address that is not carried yet is not begun with.
    fn is_kept(&self, address: IpAddr, is_public: bool) -> Option<String> {
        let host = Cidr::host(address);
        if self.kept.in_the_way_of(&host).is_some() {
            return Some("this cell gives its range to no guest".to_string());
        }
        // A public range may well be the one the machines have their own addresses in.
        let networks = self.itself.iter().flat_map(|i| &i.networks);
        let mut on = networks.filter(|on| !is_public && on.range.overlaps(&host));
        on.next()
            .map(|on| format!("this node is on its network through {}", on.interface))
    }
}

impl CellView {
    /// This view, giving out only the addresses this node may carry.
    pub(super) fn judged(mut self) -> Self {
        let mut turned_away = BTreeMap::new();
        for asked in self.asked_for() {
            match self.judge(&asked) {
                Verdict::Free => {}
                Verdict::Refused(why) => {
                    turned_away.insert(asked.name, format!("{}: {why}", asked.address));
                }
                Verdict::Unknown(why) => {
                    self.doubts_addresses = true;
                    if !self.place.carried.contains(&asked.address) {
                        turned_away.insert(asked.name, format!("{}: {why}", asked.address));
                    }
                }
            }
        }
        self.turned_away = turned_away;
        self
    }

    fn judge(&self, asked: &Asked) -> Verdict {
        let address = asked.address;
        if let Some(why) = self.place.is_needed(address) {
            return Verdict::Refused(why);
        }
        if self.place.itself.is_none() {
            return Verdict::Unknown("this node cannot read its own addresses".to_string());
        }
        let Some(name) = &asked.subnet else {
            return Verdict::Unknown("its subnet cannot be told".to_string());
        };
        if self.unread_segments.contains(name) {
            return Verdict::Unknown(format!("{name} cannot be read"));
        }
        let Some(subnet) = self.subnets.get(name) else {
            return Verdict::Refused(format!("there is no subnet `{name}`"));
        };
        if let Err(why) = subnet.spec.holds(address) {
            return Verdict::Refused(why);
        }
        let network = &subnet.spec.network;
        if self.unread_segments.contains(network) {
            return Verdict::Unknown(format!("{network} cannot be read"));
        }
        let is_public = self.networks.get(network).is_some_and(|n| n.external);
        if asked.is_announced && !is_public {
            return Verdict::Refused(format!("{network} is no public network"));
        }
        match self.place.is_kept(address, is_public) {
            // What runs goes on.
            Some(why) if !self.place.carried.contains(&address) => Verdict::Refused(why),
            _ => Verdict::Free,
        }
    }

    /// Why this port may not have its address, on either datapath: the node needs it, or
    /// it is not in the subnet it names. A tenant reads this.
    pub(super) fn is_out_of_place(&self, name: &str, port: &Port) -> Result<(), String> {
        let Some(address) = port.spec.address.as_deref().and_then(host_address) else {
            return Ok(());
        };
        // On a bridge of the machine's own, the network's operator gives them out.
        let network = self.networks.get(&port.spec.network);
        let foreign = network.is_some_and(|n| !n.host_bridge.is_empty());
        if !foreign && let Some(why) = self.place.is_needed(address) {
            tracing::warn!(port = %name, %address, "no guest gets this address here. {why}");
            return Err(format!(
                "{name} cannot have its address: this node needs {address} itself"
            ));
        }
        match self.subnets.get(&port.spec.subnet) {
            Some(subnet) => subnet
                .spec
                .holds(address)
                .map_err(|why| format!("{name} cannot have its address: {why}")),
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hostguard::On;

    fn ip(text: &str) -> IpAddr {
        text.parse().unwrap()
    }

    fn place() -> Place {
        let on = On {
            interface: "eth0".into(),
            range: Cidr::parse("10.9.0.0/24").unwrap(),
        };
        Place {
            itself: Some(Itself {
                networks: vec![on],
                addresses: [ip("10.9.0.2")].into(),
                routers: [ip("10.9.0.1")].into(),
                carried: BTreeSet::new(),
            }),
            kept: Kept {
                needed: vec![(ip("10.8.0.7"), "etcd:2379".into())],
                reserved: vec![Cidr::parse("10.7.0.0/16").unwrap()],
            },
            carried: BTreeSet::new(),
        }
    }

    #[test]
    fn what_the_machine_needs_is_nobody_elses() {
        let place = place();
        for needed in [
            "10.9.0.2",
            "10.9.0.1",
            "10.8.0.7",
            "169.254.169.254",
            "169.254.1.1",
        ] {
            assert!(place.is_needed(ip(needed)).is_some(), "{needed}");
        }
        assert_eq!(place.is_needed(ip("10.9.0.3")), None);
    }

    /// A neighbour of the node may be a public address and no other.
    #[test]
    fn a_range_that_is_kept_is_begun_with_by_nobody() {
        let place = place();
        assert!(place.is_kept(ip("10.9.0.3"), false).is_some());
        assert_eq!(place.is_kept(ip("10.9.0.3"), true), None);
        assert!(place.is_kept(ip("10.7.0.3"), true).is_some());
        assert_eq!(place.is_kept(ip("10.6.0.3"), false), None);
    }
}
