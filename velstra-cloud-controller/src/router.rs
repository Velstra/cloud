//! Recording a tenant's requested routed adjacency in the fabric.
//!
//! A cloud router is a *statement of adjacency*: these networks reach one
//! another, everything else does not. The fabric calls the same thing an
//! IP-VRF — a routed VNI, an anycast gateway MAC, and the set of L2 VNIs it
//! routes between — and that is what this controller writes.
//!
//! Like [`crate::network`], this is a cell-wide fact no node can state, so a
//! controller states it and leader election means exactly one process does.
//!
//! **Why the numbers are derived and not allocated.** A router needs an L3 VNI
//! and a gateway MAC, and nothing in this control plane allocates numbers — the
//! one place that could (a VNI allocator for `NetworkSpec.vni`) does not exist
//! either. An allocator is state, and state that lives only in a controller is
//! state that a failover loses: a restarted controller that re-allocates hands
//! a running tenant a *different* routed VNI, and every guest's default gateway
//! goes away. So both numbers are a pure function of the router's name, exactly
//! as fabric derives a security group's `policy_id` from its name and for the
//! same reason — the same name maps to the same numbers on any host, across
//! restarts, in either of two controllers racing a handover. Nothing to lose,
//! nothing to reconcile, and a collision is refused by the fabric by name
//! rather than resolved arbitrarily.

use std::{collections::BTreeSet, sync::Arc};

use tracing::{info, warn};
use velstra_cloud_fabric::pb;
use velstra_cloud_model::{
    access::Writer,
    meta::{Condition, ConditionStatus, ResourceName, condition, set_condition},
    network::{gateway_mac_for, l3_vni_for},
    reconcile::{FinalizerStep, finalizer_step},
    references::{NOT_OF_THIS_PROJECT, Stranger},
    resources::{
        FABRIC_RELEASE_FINALIZER, NetworkSpec, NetworkStatus, Router, RouterSpec, RouterStatus,
    },
};
use velstra_cloud_store::TypedStore;

use crate::{
    Result,
    numbers::{self, NOT_ITS_OWN},
    runner::Reconciler,
    status::StatusWriter,
};

const WHO: &str = "router";

/// The condition this controller owns: whether routing is verified in the data plane.
const ROUTED: &str = "Routed";

pub struct RouterController {
    /// A router has no agent — no single machine owns a cell-wide routing fact
    /// — so its condition goes through the narrow path that lets a controller
    /// write `status` on an object nobody holds. See [`crate::status`].
    say: StatusWriter<RouterSpec, RouterStatus>,
    routers: TypedStore<RouterSpec, RouterStatus>,
    networks: TypedStore<NetworkSpec, NetworkStatus>,
    /// Where the fabric's orchestrator answers. `None` disables mirroring, which
    /// is what a cell with no data plane wants: the control plane works and
    /// nothing claims a router is in force.
    fabric: Option<Arc<str>>,
}

impl RouterController {
    pub fn new(
        store: Arc<dyn velstra_cloud_store::Store>,
        cell: &str,
        networks: TypedStore<NetworkSpec, NetworkStatus>,
        fabric: Option<String>,
    ) -> Self {
        Self {
            say: StatusWriter::new(store.clone(), cell, "routers", WHO),
            routers: TypedStore::new(store, cell, "routers"),
            networks,
            fabric: fabric.map(Arc::from),
        }
    }

