//! A routed address: bound to its port as a second address.
//!
//! Fabric keeps an address for one holder and refuses to bind it a second time. Its lists
//! do not say who that holder is, and the record here can be behind: the write that names
//! the port may not have arrived. So the record counts only if it says exactly what this
//! pass would write. Otherwise the address is taken from whoever has it, and bound then.
//! Whatever a pass that was interrupted has left there, the next one puts it right.

use velstra_cloud_fabric::{Code, Connected, connect, connect_up_to_date, is_up_to_date};
use velstra_cloud_model::network::host_address;

use super::*;

/// What Fabric says of an address that nobody has.
const NOT_ALLOCATED: &str = "was not allocated in subnet";
/// And of one that somebody has already.
const ALREADY_ALLOCATED: &str = "is already allocated in subnet";
/// Not "Forwarding": nothing forwards.
const BOUND: &str = "Held By The Guest";
/// Reason and message of an address that no port has. An older controller had other words
/// for it, and did not always take the address from the last port.
const KEPT: (&str, &str) = (
    "Held",
    "allocated and bound to no port, so it is kept for later",
);

/// Whether the address may be bound to a port, as far as the record goes. One that is
/// translated has the id that Fabric gave it.
pub(super) fn may_be_bound(fip: &FloatingIp) -> bool {
    let is_routed = fip.spec.delivery == Delivery::Routed;
    is_routed || (fip.status.fabric_id.is_empty() && !fip.status.associated.is_empty())
}

/// What the record says of an address that is bound to this port.
fn on(port: &Port, address: &str) -> String {
    let name = &port.meta.name;
    format!("{name} has it besides {address}")
}

/// Whether the record says this, and says it of this very request. `at` is the address
/// that is bound then.
fn is_on_record(fip: &FloatingIp, (reason, message): (&str, &str), at: &str) -> bool {
    let said = condition(&fip.status.conditions, ALLOCATED);
    said.is_some_and(|said| {
        said.status == ConditionStatus::True
            && said.reason == reason
            && said.message == message
            && said.observed_generation == fip.meta.generation
    }) && fip.status.associated == at
}

impl FloatingIpController {
    /// Bind the address to the port that it names, and to no other.
    ///
    /// Held and pointing at nothing is a state, not a failure — it is the reason the
    /// object exists — so an address with no port settles as allocated and idle rather
    /// than being reported as broken.
    pub(super) async fn bind_to_port(
        &self,
        endpoint: &str,
        fip: &FloatingIp,
        address: &str,
    ) -> Result<()> {
        let wanted = match fip.spec.port.is_empty() {
            true => None,
            false => self.ports.get(&fip.spec.port).await?,
        };
        let own = wanted.as_ref().and_then(|p| p.spec.address.as_deref());
        let own = own.and_then(host_address).map(|own| own.to_string());
        let message = match (&wanted, &own) {
            (Some(port), Some(own)) => on(port, own),
            _ => String::new(),
        };
        let is_bound = !message.is_empty() && is_on_record(fip, (BOUND, &message), address);
        if fip.spec.port.is_empty() && is_on_record(fip, KEPT, "") {
            return Ok(());
        }

        let client = match is_bound {
            // The bind below is taken by the leader only, so it needs no write before it.
            true => connect(endpoint).await,
            false => connect_up_to_date(endpoint).await,
        };
        let mut client = match client {
            Ok(client) => client,
            Err(error) => {
                warn!(floating_ip = %fip.meta.name, %error, "cannot reach the fabric");
                return Ok(());
            }
        };
        if !is_bound {
            if let Err(error) = self.unbind(&mut client, fip).await {
                warn!(floating_ip = %fip.meta.name, %error, "cannot take the address from its port yet");
                return Ok(());
            }
        }
        let nothing = Some((String::new(), String::new()));
        if fip.spec.port.is_empty() {
            let (held, (reason, why)) = (ConditionStatus::True, KEPT);
            return self.settle(fip, held, reason, why, nothing).await;
        }
        let (port, own) = match (wanted, own) {
            (Some(port), Some(own)) => (port, own),
            (port, _) => {
                let why = match port {
                    Some(port) => format!("{} has no address of its own yet", port.meta.name),
                    None => format!("{} does not exist", fip.spec.port),
                };
                let no = ConditionStatus::False;
                return self.settle(fip, no, "NoPort", &why, nothing).await;
            }
        };
        let port_id = match self.id_on_fabric(&mut client, &port, &own).await? {
            Ok(Some(id)) => id,
            Ok(None) => {
                if let Err(error) = is_up_to_date(&mut client).await {
                    warn!(floating_ip = %fip.meta.name, %error, "cannot ask the fabric");
                    return Ok(());
                }
                let why = format!("the fabric has no port for {} yet", port.meta.name);
                let no = ConditionStatus::False;
                return self.settle(fip, no, "NoPort", &why, nothing).await;
            }
            Err(status) => {
                warn!(floating_ip = %fip.meta.name, error = %status, "the fabric would not say");
                return Ok(());
            }
        };
        let request = pb::BindPortSubnetRequest {
            port_id,
            subnet_id: fip.spec.subnet.clone(),
            ip: address.to_string(),
        };
        // Also if the record says that it is done: Fabric forgets the address with the
        // port, and a port may have been made again since then.
        match client.bind_port_subnet(request).await {
            Ok(_) => {
                let bound = Some((String::new(), address.to_string()));
                self.settle(fip, ConditionStatus::True, BOUND, &message, bound)
                    .await
            }
            Err(status) if is_bound && status.message().contains(ALREADY_ALLOCATED) => Ok(()),
            Err(status) if is_bound && status.code() != Code::InvalidArgument => {
                warn!(floating_ip = %fip.meta.name, error = %status, "the fabric would not say");
                Ok(())
            }
            Err(status) => {
                warn!(
                    floating_ip = %fip.meta.name,
                    error = %status,
                    "the fabric refused to bind the address to the port"
                );
                let no = ConditionStatus::False;
                self.settle(fip, no, "Refused", status.message(), nothing)
                    .await
            }
        }
    }

