//! What each port on this node is allowed, decided port by port.
//!
//! The firewall is one table that is replaced whole. It is not worked out
//! whole: one port nobody can read, in one project, is no reason for the other
//! tenants on the machine to wait.
//!
//! So every port is judged on its own, and there are three answers:
//!
//! * it can be told what it is allowed, and that is written;
//! * it cannot, and this node has put something in force for it before, which
//!   is **held**: the same is written again. See [`crate::localnet::Recorded`];
//! * it cannot, and it has nothing: it is **closed**. A guest that has not
//!   started yet does not start; see [`Agent::may_wire`].
//!
//! A tap whose port the cell does not have is closed as well, unless a guest of
//! this node names the port. Then it may be on its way here, and is held.
//!
//! Never "no rules", which is what a port has that needs none.

use std::collections::{BTreeMap, BTreeSet};

use velstra_cloud_model::{
    members::Members,
    meta::ResourceName,
    network::{format_mac, host_address, parse_mac, self_made},
    public::Delivery,
    resources::{FloatingIp, Port, PortSpec},
    security::{
        Allowed, Remote, ResolvedRule, SecurityGroup, SecurityGroupSpec, effective_rules_with,
    },
    unread::{Told, Unread},
};

use super::{Agent, known::Reading, reading::CellView, taps_of};
use crate::{host::ProgrammedPort, nftfilter::Guarded};

/// The security groups of one pass and who is in them, worked out once.
#[derive(Clone, Debug, Default)]
pub(super) struct Rulebook {
    groups: BTreeMap<String, SecurityGroupSpec>,
    /// As the groups say it, where they do.
    told: BTreeMap<String, Vec<String>>,
    /// As the ports this node sees say it.
    counted: Members,
    /// Groups that exist and were never read.
    unread: BTreeSet<String>,
    known: bool,
}

impl Rulebook {
    /// Membership comes from the group where the group has it, and is worked
    /// out from the ports only where it does not.
    ///
    /// Which source answers is not a detail. Reading the store directly, a
    /// node sees every port in the cell and can work it out; reading the
    /// API, it sees only its own — so working it out there yields *fewer*
    /// members, and a rule naming a group whose members live on other
    /// machines quietly expands to nothing. The API computes this centrally
    /// and puts it on the group for exactly that reason. An empty
    /// `status.members` is not evidence of an empty group, so it falls
    /// through to counting rather than being taken as an answer.
    pub fn new(
        groups: &Reading<SecurityGroup>,
        ports: &BTreeMap<String, Port>,
        unread_ports: &BTreeMap<String, Unread>,
    ) -> Self {
        let mut counted = Members::default();
        for (name, port) in ports {
            if let Some(address) = port.spec.address.as_deref() {
                counted.add(
                    name,
                    address,
                    port.spec.mac.as_deref(),
                    port.spec.security_groups.iter().map(String::as_str),
                );
            }
        }
        for port in unread_ports.values() {
            counted.add_unread(port);
        }
        let told = groups
            .objects
            .iter()
            .filter(|(_, group)| !group.status.members.is_empty())
            .map(|(name, group)| (name.clone(), group.status.members.clone()));
        Self {
            told: told.collect(),
            counted,
            groups: groups
                .objects
                .iter()
                .map(|(name, g)| (name.clone(), g.spec.clone()))
                .collect(),
            unread: groups.unseen.keys().cloned().collect(),
            known: groups.is_known(),
        }
    }

    /// Who is in this group, or `None` when nobody can tell all of them.
    fn members(&self, group: &str) -> Option<&[String]> {
        match self.told.get(group) {
            Some(told) => Some(told),
            None => self.counted.of(group),
        }
    }

    /// Whether there is anything to go by at all.
    pub fn is_known(&self) -> bool {
        self.known
    }

    /// What this port's security groups currently come to, or why that cannot
    /// be said.
    ///
    /// Recomputed from the objects rather than remembered, because it depends on
    /// which ports hold which addresses right now: a guest joining a group
    /// changes what its neighbours are allowed without any of their objects
    /// being touched. Pure, so the same question asked twice in one pass gives
    /// the same answer, which is what makes comparing it with the datapath's
    /// observation meaningful.
    ///
    /// An error is not "no rules". No rules is what a port has that names no
    /// group or whose groups allow nothing, and it is programmed as that.
    pub fn rules_for(&self, spec: &PortSpec) -> Result<Vec<ResolvedRule>, String> {
        self.allowed_for(spec).map(|allowed| allowed.rules)
    }

