//! What two guests on one segment have to have apart, and two networks.
//!
//! The number of a network is what the fabric knows it by: two networks with one
//! number are one segment there. A MAC address is what a segment knows a guest
//! by. Both are given out once and then stay.

use std::collections::BTreeSet;

use serde_json::Value;
use velstra_cloud_model::{
    meta::ResourceName,
    network::{gateway_mac_for, mac_for, parse_mac},
    resources::{Network, Port},
    unread::{Told, Unread},
};
use velstra_cloud_store::Admission;

use super::{Api, Identity, name_of};
use crate::error::{ApiError, ApiResult, Code};

/// The numbers the cell gives out begin here; those below are for an operator.
const FIRST_NUMBER: u32 = 5000;
/// A number has 24 bits on the wire.
const LAST_NUMBER: u32 = 0xFF_FFFF;

impl Api {
    /// Read before the networks are counted: a number is given out against this.
    pub(super) async fn numbers_of_networks(&self) -> ApiResult<Admission> {
        let cell = &self.inner.placement.cell;
        Ok(Admission::network_numbers(self.inner.store.as_ref(), cell).await?)
    }

    /// The number a new network gets: the one that was asked for, if it is free,
    /// or the lowest that is.
    pub(super) async fn number_for_a_network(&self, asked: u64) -> ApiResult<u32> {
        let taken = self.numbers_taken().await?;
        let is_taken = |number: u32| taken.contains(&u64::from(number));
        if asked == 0 {
            return (FIRST_NUMBER..=LAST_NUMBER)
                .find(|number| !is_taken(*number))
                .ok_or_else(|| {
                    ApiError::new(
                        Code::ResourceExhausted,
                        "every number for a network is taken",
                    )
                });
        }
        let number = u32::try_from(asked).ok().filter(|n| *n <= LAST_NUMBER);
        let Some(number) = number else {
            let too_big = format!("the number of a network is at most {LAST_NUMBER}");
            return Err(ApiError::invalid(too_big).at("spec.vni"));
        };
        if is_taken(number) {
            return Err(ApiError::new(
                Code::FailedPrecondition,
                format!(
                    "another network has the number {number}, and two with one number are one \
                     segment; leave it out and the cell gives one out"
                ),
            )
            .at("spec.vni"));
        }
        Ok(number)
    }

    /// One that cannot be read has its number as well. If that cannot be made
    /// out either, it may be any, and none is given out.
    async fn numbers_taken(&self) -> ApiResult<BTreeSet<u64>> {
        let found = self.collection("networks")?.list_accounted().await?;
        let readable = found.documents.iter().map(|n| n["spec"]["vni"].as_u64());
        let mut taken: BTreeSet<u64> = readable.flatten().collect();
        for network in &found.unreadable {
            match network.number("spec/vni") {
                Told::Is(number) => taken.extend([number]),
                Told::Nothing => {}
                Told::Unknown => {
                    return Err(ApiError::new(
                        Code::FailedPrecondition,
                        "a stored network cannot be read, and its number may be any",
                    ));
                }
            }
        }
        Ok(taken)
    }

    /// The number of a network is the same for as long as the network is there.
    pub(super) async fn refuse_another_number(
        &self,
        name: &ResourceName,
        spec: &Value,
    ) -> ApiResult<()> {
        let Some(asked) = spec.get("vni") else {
            return Ok(());
        };
        let stored: Network = self.typed(name).await?;
        if asked.as_u64() == Some(u64::from(stored.spec.vni)) {
            return Ok(());
        }
        Err(ApiError::invalid(
            "the number of a network does not change while it is there; make another network",
        )
        .at("spec.vni"))
    }

