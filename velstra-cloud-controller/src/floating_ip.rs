//! Floating IPs: an address, and what it currently reaches.
//!
//! Three facts have to line up, and each is stated by exactly one thing:
//!
//! 1. **Which address.** Decided here, by counting what the subnet already
//!    holds — the same counting the ports use, from
//!    [`velstra_cloud_model::ipam`], because one range must have one allocator.
//!    Written into `spec`, like a port's address, so a person can pin it.
//! 2. **That the fabric holds it.** `AllocateFloatingIp` against the fabric
//!    subnet the network controller mirrored. The fabric answers with an id,
//!    and that id — not the address — is what every later call is keyed on, so
//!    it is recorded on the object.
//! 3. **What it reaches.** `spec.port` is what an operator asked for;
//!    `status.associated` is what the fabric has. The two differing is what a
//!    reconcile is *for*, and a floating IP pointing at nothing is not a
//!    failure — it is the state the whole idea exists to make possible.
//!
//! **Why the fabric is asked rather than remembered.** The association could be
//! inferred from `status`, and then a fabric that lost or never applied it would
//! never be corrected: the control plane would agree with itself forever while
//! the address reached nothing. Each pass reads the fabric's own answer and
//! makes it match.

use std::sync::Arc;

use tracing::{info, warn};
use velstra_cloud_fabric::pb;
use velstra_cloud_model::{
    access::Writer,
    ipam::{assign_floating, unaddressable_condition},
    loadbalancer::{LoadBalancerSpec, LoadBalancerStatus},
    meta::{Condition, ConditionStatus, condition, set_condition},
    reconcile::{FinalizerStep, finalizer_step},
    references::{NOT_OF_THIS_PROJECT, Stranger},
    resources::{
        FABRIC_RELEASE_FINALIZER, FloatingIp, FloatingIpSpec, FloatingIpStatus, NodeSpec,
        NodeStatus, Port, PortSpec, PortStatus, SubnetSpec, SubnetStatus,
    },
};
use velstra_cloud_store::TypedStore;

use crate::{
    Result,
    address::{NOT_ALLOWED, beside_unread, not_for_a_project},
    runner::Reconciler,
    status::StatusWriter,
};

/// What the fabric says of an address that the port does not have.
const NOT_BOUND: &str = "was not bound to port";

const WHO: &str = "floating-ip";

/// The condition this controller owns: whether the address exists and reaches
/// what it was told to.
const ALLOCATED: &str = "Allocated";

pub struct FloatingIpController {
    /// Written, for the address — a controller writing `spec` is the ordinary
    /// half of the split, and it is the same arrangement a port's address has.
    floating: TypedStore<FloatingIpSpec, FloatingIpStatus>,
    /// Written, for everything a controller observed. A floating IP has no
    /// agent: the port it names may not even be placed yet.
    say: StatusWriter<FloatingIpSpec, FloatingIpStatus>,
    subnets: TypedStore<SubnetSpec, SubnetStatus>,
    ports: TypedStore<PortSpec, PortStatus>,
    /// Read, never written: a load balancer's VIP comes out of the same range,
    /// and a floating IP must never be given one.
    balancers: TypedStore<LoadBalancerSpec, LoadBalancerStatus>,
    /// Read, never written: none of their addresses is anybody's public one.
    nodes: TypedStore<NodeSpec, NodeStatus>,
    fabric: Option<Arc<str>>,
}

impl FloatingIpController {
    pub fn new(
        store: Arc<dyn velstra_cloud_store::Store>,
        cell: &str,
        floating: TypedStore<FloatingIpSpec, FloatingIpStatus>,
        subnets: TypedStore<SubnetSpec, SubnetStatus>,
        ports: TypedStore<PortSpec, PortStatus>,
        balancers: TypedStore<LoadBalancerSpec, LoadBalancerStatus>,
        fabric: Option<String>,
    ) -> Self {
        Self {
            floating,
            nodes: TypedStore::new(store.clone(), cell, "nodes"),
            say: StatusWriter::new(store, cell, "floatingips", WHO),
            subnets,
            ports,
            balancers,
            fabric: fabric.map(Arc::from),
        }
    }