    /// Fabric's id of a port. Looked up by its network and address, which stay the same
    /// wherever it runs: the node of a port may be unknown here, or the last one.
    async fn id_on_fabric(
        &self,
        client: &mut Connected,
        port: &Port,
        own: &str,
    ) -> Result<std::result::Result<Option<String>, velstra_cloud_fabric::Status>> {
        let Some(network) = self.networks.get(&port.spec.network).await? else {
            return Ok(Ok(None));
        };
        let listed = client.list_ports(pb::ListPortsRequest {}).await;
        Ok(listed.map(|ports| {
            let mut ports = ports.into_inner().ports.into_iter();
            let is_it = |p: &pb::PortInfo| p.vni == network.spec.vni && p.ip == own;
            ports.find(is_it).map(|p| p.id)
        }))
    }

    /// Take the address from the port that has it, whichever that is. Also the one the
    /// record names, if another was asked for since then.
    pub(super) async fn unbind(
        &self,
        client: &mut Connected,
        fip: &FloatingIp,
    ) -> std::result::Result<(), String> {
        let subnet = self.subnets.get(&fip.spec.subnet).await;
        let subnet = subnet.map_err(|e| e.to_string())?;
        // Fabric keeps that one for the subnet itself, so no port has it.
        let gateway = subnet.and_then(|s| host_address(&s.spec.gateway));
        let asked = fip.spec.address.as_deref().and_then(host_address);
        let recorded = match fip.status.fabric_id.is_empty() {
            true => host_address(&fip.status.associated),
            false => None,
        };
        for address in [asked, recorded.filter(|at| Some(*at) != asked)] {
            let Some(address) = address.filter(|at| Some(*at) != gateway) else {
                continue;
            };
            if Some(address) != asked && self.is_somebody_elses(fip, address).await? {
                continue;
            }
            let request = pb::ReleaseAddressRequest {
                subnet_id: fip.spec.subnet.clone(),
                addr: address.to_string(),
            };
            match client.release_address(request).await {
                Ok(_) => {
                    info!(floating_ip = %fip.meta.name, %address, "taken from its port");
                }
                // A member that does not lead refuses with the same code and other words.
                Err(e) if e.message().contains(NOT_ALLOCATED) => {}
                Err(e) => return Err(e.message().to_string()),
            }
        }
        Ok(())
    }

    /// Whether an address this one has given up is on the fabric for another by now.
    async fn is_somebody_elses(
        &self,
        fip: &FloatingIp,
        address: std::net::IpAddr,
    ) -> std::result::Result<bool, String> {
        let all = self.floating.list_accounted().await;
        let all = all.map_err(|e| e.to_string())?.objects;
        Ok(all.iter().any(|other| {
            let at = other.spec.address.as_deref().and_then(host_address);
            other.meta.name != fip.meta.name
                && other.spec.subnet == fip.spec.subnet
                && at == Some(address)
                && !(other.status.fabric_id.is_empty() && other.status.associated.is_empty())
        }))
    }
}