    /// A MAC address somebody chose is one no other on that segment has.
    pub(super) async fn refuse_a_mac_that_is_not_free(&self, spec: &Value) -> ApiResult<()> {
        let of = |field: &str| spec.get(field).and_then(Value::as_str).unwrap_or_default();
        // One that is not an address is refused where its shape is checked.
        let (Some(mac), network) = (parse_mac(of("mac")), of("network")) else {
            return Ok(());
        };
        if mac[0] & 1 == 1 || mac == [0; 6] {
            let why = "a MAC address is one interface's, and this one is of none or of many";
            return Err(ApiError::invalid(why).at("spec.mac"));
        }
        let taken = |why: String| ApiError::new(Code::FailedPrecondition, why).at("spec.mac");
        // What answers for a subnet on a node, and for a router in the fabric.
        for kind in ["subnets", "routers"] {
            let gateway = match kind {
                "routers" => gateway_mac_for,
                _ => mac_for,
            };
            let found = self.collection(kind)?.list_accounted().await?;
            let names = found.documents.iter().filter_map(name_of);
            let unread = found.unreadable.iter().map(|s| s.name.clone());
            let is_the_gateways = |name: String| parse_mac(&gateway(&name)) == Some(mac);
            if names.chain(unread).any(is_the_gateways) {
                let why = format!("{} is the gateway's on a network", of("mac"));
                return Err(taken(why));
            }
        }
        let ports = self.collection("ports")?.list_accounted().await?;
        let is_it = |said: &str| parse_mac(said) == Some(mac);
        let has_it = |p: &Value| {
            p["spec"]["network"] == network && p["spec"]["mac"].as_str().is_some_and(is_it)
        };
        let may_have_it = |p: &Unread| {
            let is_here = match p.text("spec/network") {
                Told::Is(of) => of == network,
                Told::Nothing => false,
                Told::Unknown => p.is_beside(network),
            };
            is_here
                && match p.text("spec/mac") {
                    Told::Is(said) => is_it(said),
                    Told::Nothing => false,
                    Told::Unknown => true,
                }
        };
        if ports.documents.iter().any(has_it) || ports.unreadable.iter().any(may_have_it) {
            let why = format!("another port on this network has {}", of("mac"));
            return Err(taken(why));
        }
        Ok(())
    }

    /// The same for a port that is there: the guest has been told its address.
    pub(super) async fn refuse_another_mac(
        &self,
        name: &ResourceName,
        spec: &Value,
    ) -> ApiResult<()> {
        let Some(asked) = spec.get("mac") else {
            return Ok(());
        };
        let stored: Port = self.typed(name).await?;
        if asked.as_str() == stored.spec.mac.as_deref() {
            return Ok(());
        }
        Err(ApiError::invalid(
            "a port keeps its MAC address for as long as it is there; make another port",
        )
        .at("spec.mac"))
    }

    /// The prefixes on an external network are routed to this cell, so which
    /// they are is the cell's to say, in whose project the network ever is.
    pub(super) async fn refuse_a_prefix_of_the_cell(
        &self,
        name: &ResourceName,
        spec: &Value,
        who: &Identity,
    ) -> ApiResult<()> {
        if self.is_operator(who) {
            return Ok(());
        }
        let stored = self.collection("subnets")?.get(&name.to_string()).await?;
        let stored = stored.map(|subnet| subnet["spec"].clone());
        let before = |field: &str| stored.as_ref().and_then(|spec| spec.get(field));
        let says_another = |field: &&str| {
            spec.get(field)
                .is_some_and(|asked| Some(asked) != before(field))
        };
        let Some(field) = ["cidr", "gateway"].into_iter().find(|f| says_another(f)) else {
            return Ok(());
        };
        let network = spec.get("network").or(before("network"));
        let network = network.and_then(Value::as_str).unwrap_or_default();
        let network = self.collection("networks")?.get(network).await?;
        if !network.is_some_and(|n| n["spec"]["external"] == Value::Bool(true)) {
            return Ok(());
        }
        Err(ApiError::forbidden(
            "the prefixes on an external network are given to this cell from above, so a cell \
             operator says which they are",
        )
        .at(format!("spec.{field}")))
    }
}