    /// The VNIs of the networks this router joins, or why they cannot be had.
    ///
    /// A name that resolves to nothing is **refused rather than skipped**. A
    /// router silently routing three of its four networks is the worst outcome
    /// available: it looks configured, the fourth tenant's traffic is dropped by
    /// a data plane that was never told about it, and nothing anywhere says so.
    /// Waiting until the name exists costs a reconcile; guessing costs a
    /// debugging session.
    async fn vnis_for(&self, router: &Router) -> Result<std::result::Result<Vec<u32>, String>> {
        // No `..`: everything a router says has to reach the fabric or be
        // refused here. One field today, and the next one is a compile error
        // until somebody decides which.
        let RouterSpec { networks } = &router.spec;
        if networks.is_empty() {
            return Ok(Err(
                "no networks, so there is nothing to route between; add at least two".into(),
            ));
        }
        let numbers = numbers::read(&self.networks).await?;
        let mut vnis = Vec::new();
        let mut missing = Vec::new();
        for name in networks {
            match self.networks.get(name).await? {
                Some(network) if numbers.belongs_to(&network).is_some() => {
                    return Ok(Err(format!("{name} cannot be routed: {NOT_ITS_OWN}")));
                }
                Some(network) => vnis.push(network.spec.vni),
                None => missing.push(name.clone()),
            }
        }
        if !missing.is_empty() {
            return Ok(Err(format!(
                "waiting for {}, which {} not exist yet",
                missing.join(", "),
                if missing.len() == 1 { "does" } else { "do" }
            )));
        }
        // A set written as a list: the same network named twice is one network
        // routed once, and fabric would otherwise see a duplicate VNI.
        vnis.sort_unstable();
        vnis.dedup();
        Ok(Ok(vnis))
    }

    /// The numbers of those of its networks that are of its own project. One that
    /// may be an older network's stays: this is what takes a leg off.
    async fn own_vnis(&self, router: &Router) -> Result<BTreeSet<u32>> {
        let numbers = numbers::read(&self.networks).await?;
        let mut own = BTreeSet::new();
        for name in &router.spec.networks {
            if !ResourceName::parse(name).is_ok_and(|name| name.is_beside(&router.meta.name)) {
                continue;
            }
            if let Some(network) = self.networks.get(name).await?
                && numbers.is_an_older_ones(&network).is_none()
            {
                own.insert(network.spec.vni);
            }
        }
        Ok(own)
    }
}

/// Leave this router no other networks on the fabric than these.
async fn keep_only(
    endpoint: &str,
    router: &Router,
    own: &BTreeSet<u32>,
) -> std::result::Result<(), String> {
    let mut client = velstra_cloud_fabric::connect(endpoint)
        .await
        .map_err(|e| e.to_string())?;
    let known = client.list_ip_vrfs(pb::ListIpVrfsRequest {}).await;
    let known = known.map_err(|e| e.message().to_string())?.into_inner();
    let name = router.meta.name.to_string();
    let Some(mut routed) = known.ip_vrfs.into_iter().find(|vrf| vrf.name == name) else {
        return Ok(());
    };
    let before = routed.networks.len();
    routed.networks.retain(|vni| own.contains(vni));
    if routed.networks.len() == before {
        return Ok(());
    }
    info!(router = %name, networks = ?routed.networks, "taking networks of others off the fabric");
    let gone = client.add_ip_vrf(routed).await;
    gone.map(drop).map_err(|e| e.message().to_string())
}

/// Remove the routed context of this name, if the fabric has one.
///
/// By its name and not by the number derived from it: another router may hold that
/// number, and then the fabric has refused this one.
async fn retire(endpoint: &str, name: &str) -> std::result::Result<(), String> {
    let mut client = velstra_cloud_fabric::connect(endpoint)
        .await
        .map_err(|e| e.to_string())?;
    let complete = velstra_cloud_fabric::is_up_to_date(&mut client).await;
    complete.map_err(|e| e.message().to_string())?;
    let known = client.list_ip_vrfs(pb::ListIpVrfsRequest {}).await;
    let known = known.map_err(|e| e.message().to_string())?.into_inner();
    let Some(routed) = known.ip_vrfs.into_iter().find(|vrf| vrf.name == name) else {
        return Ok(());
    };
    let l3_vni = routed.l3_vni;
    let gone = client
        .remove_ip_vrf(pb::RemoveIpVrfRequest { l3_vni })
        .await;
    gone.map_err(|e| e.message().to_string())?;
    info!(router = %name, l3_vni, "retired the routed context");
    Ok(())
}