    /// Give this floating IP an address if it has none.
    ///
    /// Returns whether one was written. A write is the end of the pass: it bumps
    /// the generation, the queue hands the object back, and the next pass sees a
    /// floating IP that has an address — rather than this one carrying on with a
    /// copy it wrote and might not have.
    async fn address(&self, fip: &FloatingIp) -> Result<bool> {
        if fip.spec.address.is_some() {
            return Ok(false);
        }
        // Read before counting, committed against below: see
        // [`crate::address`] for the race this closes.
        let range = self.floating.ipam_admission(&fip.spec.subnet).await?;
        let subnet = self.subnets.get(&fip.spec.subnet).await?;
        let ports = self.ports.list_accounted().await?;
        let others = self.floating.list_accounted().await?;
        let balancers = self.balancers.list_accounted().await?;
        let subnet = subnet
            .map(|subnet| beside_unread(&subnet, &ports, &others, &balancers))
            .transpose()?;
        match assign_floating(
            fip,
            subnet.as_ref(),
            &ports.objects,
            &others.objects,
            &balancers.objects,
        ) {
            Ok(None) => Ok(false),
            Ok(Some(address)) => {
                let mut next = fip.clone();
                next.spec.address = Some(address.clone());
                // The spec moved, so the generation moves with it — that is what
                // makes anything downstream notice, and the store refuses a
                // spec change that forgot it.
                next.meta.generation += 1;
                self.floating
                    .clone()
                    .with_admission(Some(range))
                    .update(&next, &Writer::controller(WHO))
                    .await?;
                info!(floating_ip = %fip.meta.name, %address, "gave a floating IP its address");
                Ok(true)
            }
            Err(why) => {
                // The same words a port gets for the same three situations, so
                // an operator reads one vocabulary and not two.
                let want = unaddressable_condition(&why, fip.meta.generation);
                let mut next = fip.clone();
                set_condition(&mut next.status.conditions, want);
                next.status.observed_generation = fip.meta.generation;
                if next.status != fip.status {
                    self.say.write(fip, &next).await?;
                }
                Ok(true)
            }
        }
    }

    /// A routed address, bound to the port as a second address.
    ///
    /// The datapath has to accept it as a source from that port and deliver it
    /// as a destination to it — which is what a bound address *is*, and the
    /// reason a routed address needs no allocation and no association: there is
    /// nothing translating, so there is nothing to translate between.
    ///
    /// Held and pointing at nothing is a state, not a failure — it is the
    /// reason the object exists — so an address with no port settles as
    /// allocated-and-idle rather than being reported as broken.
    async fn bind_to_port(
        &self,
        client: &mut velstra_cloud_fabric::Connected,
        fip: &FloatingIp,
        address: &str,
    ) -> Result<()> {
        if fip.spec.port.is_empty() {
            return self
                .settle(
                    fip,
                    ConditionStatus::True,
                    "Held",
                    "allocated and bound to nothing, which is an address kept for later",
                    Some((String::new(), String::new())),
                )
                .await;
        }
        let Some(port) = self.ports.get(&fip.spec.port).await? else {
            return self
                .settle(
                    fip,
                    ConditionStatus::False,
                    "NoPort",
                    &format!("{} does not exist", fip.spec.port),
                    None,
                )
                .await;
        };
        // The fabric's own id for the port, found the same way the translated
        // path finds it: by the tap and host the port reports, because that is
        // what the fabric keyed it on when the node created it.
        let port_id = match self.target(client, &port).await {
            Ok(Ok((id, _fixed))) => id,
            Ok(Err(why)) => {
                return self
                    .settle(fip, ConditionStatus::False, "NoPort", &why, None)
                    .await;
            }
            Err(status) => {
                warn!(floating_ip = %fip.meta.name, error = %status, "the fabric would not say");
                return Ok(());
            }
        };
        // Already bound, as far as this side knows — and "as far as this side
        // knows" is doing real work in that sentence.
        //
        // Everywhere else in this file the fabric is *asked* rather than
        // remembered, because a fabric that lost an association would otherwise
        // never be corrected. That is not possible here: the fabric reports one
        // address per port (`PortInfo.ip`, the fixed one) and offers no call
        // that lists a port's bound addresses, so there is nothing to compare
        // against. Re-binding blindly is not an option either — the call is not
        // idempotent, and the second one is refused as "already allocated",
        // which would leave every routed address reporting a failure one pass
        // after it worked.
        //
        // So this one fact is remembered. The cost is stated rather than
        // hidden: a fabric restored from a snapshot older than the binding will
        // not have it, and nothing here will notice. Clearing `spec.port` and
        // setting it again re-binds. The fix is a fabric that can list a port's
        // addresses, and then this becomes a comparison like the rest.
        if fip.status.associated == address {
            return Ok(());
        }
        match client
            .bind_port_subnet(pb::BindPortSubnetRequest {
                port_id,
                subnet_id: fip.spec.subnet.clone(),
                ip: address.to_string(),
            })
            .await
        {
            Ok(_) => {
                self.settle(
                    fip,
                    ConditionStatus::True,
                    // Not "Forwarding": nothing forwards. The guest holds it.
                    "Held By The Guest",
                    "",
                    Some((String::new(), address.to_string())),
                )
                .await
            }
            Err(status) => {
                warn!(
                    floating_ip = %fip.meta.name,
                    error = %status,
                    "the fabric refused to bind the address to the port"
                );
                self.settle(
                    fip,
                    ConditionStatus::False,
                    "Refused",
                    status.message(),
                    None,
                )
                .await
            }
        }
    }