    /// The same, with the directions those rules are the whole of — for whoever
    /// decides what happens to everything else.
    pub fn allowed_for(&self, spec: &PortSpec) -> Result<Allowed, String> {
        if spec.security_groups.is_empty() {
            return Ok(Allowed::default());
        }
        if !self.known {
            return Err("this cell's security groups cannot be read".to_string());
        }
        if let Some(group) = self.unread_group(spec) {
            return Err(format!(
                "the security group {group} cannot be read, or not who is in it"
            ));
        }
        let members =
            |group: &str| -> Vec<String> { self.members(group).unwrap_or_default().to_vec() };
        let effective = effective_rules_with(spec, &self.groups, &members);
        if !effective.unknown_groups.is_empty() {
            tracing::warn!(
                "port names security groups that do not exist: {}",
                effective.unknown_groups.join(", ")
            );
        }
        Ok(Allowed {
            rules: effective.rules,
            restricted: effective.restricted,
        })
    }

    /// The first group this port's rules depend on that nobody can tell enough
    /// about: one it is in and that was never read, or one a rule admits and
    /// whose members are not all known.
    fn unread_group<'a>(&'a self, spec: &'a PortSpec) -> Option<&'a str> {
        let named = spec.security_groups.iter().map(String::as_str);
        let admitted = spec
            .security_groups
            .iter()
            .filter_map(|name| self.groups.get(name))
            .flat_map(|group| &group.rules)
            .filter_map(|rule| match &rule.remote {
                Remote::Group(group) => Some(group.as_str()),
                Remote::Cidr(_) => None,
            });
        named
            .filter(|name| self.unread.contains(*name))
            .chain(
                admitted.filter(|name| self.unread.contains(*name) || self.members(name).is_none()),
            )
            .next()
    }
}

/// Why a port keeps what it had although this node can read all there is.
const NOT_LISTED: &str = "a guest here names it, and there is no such port";

/// A port whose rules nobody can tell, so that no table can be written at all.
#[derive(Debug)]
pub(super) struct Unjudged {
    port: String,
    why: String,
}

impl Unjudged {
    /// What another port is told that has to wait for this one. Its project reads it,
    /// so this one is named only to its own; the log of this node names it always.
    fn told_to(&self, port: &str) -> String {
        let is_beside = match (ResourceName::parse(&self.port), ResourceName::parse(port)) {
            (Ok(this), Ok(other)) => this.is_beside(&other),
            _ => false,
        };
        if is_beside {
            return self.to_string();
        }
        "this machine cannot say at the moment what every port on it is allowed".to_string()
    }
}

impl std::fmt::Display for Unjudged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.port, self.why)
    }
}

/// Every wire on this machine and what may cross it.
#[derive(Debug, Default)]
pub(super) struct Judged {
    /// As it is to be written, the held and the closed ones included.
    pub guarded: Vec<Guarded>,
    /// The ones that keep what they had.
    pub held: Vec<Guarded>,
    /// Every port that could not be judged, and why.
    pub why: BTreeMap<String, String>,
}

/// Public addresses nobody could read as a whole, taken as far as they go.
///
/// One that still says whose it is and what it is counts like any other: its
/// port is guarded for it. One that does not leaves in doubt what its port
/// holds; see [`doubted_address`].
pub(super) fn made_out(unread: &Unread) -> Option<FloatingIp> {
    let (Told::Is(port), Told::Is(address)) =
        (unread.text("spec/port"), unread.text("spec/address"))
    else {
        return None;
    };
    // Of another project, it binds nothing here.
    if !unread.is_beside(port) {
        return None;
    }
    let delivery = match unread.text("spec/delivery") {
        Told::Is("Routed") => Delivery::Routed,
        Told::Is("Nat") => Delivery::Nat,
        _ => return None,
    };
    let mut fip = FloatingIp::new(
        velstra_cloud_model::meta::Meta::new(
            ResourceName::parse(&unread.name).ok()?,
            velstra_cloud_model::meta::Placement::new("", ""),
        ),
        Default::default(),
        Default::default(),
    );
    fip.spec.port = port.to_string();
    fip.spec.address = Some(address.to_string());
    fip.spec.delivery = delivery;
    Some(fip)
}