impl Reconciler for RouterController {
    type Spec = RouterSpec;
    type Status = RouterStatus;

    /// Its own legs stay on the fabric, as far as they are there.
    async fn take_off(&self, router: &Router, stranger: &Stranger) -> Result<()> {
        if let Some(endpoint) = &self.fabric {
            // It may be on the fabric from before, and its own legs stay there.
            if self.guard(router).await? {
                return Ok(());
            }
            let own = self.own_vnis(router).await?;
            if let Err(error) = keep_only(endpoint, router, &own).await {
                warn!(router = %router.meta.name, %error, "cannot take the leg off the fabric yet");
                return Ok(());
            }
        }
        let (no, why) = (ConditionStatus::False, stranger.to_string());
        self.say(router, no, NOT_OF_THIS_PROJECT, &why, None).await
    }

    fn name(&self) -> &'static str {
        "router"
    }

    async fn reconcile(&self, name: &str, object: Option<&Router>) -> Result<()> {
        let Some(router) = object else {
            // The finalizer below means the fabric had let go before the record went.
            return Ok(());
        };
        if router.meta.is_deleting() {
            return self.let_go(router).await;
        }
        let Some(endpoint) = self.fabric.clone() else {
            // A cell with no fabric is a supported configuration, not an
            // unfinished one — and this controller is a router's *only*
            // possible reporter, so saying nothing here left every router in
            // such a cell at `observedGeneration: 0` for ever.
            //
            // Which is not a quiet state. The console has exactly two facts to
            // work from, generation and observedGeneration, and renders that
            // pair as "Creating" for fifteen minutes and "Not reported"
            // afterwards — words for work in progress, on an object no process
            // in the cell was ever going to touch. Measured live: a router
            // polled every two seconds for ninety seconds, forty-six identical
            // samples, not one byte of status written, while the console
            // counted the minutes.
            //
            // Record the lack of forwarding as a failure. A settled but
            // disconnected router must not render as operational.
            return self
                .say(
                    router,
                    ConditionStatus::False,
                    "NoFabric",
                    "No network fabric is configured. This router cannot forward traffic.",
                    None,
                )
                .await;
        };

        // Before anything is on the fabric, so that a delete cannot leave it there.
        if self.guard(router).await? {
            return Ok(());
        }

        let vnis = match self.vnis_for(router).await? {
            Ok(vnis) => vnis,
            Err(why) => {
                return self
                    .say(router, ConditionStatus::False, "Incomplete", &why, None)
                    .await;
            }
        };

        let l3_vni = l3_vni_for(name);
        let gateway_mac = gateway_mac_for(name);
        // Restated on every pass. Fabric's `add_ip_vrf` is a restatement keyed
        // on the VRF's name, so this converges after a fabric restart, a
        // controller failover, or a network joining late — and a *different*
        // router reaching for the same numbers is still refused, loudly, which
        // is what a derived number space needs.
        let spec = pb::IpVrfSpec {
            l3_vni,
            name: name.to_string(),
            gateway_mac: gateway_mac.clone(),
            networks: vnis,
        };
        let assigned = Some((l3_vni, gateway_mac));
        match velstra_cloud_fabric::connect(&endpoint).await {
            Ok(mut client) => match client.add_ip_vrf(spec).await {
                Ok(_) => {
                    self.say(
                        router,
                        ConditionStatus::False,
                        "ForwardingUnverified",
                        "Routing is not verified. Guests may not reach other networks.",
                        assigned,
                    )
                    .await
                }
                Err(status) => {
                    warn!(router = %name, error = %status, "the fabric refused the router");
                    // The numbers are still recorded on a refusal: they are what
                    // the operator needs to read the fabric's message, which
                    // names the VNI and not the router.
                    self.say(
                        router,
                        ConditionStatus::False,
                        "Refused",
                        status.message(),
                        assigned,
                    )
                    .await
                }
            },
            Err(e) => {
                // Unreachable is a wait, not a verdict.
                warn!(router = %name, error = %e, "cannot reach the fabric");
                Ok(())
            }
        }
    }
}