    /// The fabric's own view of this address, allocating it if it has none.
    async fn on_fabric(
        &self,
        client: &mut velstra_cloud_fabric::Connected,
        fip: &FloatingIp,
        address: &str,
    ) -> std::result::Result<pb::FloatingIpInfo, Box<velstra_cloud_fabric::Status>> {
        if !fip.status.fabric_id.is_empty() {
            // Asked, not assumed: an id this side remembers and the fabric has
            // forgotten — a fabric restored from an older snapshot, a cell
            // rebuilt — must become an allocation again, not a run of calls
            // against an id that names nothing.
            let known = client
                .list_floating_ips(pb::ListFloatingIpsRequest {})
                .await
                .map_err(Box::new)?
                .into_inner()
                .floating_ips
                .into_iter()
                .find(|f| f.id == fip.status.fabric_id);
            if let Some(known) = known {
                return Ok(known);
            }
            warn!(
                floating_ip = %fip.meta.name,
                fabric_id = %fip.status.fabric_id,
                "the fabric no longer knows this address; allocating it again"
            );
        }
        Ok(client
            .allocate_floating_ip(pb::AllocateFloatingIpRequest {
                subnet_id: fip.spec.subnet.clone(),
                // Never empty. The address was decided by the counting above,
                // and letting the fabric pick would be the second allocator this
                // whole design exists to not have.
                ip: address.to_string(),
            })
            .await
            .map_err(Box::new)?
            .into_inner())
    }

    /// The fabric's id for the port this floating IP names, and the fixed
    /// address to forward to — or why there isn't one yet.
    ///
    /// Matched on `(tap, host)` for the same reason the node agent's teardown
    /// is: a tap name is deliberately identical on every node, so a match on the
    /// name alone would find a *different* guest's port on another machine.
    async fn target(
        &self,
        client: &mut velstra_cloud_fabric::Connected,
        port: &Port,
    ) -> std::result::Result<
        std::result::Result<(String, String), String>,
        Box<velstra_cloud_fabric::Status>,
    > {
        let (Some(tap), Some(node)) = (
            port.status.tap_device.as_deref(),
            port.status.node.as_deref(),
        ) else {
            return Ok(Err(format!(
                "{} is not on a node yet, so there is nothing to forward to",
                port.meta.name
            )));
        };
        let host = node.strip_prefix("nodes/").unwrap_or(node);
        let Some(address) = port.spec.address.as_deref() else {
            return Ok(Err(format!(
                "{} has no address of its own yet",
                port.meta.name
            )));
        };
        let found = client
            .list_ports(pb::ListPortsRequest {})
            .await
            .map_err(Box::new)?
            .into_inner()
            .ports
            .into_iter()
            .find(|p| p.tap == tap && p.host == host);
        Ok(match found {
            Some(p) => Ok((p.id, address.to_string())),
            None => Err(format!(
                "{} is placed on {host} but the fabric has no port for it yet",
                port.meta.name
            )),
        })
    }

    /// Take the address out of the fabric: off its port if it is routed, or else back to
    /// the fabric's pool.
    async fn withdraw(&self, fip: &FloatingIp) -> std::result::Result<(), String> {
        if fip.spec.delivery != velstra_cloud_model::public::Delivery::Routed {
            return self.release(fip).await;
        }
        let (Some(endpoint), false) = (&self.fabric, fip.status.associated.is_empty()) else {
            return Ok(());
        };
        let port = self.ports.get(&fip.spec.port).await;
        let Some(port) = port.map_err(|e| e.to_string())? else {
            // The fabric took it away with the port.
            return Ok(());
        };
        let mut client = velstra_cloud_fabric::connect_up_to_date(endpoint)
            .await
            .map_err(|e| e.to_string())?;
        let target = self.target(&mut client, &port).await;
        let Ok((port_id, _)) = target.map_err(|e| e.message().to_string())? else {
            return Ok(());
        };
        let bound = pb::UnbindPortAddressRequest {
            port_id,
            subnet_id: fip.spec.subnet.clone(),
            addr: fip.status.associated.clone(),
        };
        match client.unbind_port_address(bound).await {
            Ok(_) => Ok(()),
            // An earlier pass has done it, and did not get to write it down. A member
            // that does not lead refuses with the same code and other words.
            Err(e) if e.message().contains(NOT_BOUND) => Ok(()),
            Err(e) => Err(e.message().to_string()),
        }
    }