/// A public address this port may hold, that nobody can say enough about.
pub(super) fn doubted_address<'a>(
    unread: impl IntoIterator<Item = &'a Unread>,
    port: &str,
) -> Option<&'a str> {
    unread
        .into_iter()
        .filter(|fip| match fip.text("spec/port") {
            Told::Is(of) => of == port && fip.is_beside(port),
            Told::Nothing => false,
            Told::Unknown => fip.is_beside(port),
        })
        // An address that is not there, or that is translated at the edge, is
        // none the guest holds.
        .find(|fip| {
            fip.text("spec/address") != Told::Nothing
                && fip.text("spec/delivery") != Told::Is("Nat")
                && made_out(fip).is_none()
        })
        .map(|fip| fip.name.as_str())
}

/// What the guest actually holds. The firewall matches on the address rather
/// than the wire — see `crate::nftfilter` — because a tap enslaved to a bridge
/// is not what the forward hook sees. One tenant address per port, which is what
/// the model gives it (a dual-stack guest gets a second port), plus every routed
/// public address bound to it: the guest holds those too, so the anti-spoof
/// table has to let it claim them and the filter has to judge traffic to them.
/// And on IPv6 the one the guest makes for itself, which is the one it uses where
/// nothing told it the other.
///
/// Each is one address and written the one way this platform writes them. A text
/// that is none is left out, and a port left with none has nothing it may claim.
fn held_addresses(name: &str, port: &Port, floating: &[FloatingIp]) -> Vec<String> {
    let given = port.spec.address.as_deref().and_then(host_address);
    let mac = port.spec.mac.as_deref().and_then(parse_mac);
    let made = given
        .zip(mac)
        .and_then(|(given, mac)| self_made(given, &mac));
    let mut addresses: Vec<String> = given
        .into_iter()
        .chain(made.filter(|made| Some(*made) != given))
        .map(|a| a.to_string())
        .collect();
    for fip in floating {
        if fip.spec.delivery == Delivery::Routed
            && fip.spec.port == name
            && let Some(a) = fip.spec.address.as_deref().and_then(host_address)
            && !addresses.contains(&a.to_string())
        {
            addresses.push(a.to_string());
        }
    }
    addresses
}

/// A port on this node as the firewall is to have it, `None` when the cell has
/// no such port any more, or why it cannot be said.
///
/// One that is not this node's, and of no guest that is or may be, counts as gone.
/// What this node is told of it may leave out which groups it is in.
fn judge(cell: &CellView, node: &str, name: &str, tap: &str) -> Result<Option<Guarded>, String> {
    if cell.unread_ports.contains_key(name) {
        return Err("it cannot be read".to_string());
    }
    let Some(port) = cell.ports.get(name).or(cell.arriving_ports.get(name)) else {
        return Ok(None);
    };
    let is_of = |of: &Option<String>| of.as_deref() == Some(node);
    let is_here = is_of(&port.spec.node) || is_of(&port.status.node);
    if !is_here && !cell.is_named_by_a_guest(name) && !cell.may_be_in_use(name) {
        return Ok(None);
    }
    // Every port is on one. This one was told in short, and without its groups.
    if port.spec.network.is_empty() {
        return Err("it does not say which network it is on".to_string());
    }
    if !cell.knows_floating() {
        return Err("this cell's public addresses cannot be read".to_string());
    }
    if let Some(address) = cell.doubted_address_of(name) {
        return Err(format!(
            "{address} may be its public address and cannot be read"
        ));
    }
    if let Some(unread) = [&port.spec.network, &port.spec.subnet]
        .into_iter()
        .find(|segment| cell.unread_segments.contains(*segment))
    {
        return Err(format!("it is on {unread}, which cannot be read"));
    }
    let network = cell.networks.get(&port.spec.network);
    let foreign = network.is_some_and(|n| !n.host_bridge.is_empty());
    Ok(Some(Guarded {
        foreign,
        range: cell
            .subnets
            .get(&port.spec.subnet)
            .filter(|_| !foreign)
            .and_then(|subnet| crate::localnet::choosing_in(&subnet.spec.cidr)),
        port: name.to_string(),
        tap: tap.to_string(),
        addresses: held_addresses(name, port, &cell.floating_for_ports()),
        // What is not one binds nothing. No guest is started with it, and one
        // that is running keeps being held to its addresses.
        mac: port
            .spec
            .mac
            .as_deref()
            .and_then(parse_mac)
            .map(|mac| format_mac(&mac)),
        allowed: cell.rules.allowed_for(&port.spec)?,
        closed: false,
    }))
}