impl RouterController {
    /// Put the guard on, if it is not there. Whether this wrote the record.
    async fn guard(&self, router: &Router) -> Result<bool> {
        if finalizer_step(&router.meta, FABRIC_RELEASE_FINALIZER) != FinalizerStep::Add {
            return Ok(false);
        }
        let mut next = router.clone();
        next.meta.add_finalizer(FABRIC_RELEASE_FINALIZER);
        self.routers.update(&next, &Writer::controller(WHO)).await?;
        Ok(true)
    }

    /// Take a deleted router off the fabric, then its guard, then the record.
    async fn let_go(&self, router: &Router) -> Result<()> {
        let name = router.meta.name.to_string();
        let writer = Writer::controller(WHO);
        if finalizer_step(&router.meta, FABRIC_RELEASE_FINALIZER) == FinalizerStep::Delete {
            let revision = router.meta.revision;
            self.routers.delete(&name, revision, &writer).await?;
            return Ok(());
        }
        if !router.meta.has_finalizer(FABRIC_RELEASE_FINALIZER) {
            return Ok(());
        }
        let Some(endpoint) = &self.fabric else {
            let why = "Fabric is not configured, so the router cannot be taken off it yet";
            let (no, reason) = (ConditionStatus::False, "CleanupUnavailable");
            return self.say(router, no, reason, why, None).await;
        };
        if let Err(error) = retire(endpoint, &name).await {
            warn!(router = %name, %error, "waiting to take the router off the fabric");
            return Ok(());
        }
        let mut next = router.clone();
        next.meta.remove_finalizer(FABRIC_RELEASE_FINALIZER);
        self.routers.update(&next, &writer).await?;
        Ok(())
    }