    /// Hand the address back to the fabric, association first.
    ///
    /// The fabric refuses to release one that is still associated, and it is
    /// right to: an address released out from under a live association would
    /// leave a port forwarding from an address somebody else can now be given.
    async fn release(&self, fip: &FloatingIp) -> std::result::Result<(), String> {
        if fip.status.fabric_id.is_empty() {
            // Never reached the fabric, so there is nothing there to hand back.
            return Ok(());
        }
        let Some(endpoint) = self.fabric.clone() else {
            // A cell with no fabric never allocated it either. Refusing to let
            // the object go here would pin every floating IP in such a cell
            // forever.
            return Ok(());
        };
        let mut client = velstra_cloud_fabric::connect_up_to_date(&endpoint)
            .await
            .map_err(|e| e.to_string())?;
        let id = fip.status.fabric_id.clone();
        let known = client
            .list_floating_ips(pb::ListFloatingIpsRequest {})
            .await
            .map_err(|e| e.message().to_string())?
            .into_inner()
            .floating_ips
            .into_iter()
            .find(|f| f.id == id);
        let Some(known) = known else {
            // Already gone from the fabric. Releasing again would be an error
            // about a thing that is already in the state being asked for.
            return Ok(());
        };
        if !known.assoc_port.is_empty() {
            client
                .disassociate_floating_ip(pb::DisassociateFloatingIpRequest { id: id.clone() })
                .await
                .map_err(|e| e.message().to_string())?;
        }
        client
            .release_floating_ip(pb::ReleaseFloatingIpRequest { id })
            .await
            .map_err(|e| e.message().to_string())?;
        Ok(())
    }
}

impl Reconciler for FloatingIpController {
    type Spec = FloatingIpSpec;
    type Status = FloatingIpStatus;

    async fn take_off(&self, fip: &FloatingIp, stranger: &Stranger) -> Result<()> {
        if let Err(error) = self.withdraw(fip).await {
            warn!(floating_ip = %fip.meta.name, %error, "cannot take back the address yet");
            return Ok(());
        }
        let nothing = Some((String::new(), String::new()));
        let (no, why) = (ConditionStatus::False, stranger.to_string());
        self.settle(fip, no, NOT_OF_THIS_PROJECT, &why, nothing)
            .await
    }