/// The MAC a hypervisor is given for this port, written the one way this
/// platform writes them. Nothing for a text that is anything else.
pub(super) fn mac_of(name: &str, port: &Port) -> Result<Option<String>, String> {
    let Some(text) = port.spec.mac.as_deref() else {
        return Ok(None);
    };
    match parse_mac(text) {
        Some(mac) => Ok(Some(format_mac(&mac))),
        None => Err(format!("the MAC address of {name} is not one")),
    }
}

/// An address without the length of its prefix.
fn bare(address: &str) -> &str {
    address.split('/').next().unwrap_or(address)
}

/// What is held, without the addresses that are somebody else's by now. A port
/// left with none has nothing that could be matched on, and is closed.
fn still_its_own(held: Guarded, taken: &BTreeSet<&str>) -> Guarded {
    let addresses: Vec<String> = held
        .addresses
        .iter()
        .filter(|a| !taken.contains(bare(a)))
        .cloned()
        .collect();
    if addresses.is_empty() && !held.addresses.is_empty() {
        return Guarded::closed(&held.port, &held.tap);
    }
    Guarded { addresses, ..held }
}

impl Agent {
    /// Every port on this node, its wire, and what it is allowed.
    ///
    /// One place, so the firewall and the datapath cannot disagree about which
    /// rules are in force. A port with no tap yet is left out rather than
    /// guarded on a name nothing carries.
    ///
    /// An error only where nothing can be held because nobody knows what is
    /// there: a table this agent finds and no agent has recorded, which is what
    /// a node has on its first pass after an upgrade. It is then left as it is
    /// until every port can be judged once.
    pub(super) fn guarded(
        &self,
        cell: &CellView,
        taps: &BTreeMap<String, String>,
    ) -> Result<Judged, Unjudged> {
        let recorded = self.localnet.as_ref().and_then(|l| l.recorded());
        let mut judged = Judged::default();
        for (name, tap) in taps {
            // It has what it had, and nobody else waits for it.
            if let Some(port) = cell.ports.get(name).or(cell.arriving_ports.get(name))
                && let Err(why) = cell.is_out_of_place(name, port)
            {
                let before = recorded.as_ref().and_then(|r| r.guarded(name));
                judged.held.push(match before {
                    Some(before) => Guarded {
                        tap: tap.clone(),
                        ..before.clone()
                    },
                    None => Guarded::closed(name, tap),
                });
                judged.why.insert(name.clone(), why);
                continue;
            }
            match judge(cell, &self.config.node, name, tap) {
                Ok(Some(guarded)) => judged.guarded.push(guarded),
                Ok(None) => {
                    let before = recorded.as_ref().and_then(|r| r.guarded(name));
                    match before.filter(|_| cell.is_named_by_a_guest(name)) {
                        Some(before) => {
                            judged.held.push(Guarded {
                                tap: tap.clone(),
                                ..before.clone()
                            });
                            judged.why.insert(name.clone(), NOT_LISTED.to_string());
                        }
                        None => judged.guarded.push(Guarded::closed(name, tap)),
                    }
                }
                Err(why) => {
                    let Some(recorded) = &recorded else {
                        let port = name.clone();
                        return Err(Unjudged { port, why });
                    };
                    judged.held.push(match recorded.guarded(name) {
                        Some(before) => Guarded {
                            tap: tap.clone(),
                            ..before.clone()
                        },
                        None => Guarded::closed(name, tap),
                    });
                    judged.why.insert(name.clone(), why);
                }
            }
        }
        let taken: BTreeSet<&str> = judged
            .guarded
            .iter()
            .flat_map(|g| g.addresses.iter().map(|a| bare(a)))
            .collect();
        let held: Vec<Guarded> = judged
            .held
            .into_iter()
            .map(|held| still_its_own(held, &taken))
            .collect();
        judged.guarded.extend(held.iter().cloned());
        judged.held = held;
        Ok(judged)
    }