    /// Record what happened on the router itself, and write only when it
    /// changed — a settled object must cost nothing.
    async fn say(
        &self,
        router: &Router,
        status: ConditionStatus,
        reason: &str,
        message: &str,
        assigned: Option<(u32, String)>,
    ) -> Result<()> {
        let generation = router.meta.generation;
        let mut next = router.clone();
        if let Some((l3_vni, gateway_mac)) = assigned {
            next.status.l3_vni = l3_vni;
            next.status.gateway_mac = gateway_mac;
        }
        let want = Condition::new(ROUTED, status, reason, message, generation);
        let settled = condition(&router.status.conditions, ROUTED).is_some_and(|c| {
            c.status == want.status
                && c.reason == want.reason
                && c.message == want.message
                && c.observed_generation == generation
        });
        // The numbers are part of what must match: a router whose condition is
        // already `Routed` but whose recorded VNI is stale would never be
        // corrected if the condition alone decided.
        if settled
            && next.status.l3_vni == router.status.l3_vni
            && next.status.gateway_mac == router.status.gateway_mac
        {
            return Ok(());
        }
        set_condition(&mut next.status.conditions, want);
        next.status.observed_generation = generation;
        self.say.write(router, &next).await?;
        if status == ConditionStatus::True {
            info!(
                router = %router.meta.name,
                l3_vni = next.status.l3_vni,
                "routed by the fabric"
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use velstra_cloud_model::{
        meta::{Meta, Placement, ResourceName},
        resources::Resource,
    };
    use velstra_cloud_store::{MemoryStore, Store};

    use super::*;

    const CELL: &str = "cell-1";

    fn stores() -> (
        Arc<dyn Store>,
        TypedStore<RouterSpec, RouterStatus>,
        TypedStore<NetworkSpec, NetworkStatus>,
    ) {
        let raw: Arc<dyn Store> = Arc::new(MemoryStore::new());
        (
            raw.clone(),
            TypedStore::new(raw.clone(), CELL, "routers"),
            TypedStore::new(raw, CELL, "networks"),
        )
    }

    fn meta(name: &str) -> Meta {
        Meta::new(
            ResourceName::parse(name).unwrap(),
            Placement::new("eu-central", CELL),
        )
    }

    /// Made in the order of their names, whatever the clock says.
    async fn add_network(nets: &TypedStore<NetworkSpec, NetworkStatus>, id: &str, vni: u32) {
        let mut network = Resource::new(
            meta(&format!("projects/p1/networks/{id}")),
            NetworkSpec {
                host_bridge: String::new(),
                vni,
                mtu: 1500,
                external: false,
                announce: Default::default(),
            },
            NetworkStatus::default(),
        );
        network.meta.created_at.0 = id.bytes().map(u64::from).sum();
        nets.create(
            &network,
            &velstra_cloud_model::access::Writer::controller("router"),
        )
        .await
        .unwrap();
    }

    fn router(networks: &[&str]) -> Router {
        Resource::new(
            meta("projects/p1/routers/r1"),
            RouterSpec {
                networks: networks.iter().map(|n| n.to_string()).collect(),
            },
            RouterStatus::default(),
        )
    }

    /// The ordinary case: the router's networks resolve to their VNIs.
    #[tokio::test]
    async fn a_routers_networks_resolve_to_their_vnis() {
        let (raw, _routers, nets) = stores();
        add_network(&nets, "n1", 5001).await;
        add_network(&nets, "n2", 5002).await;
        let c = RouterController::new(raw, CELL, nets, None);

        let vnis = c
            .vnis_for(&router(&[
                "projects/p1/networks/n1",
                "projects/p1/networks/n2",
            ]))
            .await
            .unwrap();
        assert_eq!(vnis, Ok(vec![5001, 5002]));
    }

    /// The number would route the other network's traffic.
    #[tokio::test]
    async fn a_network_with_anothers_number_is_not_routed() {
        let (raw, _routers, nets) = stores();
        for (id, vni) in [("n1", 5001), ("n2", 5002), ("n3", 5001)] {
            add_network(&nets, id, vni).await;
        }
        let c = RouterController::new(raw, CELL, nets, None);
        let both = ["projects/p1/networks/n2", "projects/p1/networks/n3"];
        let why = c.vnis_for(&router(&both)).await.unwrap().unwrap_err();
        assert!(why.contains("projects/p1/networks/n3"), "{why}");
        assert!(!why.contains("networks/n1"), "{why}");
    }

    /// A network named twice is one network routed once. Fabric would see a
    /// duplicate VNI in the set otherwise.
    #[tokio::test]
    async fn the_same_network_twice_is_routed_once() {
        let (raw, _routers, nets) = stores();
        add_network(&nets, "n1", 5001).await;
        let c = RouterController::new(raw, CELL, nets, None);

        let vnis = c
            .vnis_for(&router(&[
                "projects/p1/networks/n1",
                "projects/p1/networks/n1",
            ]))
            .await
            .unwrap();
        assert_eq!(vnis, Ok(vec![5001]));
    }

    /// A name that resolves to nothing stops the whole router, and says which
    /// name.
    ///
    /// **This is the point of the test.** Skipping the missing one would leave a
    /// router that looks configured and silently drops one tenant's traffic —
    /// the exact shape of defect this codebase keeps finding. Refusing costs a
    /// reconcile; guessing costs a debugging session.
    #[tokio::test]
    async fn a_network_that_does_not_exist_stops_the_router_and_is_named() {
        let (raw, _routers, nets) = stores();
        add_network(&nets, "n1", 5001).await;
        let c = RouterController::new(raw, CELL, nets, None);

        let why = c
            .vnis_for(&router(&[
                "projects/p1/networks/n1",
                "projects/p1/networks/gone",
            ]))
            .await
            .unwrap()
            .expect_err("a router routed around a network that does not exist");
        assert!(why.contains("projects/p1/networks/gone"), "{why}");
        assert!(
            !why.contains("networks/n1"),
            "the wait names a network that is present: {why}"
        );
    }

    /// A router with no networks is waiting, not broken — and the reason says so
    /// rather than leaving an empty IP-VRF on the fabric.
    #[tokio::test]
    async fn a_router_with_no_networks_says_what_it_is_waiting_for() {
        let (raw, _routers, nets) = stores();
        let c = RouterController::new(raw, CELL, nets, None);

        let why = c
            .vnis_for(&router(&[]))
            .await
            .unwrap()
            .expect_err("an empty router was mirrored anyway");
        assert!(why.contains("nothing to route"), "{why}");
    }

    /// What the fabric held for a router may still be there when a cell is started
    /// without its fabric, so the record says that and stays.
    #[tokio::test]
    async fn a_mirrored_router_is_not_let_go_without_its_fabric() {
        let (raw, routers, nets) = stores();
        let mut r = router(&["projects/p1/networks/n1"]);
        r.meta.add_finalizer(FABRIC_RELEASE_FINALIZER);
        r.meta.deleted_at = Some(velstra_cloud_model::meta::Timestamp::now());
        routers.create(&r, &Writer::controller(WHO)).await.unwrap();
        let c = RouterController::new(raw, CELL, nets, None);

        crate::sweep(&c, &routers).await.unwrap();

        let name = "projects/p1/routers/r1";
        let after = routers.get(name).await.unwrap().expect("the record went");
        assert!(after.meta.has_finalizer(FABRIC_RELEASE_FINALIZER));
        let said = condition(&after.status.conditions, ROUTED).unwrap();
        assert_eq!(said.reason, "CleanupUnavailable", "{said:?}");
    }

    /// **With no fabric, a router says so — it does not fall silent.**
    ///
    /// This controller is a router's only possible reporter, so saying nothing
    /// left the object at `observedGeneration: 0` for ever. That is not a quiet
    /// state: the console has two facts to work from, generation and
    /// observedGeneration, and renders that pair as "Creating" for fifteen
    /// minutes and "Not reported" afterwards — words for work in progress, on
    /// an object no process in the cell was ever going to touch. Measured on a
    /// live cell: forty-six samples over ninety seconds, every one identical,
    /// not one byte of status written.
    ///
    /// The answer is negative because no gateway exists, with no VNI recorded
    /// because nothing was routed.
    #[tokio::test]
    async fn with_no_fabric_a_router_says_there_is_nothing_to_route_to() {
        let (raw, routers, nets) = stores();
        add_network(&nets, "n1", 5001).await;
        let r = router(&["projects/p1/networks/n1"]);
        routers
            .create(
                &r,
                &velstra_cloud_model::access::Writer::controller("router"),
            )
            .await
            .unwrap();
        // As the watch would hand it over: the stored object, with the
        // revision the store actually holds.
        let stored = routers
            .get("projects/p1/routers/r1")
            .await
            .unwrap()
            .unwrap();
        let c = RouterController::new(raw, CELL, nets, None);

        c.reconcile("projects/p1/routers/r1", Some(&stored))
            .await
            .expect("a cell with no fabric must still reconcile");

        let after = routers
            .get("projects/p1/routers/r1")
            .await
            .unwrap()
            .unwrap();
        let said = condition(&after.status.conditions, ROUTED)
            .expect("a router with no fabric said nothing at all");
        assert_eq!(said.status, ConditionStatus::False, "{said:?}");
        assert_eq!(said.reason, "NoFabric", "{said:?}");
        assert!(said.message.contains("cannot forward traffic"), "{said:?}");
        assert_eq!(
            after.status.observed_generation, after.meta.generation,
            "a router that has been answered still reads as waiting"
        );
        assert_eq!(
            after.status.l3_vni, 0,
            "a router recorded a routed VNI nothing was told about"
        );
    }
}