    fn name(&self) -> &'static str {
        "floating-ip"
    }

    async fn reconcile(&self, name: &str, object: Option<&FloatingIp>) -> Result<()> {
        let Some(fip) = object else {
            // Gone, and gone properly: the finalizer below means the fabric had
            // already let the address go before the record could disappear.
            return Ok(());
        };

        // The guard goes on before the address is ever taken, and comes off only
        // after the fabric has let it go. Added afterwards there would be a
        // window in which a delete takes the record and leaves the allocation —
        // and the id needed to release it lives on the record.
        match finalizer_step(&fip.meta, FABRIC_RELEASE_FINALIZER) {
            FinalizerStep::Add => {
                let mut next = fip.clone();
                next.meta.add_finalizer(FABRIC_RELEASE_FINALIZER);
                self.floating
                    .update(&next, &Writer::controller(WHO))
                    .await?;
                return Ok(());
            }
            // Every guard is off, this one included. The record does not go on
            // its own: `may_delete` is the *controller's* leave to remove it,
            // and nothing else will — found live, where a floating IP whose
            // address the fabric had let go stayed on the board for good, with
            // `deletedAt` set and no finalizer left to wait for.
            FinalizerStep::Delete => {
                self.floating
                    .delete(name, fip.meta.revision, &Writer::controller(WHO))
                    .await?;
                info!(floating_ip = %name, "gone");
                return Ok(());
            }
            FinalizerStep::Wait if fip.meta.is_deleting() => {
                if !fip.meta.has_finalizer(FABRIC_RELEASE_FINALIZER) {
                    // Somebody else's guard is still on. Waiting is the whole
                    // point of theirs, and this one is already released.
                    return Ok(());
                }
                // Let the fabric go first, then the guard: the other order is
                // the leak this exists to prevent.
                if let Err(why) = self.withdraw(fip).await {
                    warn!(floating_ip = %name, error = %why, "cannot release the address yet");
                    return Ok(());
                }
                let mut next = fip.clone();
                next.meta.remove_finalizer(FABRIC_RELEASE_FINALIZER);
                self.floating
                    .update(&next, &Writer::controller(WHO))
                    .await?;
                info!(floating_ip = %name, "the fabric let the address go; the guard is off");
                return Ok(());
            }
            FinalizerStep::Wait => {}
        }

        // No `..`: every field of a floating IP is acted on below, and a new one
        // is a compile error here until somebody says how.
        let FloatingIpSpec {
            subnet: _,   // where the address comes from — used by `address`
            instance: _, // consumed at create; what is stored is `port`
            address: _,  // the address itself — allocated on the fabric below
            port: _,     // what it reaches — associated or detached below
            delivery: _, // how it reaches the guest — see `crate::public`
            announce: _, // who says where it is, when it disagrees with its network
        } = &fip.spec;

        // The address first, and always: a cell with no fabric still decides it,
        // so an operator sees what they will get before any data plane exists.
        if self.address(fip).await? {
            return Ok(());
        }
        let Some(address) = fip.spec.address.clone() else {
            return Ok(());
        };
        let subnet = self.subnets.get(&fip.spec.subnet).await?;
        let nodes = self.nodes.list_accounted().await?.objects;
        if let Some(why) = not_for_a_project(&address, (&fip.spec.subnet, subnet.as_ref()), &nodes)
        {
            // What was programmed before is taken back.
            if let Err(why) = self.withdraw(fip).await {
                warn!(floating_ip = %name, error = %why, "cannot take back the address yet");
                return Ok(());
            }
            let nothing = Some((String::new(), String::new()));
            return self
                .settle(fip, ConditionStatus::False, NOT_ALLOWED, &why, nothing)
                .await;
        }
        let Some(endpoint) = self.fabric.clone() else {
            // No fabric, no data path — but not no answer. Returning here
            // without a word left the object at `observedGeneration: 0` with no
            // conditions for ever: an "unreported" entry on the owner's
            // attention list, and a create-operation that never finished,
            // both about work that was in fact done. The address is allocated
            // — that is this controller's own half, and it is complete. What a
            // fabric would add (the programmed path) is said plainly instead
            // of implied by silence.
            // What a fabric would add differs by delivery, and the sentence
            // has to say the right one: a `Nat` address was waiting for a
            // translation path; a `Routed` one never was — it is waiting for
            // something to answer for its next hop. Saying "no translation
            // path" about a routed address sent people looking for NAT.
            let what = match fip.spec.delivery {
                velstra_cloud_model::public::Delivery::Routed => {
                    "the address is allocated; nothing on this cell's datapath answers for \
                     its next hop yet, so the guest is not configured with it until a node \
                     that does holds its port"
                }
                velstra_cloud_model::public::Delivery::Nat => {
                    "the address is allocated; this cell runs no fabric, so no translation \
                     path is programmed for it"
                }
            };
            return self
                .settle(fip, ConditionStatus::True, "Allocated", what, None)
                .await;
        };

        let mut client = match velstra_cloud_fabric::connect(&endpoint).await {
            Ok(client) => client,
            Err(e) => {
                // Unreachable is a wait, not a verdict.
                warn!(floating_ip = %name, error = %e, "cannot reach the fabric");
                return Ok(());
            }
        };

        // A routed address is a different thing on the fabric, not a variant of
        // the same one. It is **bound to the port as a second address** — the
        // guest holds it, so the datapath has to accept it as a source and
        // deliver it as a destination, which is exactly what a bound address
        // is. Nothing is allocated as a floating IP and nothing is associated:
        // there is no translation to set up.
        if fip.spec.delivery == velstra_cloud_model::public::Delivery::Routed {
            return self.bind_to_port(&mut client, fip, &address).await;
        }

        let info = match self.on_fabric(&mut client, fip, &address).await {
            Ok(info) => info,
            Err(status) => {
                warn!(floating_ip = %name, error = %status, "the fabric refused the address");
                return self
                    .settle(
                        fip,
                        ConditionStatus::False,
                        "Refused",
                        status.message(),
                        None,
                    )
                    .await;
            }
        };

        // What it should reach.
        if fip.spec.port.is_empty() {
            if !info.assoc_port.is_empty()
                && let Err(status) = client
                    .disassociate_floating_ip(pb::DisassociateFloatingIpRequest {
                        id: info.id.clone(),
                    })
                    .await
            {
                warn!(floating_ip = %name, error = %status, "the fabric refused to detach");
                return self
                    .settle(
                        fip,
                        ConditionStatus::False,
                        "Refused",
                        status.message(),
                        Some((info.id, info.assoc_fixed)),
                    )
                    .await;
            }
            return self
                .settle(
                    fip,
                    ConditionStatus::True,
                    "Held",
                    "allocated and forwarding to nothing",
                    Some((info.id, String::new())),
                )
                .await;
        }

        let Some(port) = self.ports.get(&fip.spec.port).await? else {
            return self
                .settle(
                    fip,
                    ConditionStatus::False,
                    "NoSuchPort",
                    &format!("{} does not exist", fip.spec.port),
                    Some((info.id, info.assoc_fixed)),
                )
                .await;
        };
        let (port_id, fixed) = match self.target(&mut client, &port).await {
            Ok(Ok(target)) => target,
            Ok(Err(why)) => {
                return self
                    .settle(
                        fip,
                        ConditionStatus::False,
                        "PortNotReady",
                        &why,
                        Some((info.id, info.assoc_fixed)),
                    )
                    .await;
            }
            Err(status) => {
                warn!(floating_ip = %name, error = %status, "asking the fabric for the port");
                return Ok(());
            }
        };

        if info.assoc_port == port_id && info.assoc_fixed == fixed {
            return self
                .settle(
                    fip,
                    ConditionStatus::True,
                    "Forwarding",
                    "",
                    Some((info.id, fixed)),
                )
                .await;
        }
        // An association is one-to-one, so a move goes through nothing: leaving
        // the old one in place and asking for a new one is a refusal, and the
        // address would stay pointed at the machine that was replaced.
        if !info.assoc_port.is_empty()
            && let Err(status) = client
                .disassociate_floating_ip(pb::DisassociateFloatingIpRequest {
                    id: info.id.clone(),
                })
                .await
        {
            warn!(floating_ip = %name, error = %status, "the fabric refused to detach");
            return self
                .settle(
                    fip,
                    ConditionStatus::False,
                    "Refused",
                    status.message(),
                    Some((info.id, info.assoc_fixed)),
                )
                .await;
        }
        match client
            .associate_floating_ip(pb::AssociateFloatingIpRequest {
                id: info.id.clone(),
                port_id,
                fixed_addr: fixed.clone(),
            })
            .await
        {
            Ok(_) => {
                self.settle(
                    fip,
                    ConditionStatus::True,
                    "Forwarding",
                    "",
                    Some((info.id, fixed)),
                )
                .await
            }
            Err(status) => {
                warn!(floating_ip = %name, error = %status, "the fabric refused the association");
                self.settle(
                    fip,
                    ConditionStatus::False,
                    "Refused",
                    status.message(),
                    Some((info.id, String::new())),
                )
                .await
            }
        }
    }
}