    /// Whether a wire may be made for this port now, or what stands in the way.
    ///
    /// Only where this node is its guests' first hop. There a wire is made and
    /// the firewall is written after it, so a wire for a port that cannot be
    /// judged would be one that leads nowhere until it can; the guest waits
    /// instead, and says for what.
    pub(super) fn may_wire(
        &self,
        cell: &CellView,
        taps: &BTreeMap<String, String>,
        port: &str,
    ) -> Result<(), String> {
        if let Some(asked) = cell.ports.get(port).or(cell.arriving_ports.get(port)) {
            cell.is_out_of_place(port, asked)?;
        }
        if self.localnet.is_none() {
            return Ok(());
        }
        // The rest of the table has to be one that can be written, too.
        self.guarded(cell, taps)
            .map_err(|unjudged| unjudged.told_to(port))
            .and_then(|_| judge(cell, &self.config.node, port, "").map(|_| ()))
            .map_err(|why| {
                format!(
                    "{port} gets no wire yet, because nothing could be put in front of it: {why}"
                )
            })
    }

    /// What a port is to be programmed with, if the datapath can hold it.
    pub(super) fn rules_to_program(
        &self,
        cell: &CellView,
        name: &str,
        spec: &PortSpec,
    ) -> Result<Vec<ResolvedRule>, String> {
        let allowed = cell.rules.allowed_for(spec)?;
        self.can_hold(name, &allowed)?;
        Ok(allowed.rules)
    }

    /// Whether the datapath can put this into force at all. Asked where the
    /// rules of a port come to nothing.
    fn can_hold(&self, name: &str, allowed: &Allowed) -> Result<(), String> {
        if allowed.restricted.is_empty() || !allowed.rules.is_empty() {
            return Ok(());
        }
        self.datapath.can_close(name).map_err(|e| e.to_string())
    }

    /// Whether the datapath holds what this port is allowed.
    ///
    /// Asked of the datapath rather than compared here: the fabric holds the
    /// rules in its own shape and a comparison in this one can never come out
    /// equal. Rules that cannot be worked out are not rules it disagrees with:
    /// what it has stays.
    pub(super) fn in_force(
        &self,
        cell: &CellView,
        name: &str,
        have: &ProgrammedPort,
        spec: &PortSpec,
    ) -> bool {
        cell.rules.allowed_for(spec).map_or(true, |allowed| {
            self.can_hold(name, &allowed).is_ok()
                && self.datapath.agrees(name, have, &allowed.rules)
        })
    }

    /// Make the far end of a wire that was just programmed, and answer whether
    /// what may cross it is in force.
    ///
    /// In the same list of actions as the start of its guest. Waiting for the
    /// next pass means waiting past the whole of a stock image's cloud-init.
    pub(super) async fn far_end(&self, cell: &CellView, port: &str) -> Result<(), String> {
        if self.localnet.is_none() {
            return self.host_is_guarded();
        }
        let now = self.datapath.observe().await.map_err(|e| e.to_string())?;
        let taps = taps_of(&now);
        self.ensure_first_hop(cell, &taps).await;
        self.filtered(cell, port, &taps)
    }

    /// Whether every one of these ports has its rules in force, or why not.
    ///
    /// Asked before a guest starts, which waits for them however long that
    /// takes.
    pub(super) fn all_filtered(
        &self,
        cell: &CellView,
        ports: &[String],
        taps: &BTreeMap<String, String>,
    ) -> Result<(), String> {
        ports
            .iter()
            .try_for_each(|port| self.filtered(cell, port, taps))
    }

    fn filtered(
        &self,
        cell: &CellView,
        name: &str,
        taps: &BTreeMap<String, String>,
    ) -> Result<(), String> {
        self.host_is_guarded()?;
        let Some(localnet) = &self.localnet else {
            return Ok(());
        };
        let Some(tap) = taps.get(name) else {
            return Err(format!("{name} is not programmed on this node"));
        };
        judge(cell, &self.config.node, name, tap)
            .and_then(|judged| judged.ok_or_else(|| "it is not in the store yet".to_string()))
            .and_then(|guarded| match localnet.filters_same_segment() {
                false if guarded.is_restricted() => Err(
                    "nf_conntrack_bridge is not loaded, and without it nothing between two \
                     guests on one segment can be judged"
                        .to_string(),
                ),
                _ => localnet.enforces(&guarded),
            })
            .map_err(|why| format!("the rules of {name} are not in force: {why}"))
    }
}