impl FloatingIpController {
    /// Record what happened, and write only when it changed — a settled object
    /// must cost nothing.
    async fn settle(
        &self,
        fip: &FloatingIp,
        status: ConditionStatus,
        reason: &str,
        message: &str,
        observed: Option<(String, String)>,
    ) -> Result<()> {
        let generation = fip.meta.generation;
        let mut next = fip.clone();
        if let Some((fabric_id, associated)) = observed {
            next.status.fabric_id = fabric_id;
            next.status.associated = associated;
        }
        let want = Condition::new(ALLOCATED, status, reason, message, generation);
        let settled = condition(&fip.status.conditions, ALLOCATED).is_some_and(|c| {
            c.status == want.status
                && c.reason == want.reason
                && c.message == want.message
                && c.observed_generation == generation
        });
        // The observed halves count as part of "settled": an association that
        // moved while the condition stayed `Forwarding` would otherwise never be
        // written down, and `status.associated` is the only place an operator
        // can see *what* it forwards to.
        if settled
            && next.status.fabric_id == fip.status.fabric_id
            && next.status.associated == fip.status.associated
        {
            return Ok(());
        }
        set_condition(&mut next.status.conditions, want);
        next.status.observed_generation = generation;
        self.say.write(fip, &next).await?;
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
    const SUBNET: &str = "projects/p1/subnets/s1";
    const FIP: &str = "projects/p1/floatingips/f1";

    struct Fixture {
        raw: Arc<dyn Store>,
        floating: TypedStore<FloatingIpSpec, FloatingIpStatus>,
        subnets: TypedStore<SubnetSpec, SubnetStatus>,
        ports: TypedStore<PortSpec, PortStatus>,
    }

    fn meta(name: &str) -> Meta {
        Meta::new(
            ResourceName::parse(name).unwrap(),
            Placement::new("eu-central", CELL),
        )
    }

    impl Fixture {
        fn new() -> Self {
            Self::over(Arc::new(MemoryStore::new()))
        }

        fn over(raw: Arc<dyn Store>) -> Self {
            Self {
                floating: TypedStore::new(raw.clone(), CELL, "floatingips"),
                subnets: TypedStore::new(raw.clone(), CELL, "subnets"),
                ports: TypedStore::new(raw.clone(), CELL, "ports"),
                raw,
            }
        }

        fn controller(&self) -> FloatingIpController {
            FloatingIpController::new(
                self.raw.clone(),
                CELL,
                self.floating.clone(),
                self.subnets.clone(),
                self.ports.clone(),
                TypedStore::new(self.raw.clone(), CELL, "load-balancers"),
                None,
            )
        }

        async fn subnet(&self, cidr: &str) {
            self.subnets
                .create(
                    &Resource::new(
                        meta(SUBNET),
                        SubnetSpec {
                            network: "projects/p1/networks/n1".into(),
                            cidr: cidr.into(),
                            gateway: "10.20.0.1".into(),
                            dns: vec![],
                            reserved: vec![],
                        },
                        SubnetStatus::default(),
                    ),
                    &velstra_cloud_model::access::Writer::controller("floating_ip"),
                )
                .await
                .unwrap();
        }

        async fn port(&self, id: &str, address: &str) {
            self.ports
                .create(
                    &Resource::new(
                        meta(&format!("projects/p1/ports/{id}")),
                        PortSpec {
                            network: "projects/p1/networks/n1".into(),
                            subnet: SUBNET.into(),
                            address: Some(address.into()),
                            ..Default::default()
                        },
                        PortStatus::default(),
                    ),
                    &velstra_cloud_model::access::Writer::controller("floating_ip"),
                )
                .await
                .unwrap();
        }

        async fn fip(&self, address: Option<&str>) -> FloatingIp {
            let f = Resource::new(
                meta(FIP),
                FloatingIpSpec {
                    instance: String::new(),
                    subnet: SUBNET.into(),
                    address: address.map(str::to_string),
                    port: String::new(),
                    delivery: Default::default(),
                    announce: None,
                },
                FloatingIpStatus::default(),
            );
            self.floating
                .create(
                    &f,
                    &velstra_cloud_model::access::Writer::controller("floating_ip"),
                )
                .await
                .unwrap();
            self.floating.get(FIP).await.unwrap().unwrap()
        }
    }

    /// The ordinary case: a floating IP with no address is given the lowest one
    /// nothing else holds, and it is written where a person can see and pin it.
    #[tokio::test]
    async fn a_floating_ip_is_given_an_address() {
        let f = Fixture::new();
        f.subnet("10.20.0.0/24").await;
        let fip = f.fip(None).await;

        assert!(f.controller().address(&fip).await.unwrap());

        let after = f.floating.get(FIP).await.unwrap().unwrap();
        assert_eq!(after.spec.address.as_deref(), Some("10.20.0.2"));
    }

    /// And it is not an address a port already holds. This is the invariant the
    /// whole design turns on, tested through the controller rather than only
    /// through the arithmetic — the controller is what actually reads the ports.
    #[tokio::test]
    async fn the_address_is_not_one_a_port_holds() {
        let f = Fixture::new();
        f.subnet("10.20.0.0/24").await;
        f.port("web", "10.20.0.2").await;
        f.port("db", "10.20.0.3").await;
        let fip = f.fip(None).await;

        f.controller().address(&fip).await.unwrap();

        let after = f.floating.get(FIP).await.unwrap().unwrap();
        assert_eq!(after.spec.address.as_deref(), Some("10.20.0.4"));
    }

    /// A cell with no fabric still answers. Silence here left the object at
    /// `observedGeneration: 0` with no conditions for ever — an "unreported"
    /// entry on the owner's attention list, and a create-operation that never
    /// finished, both about work that was done.
    #[tokio::test]
    async fn a_fabricless_cell_settles_the_address_it_allocated() {
        let f = Fixture::new();
        f.subnet("10.20.0.0/24").await;
        f.fip(None).await;

        let controller = f.controller();
        // Two passes: the first allocates the address (a spec write ends the
        // pass), the second settles the status.
        let fip = f.floating.get(FIP).await.unwrap().unwrap();
        controller.reconcile(FIP, Some(&fip)).await.unwrap();
        let fip = f.floating.get(FIP).await.unwrap().unwrap();
        controller.reconcile(FIP, Some(&fip)).await.unwrap();
        let fip = f.floating.get(FIP).await.unwrap().unwrap();
        controller.reconcile(FIP, Some(&fip)).await.unwrap();

        let after = f.floating.get(FIP).await.unwrap().unwrap();
        assert_eq!(
            after.status.observed_generation, after.meta.generation,
            "the object still reads as unreported: {:?}",
            after.status
        );
        let allocated = condition(&after.status.conditions, ALLOCATED)
            .expect("the allocation is said on the object");
        assert_eq!(allocated.status, ConditionStatus::True, "{allocated:?}");
        assert_eq!(allocated.reason, "Allocated");

        // And settled means settled: another pass writes nothing.
        let rev = after.meta.revision;
        controller.reconcile(FIP, Some(&after)).await.unwrap();
        let again = f.floating.get(FIP).await.unwrap().unwrap();
        assert_eq!(again.meta.revision, rev, "a settled object was written");
    }

    /// A second pass over an addressed floating IP writes nothing. A settled
    /// object must cost nothing, and an address that moved on every pass would
    /// not be an address.
    #[tokio::test]
    async fn an_addressed_floating_ip_is_left_alone() {
        let f = Fixture::new();
        f.subnet("10.20.0.0/24").await;
        let fip = f.fip(Some("10.20.0.99")).await;

        assert!(!f.controller().address(&fip).await.unwrap());

        let after = f.floating.get(FIP).await.unwrap().unwrap();
        assert_eq!(after.spec.address.as_deref(), Some("10.20.0.99"));
        assert_eq!(
            after.meta.revision, fip.meta.revision,
            "a settled object was written"
        );
    }

    /// A subnet that does not exist yet is a wait, said on the object in the
    /// same words a port gets.
    #[tokio::test]
    async fn a_floating_ip_with_no_subnet_says_so_in_the_ports_words() {
        let f = Fixture::new();
        let fip = f.fip(None).await;

        f.controller().address(&fip).await.unwrap();

        let after = f.floating.get(FIP).await.unwrap().unwrap();
        let said = condition(&after.status.conditions, "Ready")
            .expect("nothing was said about a floating IP that could not be given an address");
        assert_eq!(said.reason, "NoSuchSubnet");
        assert!(after.spec.address.is_none());
    }

    /// With no fabric configured, the address is still decided — an operator can
    /// see what they will get before any data plane exists — and nothing claims
    /// to be allocated on a fabric that is not there.
    #[tokio::test]
    async fn with_no_fabric_the_address_is_decided_and_nothing_claims_more() {
        let f = Fixture::new();
        f.subnet("10.20.0.0/24").await;
        f.fip(None).await;
        let c = f.controller();

        // Twice: the first pass writes the address and stops, the second finds
        // nothing left it can do without a fabric.
        for _ in 0..2 {
            let now = f.floating.get(FIP).await.unwrap().unwrap();
            c.reconcile(FIP, Some(&now)).await.unwrap();
        }

        let after = f.floating.get(FIP).await.unwrap().unwrap();
        assert_eq!(after.spec.address.as_deref(), Some("10.20.0.2"));
        assert!(
            condition(&after.status.conditions, ALLOCATED).is_none(),
            "a floating IP claimed an allocation with no fabric to hold it"
        );
        assert!(after.status.fabric_id.is_empty());
    }

    /// A port given an address while this floating IP was counting the same
    /// range. Two allocators over two collections: no compare-and-swap on
    /// either object sees the other, and without the range's watermark both
    /// were handed `.2`. With it, the floating IP writes second, loses, counts
    /// again, and takes the next one.
    #[tokio::test]
    async fn an_address_given_to_a_port_meanwhile_is_not_given_again() {
        let (held, reached, release) = crate::testing::Held::over(
            Arc::new(MemoryStore::new()),
            velstra_cloud_store::prefix_for(CELL, "load-balancers"),
        );
        let f = Fixture::over(held);
        f.subnet("10.20.0.0/24").await;
        let fip = f.fip(None).await;

        // This one counts the range and is held after its last read, before
        // it writes; meanwhile the address controller gives a new port the
        // lowest free address. Then this one writes what it counted.
        let first = f.controller();
        let (outcome, port) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::join!(first.address(&fip), async {
                reached.await.unwrap();
                let port = crate::testing::addressed_port(
                    f.raw.clone(),
                    CELL,
                    SUBNET,
                    "projects/p1/ports/web",
                )
                .await;
                release.send(()).unwrap();
                port
            })
        })
        .await
        .expect("the allocator never reached its write");
        assert_eq!(port.spec.address.as_deref(), Some("10.20.0.2"));

        if let Err(error) = &outcome {
            assert!(error.is_conflict(), "lost for the wrong reason: {error}");
            let fresh = f.floating.get(FIP).await.unwrap().unwrap();
            f.controller().address(&fresh).await.unwrap();
        }

        let after = f.floating.get(FIP).await.unwrap().unwrap();
        assert_ne!(
            after.spec.address, port.spec.address,
            "a floating IP was handed a port's address"
        );
        assert_eq!(after.spec.address.as_deref(), Some("10.20.0.3"));
        assert!(
            outcome.is_err(),
            "a write counted against a range that had moved was let through"
        );
    }
}
