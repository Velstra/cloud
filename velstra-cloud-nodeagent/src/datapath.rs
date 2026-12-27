//! A datapath that gives a guest a wire.
//!
//! Until this existed the only [`Datapath`] was the fake, and the consequence
//! was sharper than it sounds: both VMM backends name a port's tap device on
//! their command line (`-netdev tap,ifname=…,script=no`, `--net tap=…`) and both
//! require it to **already exist**. So an instance with a port could not start
//! at all, and every guest this platform had ever run was one with no NIC.
//!
//! ## What it does and does not do
//!
//! It creates the tap, brings it up, labels it with the port it carries, and
//! reports it. It enforces **nothing** — no VNI, no security groups, no ceiling.
//! That is not a gap left quietly: a port that asks for rules or a rate limit is
//! **refused** here rather than programmed and silently unfiltered, because a
//! port reporting `programmed: true` while its security groups apply to nothing
//! is the worst shape this platform can take. The enforcement half lives in the
//! Velstra fabric and arrives through this same trait.
//!
//! ## Where the port ↔ tap mapping lives
//!
//! [`Datapath::observe`] is keyed by port name, and a tap name cannot be turned
//! back into one. The obvious fix — remember it in this process — is the one
//! thing [`crate::host`] rules out: nothing in this crate remembers what it did,
//! because that is the recovery model and not an optimisation.
//!
//! So the kernel remembers instead. `ip link set <tap> alias <port>` puts the
//! port's resource name where `ip link show` reads it back, and it survives this
//! process, its crash, and its replacement by a different build. The machine
//! stays the only source of truth about the machine, and a restarted agent adopts
//! the taps it made last time instead of orphaning them.
//!
//! ## The name has to be the same on every node, and that is not a preference
//!
//! A live migration carries the guest's *configuration* to the destination, and
//! for both VMMs that configuration names the tap. The destination does not
//! substitute one of its own: it opens the device the source's command line
//! names. So a port whose tap is `vtweb1a2b` here must be `vtweb1a2b` there, or
//! the guest cannot be moved.
//!
//! Deriving the name from the port rather than allocating one is what makes that
//! true for free — every node computes the same name from the same port, with
//! nothing to agree on and nothing to distribute. The one way to break it is to
//! give two nodes different prefixes, which is why `--tap-prefix` says so.
//!
//! Measured, not assumed. Two Cloud Hypervisor VMMs on one machine, each in its
//! own network namespace with its own `vtnic0`, migrate a running guest between
//! them successfully. The same two VMMs sharing one machine's single `vtnic0`
//! fail — the destination cannot open a device the source still holds, and the
//! receiver aborts with "Failed to receive migratable component snapshot". Which
//! is also why a migration cannot be exercised end to end on one host once the
//! guest has a NIC: the two "nodes" are one machine, and there is one device.
//!
//! Everything here goes through `ip` rather than `/sys/class/net`, and that is
//! deliberate: sysfs shows the network namespace it was *mounted* in, not the one
//! this process is in. An agent in its own namespace — which is how the whole
//! thing can be exercised without root — would read the host's interfaces out of
//! sysfs and conclude that a tap it had just made did not exist.
//!
//! ## Privilege
//!
//! Creating a tap needs `CAP_NET_ADMIN`. There are two ways to have it, and both
//! are supported on purpose:
//!
//! * the agent holds the capability, and creates taps itself; or
//! * something else creates and labels them for their ports — a host
//!   provisioning step, an operator, a `systemd` service — and the agent finds
//!   them.
//!
//! The second is what lets a node agent run unprivileged, which is worth having:
//! the process reachable from the network is the last one to hand
//! `CAP_NET_ADMIN` to. An existing tap is adopted only when its alias already
//! names the port; an unlabelled tap could be another port's in-progress
//! creation. Bringing it up or attaching it to a bridge still requires the
//! appropriate network privilege.
//!
//! A tap must also be openable by whoever runs the VMM, which is what `ip tuntap
//! add … user <uid>` arranges for the taps this creates.

use std::collections::{BTreeMap, BTreeSet};

use async_trait::async_trait;
use velstra_cloud_model::{
    resources::{NetworkSpec, PortSpec},
    security::ResolvedRule,
};

use crate::host::{Datapath, HostError, ProgrammedPort, Result};

/// The longest an interface name may be: `IFNAMSIZ` is 16, less the terminator.
pub(crate) const IFNAMSIZ: usize = 15;

/// How much of an interface name is the digest of what it is for.
const DIGEST: usize = 4;

/// The interface of an object, from its name: what a person recognises, and enough of a
/// digest that two objects do not share one.
pub(crate) fn interface_for(prefix: &str, object: &str) -> String {
    let leaf = object.rsplit('/').next().unwrap_or(object);
    let digest = <sha2::Sha256 as sha2::Digest>::digest(object.as_bytes());
    let tail = format!("{:02x}{:02x}", digest[0], digest[1]);
    let room = IFNAMSIZ.saturating_sub(prefix.len() + DIGEST);
    let head: String = leaf
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(room)
        .collect();
    format!("{prefix}{head}{tail}")
}

/// Whether [`interface_for`] could have made this name.
pub(crate) fn is_an_interface_of(prefix: &str, name: &str) -> bool {
    let Some(rest) = name.strip_prefix(prefix) else {
        return false;
    };
    let is_plain = rest.bytes().all(|b| b.is_ascii_alphanumeric());
    let Some(head) = rest.len().checked_sub(DIGEST).filter(|_| is_plain) else {
        return false;
    };
    let is_hex = |b: u8| b.is_ascii_digit() || (b'a'..=b'f').contains(&b);
    rest.as_bytes()[head..].iter().copied().all(is_hex)
}

pub struct TapDatapath {
    /// Prefix for the tap names this node makes, and the marker by which it
    /// recognises its own. Short, because the whole name has to fit in fifteen
    /// characters along with something that identifies the port.
    prefix: String,
    /// The uid a created tap is owned by, so an unprivileged VMM can open it.
    /// `None` leaves it to this process's own uid, which is what a root agent
    /// running root guests wants.
    owner: Option<u32>,
    /// The program that talks to the kernel. Only ever `ip`, except in the test
    /// that asks what happens when it cannot be run at all — which is the
    /// difference between "no ports" and "no answer", and the agent acts very
    /// differently on the two.
    ip: String,
    /// Whether somebody else on this node puts the port's rules in force.
    ///
    /// A bare tap enforces nothing, so a port carrying rules is refused rather
    /// than silently unfiltered — that refusal is the honest half of this
    /// datapath and it stays. But a node that is the *first hop* for its
    /// guests writes an nftables chain per port
    /// ([`crate::nftfilter`]), and on such a node the rules are enforced;
    /// refusing them there would refuse a firewall that works.
    ///
    /// Set by whoever builds the agent, because that is the party that knows
    /// which of the two this node is.
    filtered_elsewhere: bool,
    /// Whether a tap is left down, for somebody else to set it up.
    left_down: bool,
}

impl TapDatapath {
    pub fn new(prefix: &str, owner: Option<u32>) -> Self {
        Self {
            prefix: prefix.to_string(),
            owner,
            ip: "ip".to_string(),
            filtered_elsewhere: false,
            left_down: false,
        }
    }

    /// Leave taps down. Whoever filters them sets them up with [`Self::set_up`]
    /// once they are filtered.
    pub(crate) fn left_down(mut self) -> Self {
        self.left_down = true;
        self
    }

    pub(crate) async fn is_there(&self, port: &str) -> bool {
        self.present(&self.tap_for(port)).await
    }

    pub(crate) async fn set_up(&self, tap: &str) -> Result<()> {
        self.ip(&["link", "set", "dev", tap, "up"]).await
    }

    /// The interfaces of this machine that nobody has set up, or that somebody
    /// has taken down.
    pub(crate) async fn down(&self) -> Result<BTreeSet<String>> {
        let output = self
            .run(&["-o", "link", "show"])
            .await
            .map_err(|e| HostError::failed(format!("running `ip -o link show`: {e}")))?;
        if !output.status.success() {
            return Err(HostError::failed(format!(
                "`ip -o link show` failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }
        Ok(String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter(|line| !is_up(line))
            .filter_map(|line| parse_link(line).map(|(name, _)| name))
            .collect())
    }

    /// Say that this node puts security-group rules in force some other way.
    ///
    /// True on a node that is the first hop for its guests: it holds the
    /// gateway, so it also holds the `forward` chain where a per-port firewall
    /// belongs. See [`filtered_elsewhere`](Self::filtered_elsewhere).
    pub fn filtered_elsewhere(mut self) -> Self {
        self.filtered_elsewhere = true;
        self
    }

    /// The tap device carrying `port`.
    ///
    /// Derived from the name rather than allocated, so it needs nothing written
    /// down: the same port is the same device on every pass. The leaf is what
    /// identifies a port to a person reading `ip link`, and the digest is what
    /// stops two ports whose names differ only past the fifteenth character from
    /// sharing a wire — which, between two tenants, is the whole ballgame.
    pub fn tap_for(&self, port: &str) -> String {
        interface_for(&self.prefix, port)
    }

    async fn run(&self, args: &[&str]) -> std::io::Result<std::process::Output> {
        tokio::process::Command::new(&self.ip)
            .args(args)
            .output()
            .await
    }

    /// Change the machine, and say what it refused in a sentence somebody can
    /// act on.
    async fn ip(&self, args: &[&str]) -> Result<()> {
        let output = self
            .run(args)
            .await
            .map_err(|e| HostError::failed(format!("running `ip {}`: {e}", args.join(" "))))?;
        if output.status.success() {
            return Ok(());
        }
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        // Named, because the bare message is not enough to act on: "operation
        // not permitted" from `ip tuntap` means one specific missing capability,
        // and whoever reads this on a Port should not have to know which.
        let hint = if stderr.contains("not permitted") {
            " — this needs CAP_NET_ADMIN. Give the agent that capability, or provision and label \
             the tap for this port outside it."
        } else {
            ""
        };
        Err(HostError::failed(format!(
            "`ip {}` failed: {stderr}{hint}",
            args.join(" ")
        )))
    }

    /// Whether an interface is there. A question, not a change, so a refusal is
    /// an answer of `false` rather than an error.
    async fn present(&self, tap: &str) -> bool {
        self.run(&["-o", "link", "show", "dev", tap])
            .await
            .map(|o| o.status.success())
            .unwrap_or(false)
    }
}

/// The tap name and the port it says it carries, from one line of `ip -o link
/// show`.
///
/// `-o` folds the whole entry onto one line, separating what would have been
/// continuations with a backslash, so the alias is on it:
///
/// ```text
/// 3: vtweb1a2b: <BROADCAST,MULTICAST,UP> mtu 1500 …\    link/ether …\    alias projects/p1/ports/web
/// ```
fn parse_link(line: &str) -> Option<(String, Option<String>)> {
    let (_index, rest) = line.split_once(':')?;
    let rest = rest.trim_start();
    let (name, rest) = rest.split_once(':')?;
    // `eth0@if12` for one end of a veth, and the part after the `@` is not the
    // interface's name.
    let name = name.split('@').next()?.trim().to_string();
    let alias = rest
        .split('\\')
        .map(str::trim)
        .find_map(|part| part.strip_prefix("alias "))
        .map(|a| a.trim().to_string())
        .filter(|a| !a.is_empty());
    Some((name, alias))
}

/// Whether an interface is set up, from the same line. Not whether it has a
/// carrier: a tap has none before a guest opens it.
fn is_up(line: &str) -> bool {
    line.split_once('<')
        .and_then(|(_, rest)| rest.split_once('>'))
        .is_some_and(|(flags, _)| flags.split(',').any(|flag| flag == "UP"))
}

fn link_alias(tap: &str, output: &str) -> Result<Option<String>> {
    let (name, alias) = parse_link(output).ok_or_else(|| {
        HostError::failed(format!("cannot identify the existing interface {tap}"))
    })?;
    if name != tap {
        return Err(HostError::failed(format!(
            "expected interface {tap}, but found {name}"
        )));
    }
    Ok(alias)
}

#[async_trait]
impl Datapath for TapDatapath {
    /// A wire and nothing else. Whether this node *also* holds the segments'
    /// gateways is the agent's business, not this type's — see
    /// [`crate::agent::Agent`], which reports `local-network` when it does.
    fn datapath_name(&self) -> &'static str {
        "tap"
    }

    /// Each subnet is a bridge of its own, by its name.
    fn goes_by_number(&self) -> bool {
        false
    }

    /// The ports this machine is carrying, read from the kernel.
    ///
    /// The rules come back empty because none are in force, and that is the
    /// truthful answer rather than an omission: the agent compares what it wants
    /// with what is here, so claiming rules would be the way to make it stop
    /// asking for them.
    /// Whether this port is up to date.
    ///
    /// The default compares what was observed with what is wanted, and this
    /// datapath cannot observe rules: a tap carries no filter, so
    /// [`Self::observe`] reports none. Once the node puts them in force
    /// elsewhere — an nftables chain per port, written by
    /// [`crate::localnet`] — that comparison is a permanent disagreement: an
    /// empty list against a non-empty one, on every pass, for ever.
    ///
    /// It is not a cosmetic disagreement. `reconcile_instance` treats a port
    /// that does not agree as one that is not programmed, so the guest behind
    /// it never becomes ready to run. A guest with a security group would sit
    /// at `Stopped` and the platform would say `HostActions: Done` — which is
    /// exactly what it did until this existed.
    ///
    /// The honest answer is that this datapath has nothing to disagree about:
    /// it does not hold the rules. Whoever does recomputes them whole from the
    /// current objects on every pass, before any guest is acted on, so "the
    /// rules in force are the current ones" is true by construction rather
    /// than by comparison. Where nothing holds them, a port carrying rules is
    /// refused in `program` and never reaches this question.
    /// A plain tap filters nothing, and the first hop in front of it leaves a
    /// port without rules alone.
    fn denies_by_default(&self) -> bool {
        false
    }

    fn can_close(&self, port: &str) -> Result<()> {
        if self.filtered_elsewhere {
            return Ok(());
        }
        Err(HostError::failed(format!(
            "{port} has security-group rules that currently let nobody through, and this datapath \
             enforces none. Point the node at the fabric, or take the groups off the port."
        )))
    }

    fn agrees(
        &self,
        port: &str,
        have: &ProgrammedPort,
        want: &[velstra_cloud_model::security::ResolvedRule],
    ) -> bool {
        if self.filtered_elsewhere {
            return true;
        }
        let _ = port;
        have.rules == want
    }

    async fn observe(&self) -> Result<BTreeMap<String, ProgrammedPort>> {
        // An error, never an empty map. "I could not ask" and "this node carries
        // nothing" are the same value to a caller that conflates them, and the
        // agent would act on the second by tearing down every port it believes
        // in.
        let output = self
            .run(&["-o", "link", "show"])
            .await
            .map_err(|e| HostError::failed(format!("running `ip -o link show`: {e}")))?;
        if !output.status.success() {
            return Err(HostError::failed(format!(
                "`ip -o link show` failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }
        let listing = String::from_utf8_lossy(&output.stdout);
        let mut out = BTreeMap::new();
        for line in listing.lines() {
            let Some((tap, alias)) = parse_link(line) else {
                continue;
            };
            if !tap.starts_with(&self.prefix) {
                continue;
            }
            // Only a tap that says which port it carries counts. An unlabelled
            // one is somebody else's, or the remains of a create that died
            // between the two commands, and either way naming a port for it
            // would be a guess.
            let Some(port) = alias else { continue };
            // The VMM opens the tap derived from the port name. A different
            // interface carrying the same alias must not make that port look
            // ready: it cannot be the wire the guest will use.
            if self.tap_for(&port) != tap {
                continue;
            }
            out.insert(
                port,
                ProgrammedPort {
                    tap,
                    rules: Vec::new(),
                },
            );
        }
        Ok(out)
    }

    async fn program(
        &self,
        port: &str,
        spec: &PortSpec,
        network: &NetworkSpec,
        rules: &[ResolvedRule],
    ) -> Result<String> {
        // Refused rather than under-enforced. A port whose security groups came
        // to something, programmed by a datapath that filters nothing, would
        // report itself in force and pass everything — the one failure a
        // multi-tenant platform must not have. Same for a ceiling: an unenforced
        // rate limit is how one guest takes a node's network with it.
        //
        // **The pattern has no `..`, deliberately.** Every field of a port must
        // be accounted for here, and adding one is a compile error until
        // somebody says whether this datapath can enforce it. Without that, a
        // new enforceable field is silently *accepted* by the datapath that
        // enforces the least — which reads as working and is the worst possible
        // reading. That is exactly how `rate_limit_mbit` reached the fabric
        // datapath and was dropped, one layer over.
        let PortSpec {
            // What the guest is on and where its address came from: this
            // datapath gives it a wire, and both are already decided above it.
            network: _,
            subnet: _,
            // Which node holds it — that is why *this* agent is the one here.
            node: _,
            // Given to the guest by the VMM and the DHCP responder, not by any
            // filtering this datapath would have to do.
            address: _,
            mac: _,
            // Arrive already resolved as `rules`; the names alone say nothing
            // about whether anything is being asked for.
            security_groups: _,
            rate_limit_mbit,
        } = spec;

        let mut unenforceable = Vec::new();
        if !rules.is_empty() && !self.filtered_elsewhere {
            unenforceable.push(format!("{} security-group rule(s)", rules.len()));
        }
        if let Some(mbit) = rate_limit_mbit {
            unenforceable.push(format!("a {mbit} Mbit ceiling"));
        }
        if !unenforceable.is_empty() {
            return Err(HostError::failed(format!(
                "{port} asks for {} and this datapath enforces neither; it gives a guest a wire \
                 and nothing else. Point the node at the fabric to have them applied, or take \
                 them off the port.",
                unenforceable.join(" and ")
            )));
        }
        // **A rule this node cannot key stops the port, the way it does on the
        // fabric.**
        //
        // The API refuses such a rule on write, and that is not the same set as
        // what reaches a node: an object written before that door existed, a
        // restore, or a direct store write all arrive without having passed it.
        // The two datapaths then gave opposite answers — the fabric refused the
        // whole port with a sentence, and here `matcher` dropped the rule while
        // the port's chains were still written with their terminal drop. A port
        // whose only rule was `any` therefore got a chain with no accepts in it
        // at all: the broadest rule an operator can write became total
        // isolation, silently.
        //
        // Refused here rather than filtered out of the resolution, because the
        // resolution is what *both* datapaths read: dropping the rule there
        // would hand the fabric a port it would happily program without its
        // widest rule, which is the exact failure the fabric refuses for.
        if self.filtered_elsewhere
            && let Some((rule, why)) = rules.iter().find_map(|r| {
                velstra_cloud_model::security::programmable_resolved(r)
                    .err()
                    .map(|why| (r, why))
            })
        {
            return Err(HostError::failed(format!(
                "{port} carries a rule this node cannot program: {why}. It names \
                 {:?} {} from {}. Until it is changed the port is left unprogrammed rather \
                 than programmed without it — a rule dropped in silence is a port that reports \
                 its groups in force while the widest of them does nothing.",
                rule.protocol,
                match rule.ports {
                    Some(range) => format!("{}-{}", range.from, range.to),
                    None => "every port".to_string(),
                },
                rule.remote,
            )));
        }
        let tap = self.tap_for(port);
        let existing = self
            .run(&["-o", "link", "show", "dev", &tap])
            .await
            .map_err(|e| HostError::failed(format!("checking interface {tap}: {e}")))?;
        let created = !existing.status.success();
        if existing.status.success() {
            match link_alias(&tap, &String::from_utf8_lossy(&existing.stdout))? {
                Some(owner) if owner == port => {}
                // The project of this port reads the error, and the other port may be
                // of another one.
                Some(owner) => {
                    tracing::error!("interface {tap} already belongs to {owner}, not {port}");
                    return Err(HostError::failed(format!(
                        "interface {tap} already belongs to another port, not {port}"
                    )));
                }
                None => {
                    return Err(HostError::failed(format!(
                        "interface {tap} has no port alias; label it for {port} before adoption"
                    )));
                }
            }
        } else {
            let owner = self.owner.map(|uid| uid.to_string());
            let mut args = vec!["tuntap", "add", "dev", &tap, "mode", "tap"];
            if let Some(uid) = &owner {
                // So the VMM can open it without being root, which is the whole
                // point of running guests as ordinary units.
                args.push("user");
                args.push(uid);
            }
            self.ip(&args).await?;
        }
        // The label before the link goes up, so a tap is never carrying traffic
        // this node cannot name. Both are set on every pass and not only on
        // create: the agent asks for a desired state rather than a delta, and a
        // tap that exists with its link down is exactly what a host reboot
        // leaves behind.
        if let Err(error) = self.ip(&["link", "set", "dev", &tap, "alias", port]).await {
            // A new tap without its identity cannot safely be adopted on the
            // next pass. Remove it while we still know this attempt created it.
            if created {
                if let Err(cleanup) = self
                    .ip(&["tuntap", "del", "dev", &tap, "mode", "tap"])
                    .await
                {
                    return Err(HostError::failed(format!(
                        "{error}; removing the unlabelled tap also failed: {cleanup}"
                    )));
                }
            }
            return Err(error);
        }
        if !self.left_down {
            self.set_up(&tap).await?;
        }

        // A network the operator put on a host bridge is the machine's own wire.
        // The guest goes on it and this platform does nothing else for it: no
        // gateway of ours, no translation, no address — whatever serves that
        // wire serves the guest, which is the point of asking for it.
        if !network.host_bridge.is_empty() {
            if !self.present(&network.host_bridge).await {
                // Refused, not created. Making one would mean deciding what goes
                // in it, and the only useful answer involves the machine's
                // uplink — which is how a node takes itself off the network. An
                // operator who wants this makes the bridge; the platform uses it.
                return Err(HostError::failed(format!(
                    "{port} is on a network that asks for host bridge `{}`, and this machine has \
                     no such interface. Create the bridge on the node — with whatever uplink it \
                     should carry — or take `hostBridge` off the network. This platform will not \
                     make one, because deciding what goes in it means deciding whether this node \
                     keeps its own network.",
                    network.host_bridge
                )));
            }
            self.ip(&["link", "set", "dev", &tap, "master", &network.host_bridge])
                .await?;
        }
        Ok(tap)
    }

    async fn unprogram(&self, port: &str) -> Result<()> {
        let tap = self.tap_for(port);
        let existing = self
            .run(&["-o", "link", "show", "dev", &tap])
            .await
            .map_err(|e| HostError::failed(format!("checking interface {tap}: {e}")))?;
        if !existing.status.success() {
            return Ok(());
        }
        let owner = link_alias(&tap, &String::from_utf8_lossy(&existing.stdout))?;
        if owner.as_deref() != Some(port) {
            return Err(HostError::failed(format!(
                "interface {tap} is not labelled for {port}; refusing to delete it"
            )));
        }
        self.ip(&["tuntap", "del", "dev", &tap, "mode", "tap"])
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tap_name_fits_an_interface_name() {
        let dp = TapDatapath::new("vt", None);
        for port in [
            "projects/p1/ports/web",
            "projects/p1/ports/a-very-long-port-name-indeed",
            "projects/some-long-project/ports/x",
        ] {
            let tap = dp.tap_for(port);
            assert!(
                tap.len() <= IFNAMSIZ,
                "{tap} is {} characters and the kernel takes {IFNAMSIZ}",
                tap.len()
            );
        }
    }

    #[test]
    fn the_same_port_is_always_the_same_wire() {
        // Derived, not allocated: nothing is written down, so a restarted agent
        // finds the tap it made last time instead of making a second one.
        let dp = TapDatapath::new("vt", None);
        assert_eq!(
            dp.tap_for("projects/p1/ports/web"),
            dp.tap_for("projects/p1/ports/web")
        );
    }

    #[test]
    fn two_ports_that_differ_late_do_not_share_a_wire() {
        // The name is truncated to fit fifteen characters, so the part that
        // differs can fall off the end. The digest is what stops that being one
        // wire shared between two tenants.
        let dp = TapDatapath::new("vt", None);
        let a = dp.tap_for("projects/p1/ports/aaaaaaaaaaaaaaaaaaaaaaaa-one");
        let b = dp.tap_for("projects/p1/ports/aaaaaaaaaaaaaaaaaaaaaaaa-two");
        assert_ne!(a, b, "two ports were given one tap");
    }

    #[test]
    fn a_tap_name_is_something_the_kernel_accepts() {
        // No slashes, no dots: a device name is not a resource name.
        let dp = TapDatapath::new("vt", None);
        let tap = dp.tap_for("projects/p1/ports/web.0");
        assert!(
            tap.chars().all(|c| c.is_ascii_alphanumeric()),
            "{tap} carries something the kernel will refuse"
        );
    }

    #[test]
    fn a_link_line_yields_the_tap_and_the_port_it_carries() {
        let (tap, alias) = parse_link(
            "3: vtweb1a2b: <BROADCAST,MULTICAST,UP> mtu 1500 qdisc fq_codel state DOWN mode \
             DEFAULT group default qlen 1000\\    link/ether e6:67:7e:03:31:5c brd \
             ff:ff:ff:ff:ff:ff\\    alias projects/p1/ports/web",
        )
        .expect("a line ip prints was not understood");
        assert_eq!(tap, "vtweb1a2b");
        assert_eq!(alias.as_deref(), Some("projects/p1/ports/web"));
    }

    #[test]
    fn a_link_with_no_label_yields_no_port() {
        let (tap, alias) = parse_link(
            "2: eth0: <BROADCAST,MULTICAST,UP,LOWER_UP> mtu 1500 qdisc fq_codel state UP mode \
             DEFAULT group default qlen 1000\\    link/ether 00:11:22:33:44:55 brd \
             ff:ff:ff:ff:ff:ff",
        )
        .unwrap();
        assert_eq!(tap, "eth0");
        assert_eq!(alias, None);
    }

    #[test]
    fn a_tap_label_identifies_its_owner_before_adoption_or_deletion() {
        let line = "3: vtweb1a2b: <BROADCAST,UP> mtu 1500\\    link/ether aa:bb:cc:dd:ee:ff\\    alias projects/p1/ports/web";
        assert_eq!(
            link_alias("vtweb1a2b", line).unwrap().as_deref(),
            Some("projects/p1/ports/web")
        );
        assert!(link_alias("vtother", line).is_err());
        assert!(link_alias("vtweb1a2b", "malformed").is_err());
    }

    #[tokio::test]
    async fn a_foreign_tap_is_neither_adopted_nor_deleted() {
        let scratch = tempfile::tempdir().unwrap();
        let script = scratch.path().join("ip");
        let port = "projects/p2/ports/web";
        let mut dp = TapDatapath::new("vt", None);
        let tap = dp.tap_for(port);
        crate::fake::write_script(
            &script,
            format!(
                "#!/bin/sh\nif [ \"$1\" = '-o' ]; then\n  printf '%s\\n' '3: {tap}: <BROADCAST,UP> mtu 1500\\    alias projects/p1/ports/web'\n  exit 0\nfi\nexit 99\n"
            ),
        );
        dp.ip = script.to_string_lossy().into_owned();

        let error = dp
            .program(port, &PortSpec::default(), &NetworkSpec::default(), &[])
            .await
            .unwrap_err();
        let error = error.to_string();
        assert!(error.contains("already belongs to another port"), "{error}");
        assert!(!error.contains("projects/p1"), "{error}");
        let error = dp.unprogram(port).await.unwrap_err();
        assert!(error.to_string().contains("refusing to delete"));
    }

    #[tokio::test]
    async fn an_unlabelled_existing_tap_is_not_adopted() {
        let scratch = tempfile::tempdir().unwrap();
        let script = scratch.path().join("ip");
        let port = "projects/p2/ports/web";
        let mut dp = TapDatapath::new("vt", None);
        let tap = dp.tap_for(port);
        crate::fake::write_script(
            &script,
            format!("#!/bin/sh\nprintf '%s\\n' '3: {tap}: <BROADCAST,UP> mtu 1500'\n"),
        );
        dp.ip = script.to_string_lossy().into_owned();

        let error = dp
            .program(port, &PortSpec::default(), &NetworkSpec::default(), &[])
            .await
            .unwrap_err();
        assert!(error.to_string().contains("has no port alias"));
    }

    #[tokio::test]
    async fn a_new_tap_is_removed_if_it_cannot_be_labelled() {
        let scratch = tempfile::tempdir().unwrap();
        let script = scratch.path().join("ip");
        let removed = scratch.path().join("removed");
        crate::fake::write_script(
            &script,
            format!(
                "#!/bin/sh\nif [ \"$1\" = '-o' ]; then exit 1; fi\nif [ \"$1\" = 'tuntap' ] && [ \"$2\" = 'del' ]; then touch '{}'; exit 0; fi\nif [ \"$1\" = 'link' ]; then exit 1; fi\nexit 0\n",
                removed.display()
            ),
        );
        let mut dp = TapDatapath::new("vt", None);
        dp.ip = script.to_string_lossy().into_owned();
        assert!(
            dp.program(
                "projects/p1/ports/web",
                &PortSpec::default(),
                &NetworkSpec::default(),
                &[]
            )
            .await
            .is_err()
        );
        assert!(removed.exists(), "an unlabelled new tap was left behind");
    }

    #[tokio::test]
    async fn a_label_on_the_wrong_tap_does_not_report_a_ready_port() {
        let scratch = tempfile::tempdir().unwrap();
        let script = scratch.path().join("ip");
        let port = "projects/p1/ports/web";
        let dp = TapDatapath::new("vt", None);
        let expected = dp.tap_for(port);
        let wrong = format!("{}x", &expected[..expected.len() - 1]);
        crate::fake::write_script(
            &script,
            format!(
                "#!/bin/sh\nprintf '%s\\n' '3: {wrong}: <BROADCAST,UP> mtu 1500\\    alias {port}'\n"
            ),
        );
        let mut dp = dp;
        dp.ip = script.to_string_lossy().into_owned();
        assert!(dp.observe().await.unwrap().is_empty());
        crate::fake::write_script(
            &script,
            format!(
                "#!/bin/sh\nprintf '%s\\n' '3: {expected}: <BROADCAST,UP> mtu 1500\\    alias {port}'\n"
            ),
        );
        assert_eq!(dp.observe().await.unwrap().get(port).unwrap().tap, expected);
    }

    #[test]
    fn one_end_of_a_veth_is_named_by_its_own_name() {
        // `veth0@if12` is how `ip` prints a peer, and the part after the `@` is
        // not part of the interface's name. Left in, it would fail the prefix
        // test and a labelled tap would be missed.
        let (tap, _) = parse_link(
            "7: vtpeer99@if8: <BROADCAST,MULTICAST,UP> mtu 1500 qdisc noqueue state UP mode \
             DEFAULT group default\\    link/ether aa:bb:cc:dd:ee:ff brd ff:ff:ff:ff:ff:ff",
        )
        .unwrap();
        assert_eq!(tap, "vtpeer99");
    }

    #[tokio::test]
    async fn not_knowing_is_not_reported_as_an_empty_machine() {
        // If this returned Ok(empty), the agent would conclude every port it
        // believes in had gone and tear all of them down.
        let mut dp = TapDatapath::new("vt", None);
        dp.ip = "/nonexistent/bin/ip".to_string();
        assert!(dp.observe().await.is_err());
    }

    /// A port whose rules something else holds is never out of date.
    ///
    /// The default comparison is against what `observe` saw, and a tap carries
    /// no filter — so on a node that puts the rules in force elsewhere it is
    /// an empty list against a non-empty one, for ever. That is not cosmetic:
    /// a port that does not agree counts as not programmed, and the guest
    /// behind it never becomes ready to run. Found on a live cell, where a
    /// guest with one security group sat at `Stopped` while the platform said
    /// `HostActions: Done`.
    #[test]
    fn a_port_whose_rules_are_held_elsewhere_is_never_stale() {
        use velstra_cloud_model::security::{Direction, PortRange, Protocol};
        let want = vec![ResolvedRule {
            direction: Direction::Ingress,
            protocol: Protocol::Tcp,
            ports: Some(PortRange { from: 443, to: 443 }),
            remote: "0.0.0.0/0".into(),
        }];
        // What this datapath can see: a tap, and no rules on it.
        let have = ProgrammedPort {
            tap: "vtweb1a2b".into(),
            rules: Vec::new(),
        };
        assert!(TapDatapath::new("vt", None).filtered_elsewhere().agrees(
            "projects/p1/ports/web",
            &have,
            &want
        ));
        // And where nothing holds them, the disagreement is real — though a
        // port like this is refused in `program` before it gets here.
        assert!(!TapDatapath::new("vt", None).agrees("projects/p1/ports/web", &have, &want));
    }

    /// **A rule this node cannot key stops the port here too.**
    ///
    /// The two datapaths used to give opposite answers to the same object. The
    /// fabric refused the whole port with a sentence; here `matcher` dropped
    /// the rule and the port's chains were written anyway, each ending in its
    /// terminal drop — so a port whose only rule was `any` got a chain that
    /// accepted nothing at all. The broadest rule an operator can write became
    /// total isolation, silently.
    #[tokio::test]
    async fn a_rule_this_node_cannot_key_stops_the_port_here_too() {
        use velstra_cloud_model::security::{Direction, Protocol};
        let mut dp = TapDatapath::new("vt", None).filtered_elsewhere();
        dp.ip = "/nonexistent/bin/ip".to_string();
        let refused = dp
            .program(
                "projects/p1/ports/web",
                &PortSpec::default(),
                &NetworkSpec::default(),
                &[ResolvedRule {
                    direction: Direction::Ingress,
                    protocol: Protocol::Any,
                    ports: None,
                    remote: "0.0.0.0/0".into(),
                }],
            )
            .await
            .err()
            .map(|e| e.to_string())
            .unwrap_or_default();
        assert!(
            refused.contains("cannot program"),
            "a rule nothing here can key was accepted: {refused:?}"
        );
        assert!(
            refused.contains("every protocol"),
            "the refusal does not say what is wrong with the rule: {refused}"
        );
    }

    /// The two doors ask one question. A second copy of the shape test would
    /// eventually disagree with the first, and the disagreement would be
    /// invisible: the API would take a rule a node then refuses, or the other
    /// way round.
    #[test]
    fn a_resolved_rule_is_judged_by_the_same_rule_as_a_written_one() {
        use velstra_cloud_model::security::{
            Direction, PortRange, Protocol, Remote, SecurityRule, programmable,
            programmable_resolved,
        };
        for (protocol, ports) in [
            (Protocol::Any, None),
            (Protocol::Tcp, None),
            (
                Protocol::Tcp,
                Some(PortRange {
                    from: 1,
                    to: 40_000,
                }),
            ),
            (Protocol::Tcp, Some(PortRange { from: 443, to: 443 })),
            (Protocol::Icmp, None),
        ] {
            let written = programmable(&SecurityRule {
                direction: Direction::Ingress,
                protocol,
                ports,
                remote: Remote::Cidr("0.0.0.0/0".into()),
            });
            let resolved = programmable_resolved(&ResolvedRule {
                direction: Direction::Ingress,
                protocol,
                ports,
                remote: "0.0.0.0/0".into(),
            });
            assert_eq!(
                written.as_ref().err().map(ToString::to_string),
                resolved.as_ref().err().map(ToString::to_string),
                "the two doors disagree about {protocol:?} {ports:?}"
            );
        }
    }

    /// The refusal is about *this datapath enforcing nothing*, not about the
    /// rules being unenforceable. A node that is the first hop writes an
    /// nftables chain per port, so on one of those the same port is
    /// programmed — refusing there would refuse a firewall that works.
    #[tokio::test]
    async fn a_port_with_rules_is_programmed_where_something_does_enforce_them() {
        use velstra_cloud_model::security::{Direction, PortRange, Protocol};
        let mut dp = TapDatapath::new("vt", None).filtered_elsewhere();
        // The `ip` calls cannot work in a test, and that is the point: what is
        // asserted is that it got past the refusal and reached the kernel,
        // rather than turning the port away on its rules alone.
        dp.ip = "/nonexistent/bin/ip".to_string();
        let rule = ResolvedRule {
            direction: Direction::Ingress,
            protocol: Protocol::Tcp,
            ports: Some(PortRange { from: 443, to: 443 }),
            remote: "0.0.0.0/0".into(),
        };
        let refused = dp
            .program(
                "projects/p1/ports/web",
                &PortSpec::default(),
                &NetworkSpec::default(),
                &[rule],
            )
            .await
            .err()
            .map(|e| e.to_string())
            .unwrap_or_default();
        assert!(
            !refused.contains("security-group rule"),
            "the rules were refused where something enforces them: {refused}"
        );
    }

    #[tokio::test]
    async fn a_port_with_rules_is_refused_rather_than_left_unfiltered() {
        use velstra_cloud_model::security::{Direction, PortRange, Protocol};
        let dp = TapDatapath::new("vt", None);
        let rule = ResolvedRule {
            direction: Direction::Ingress,
            protocol: Protocol::Tcp,
            ports: Some(PortRange { from: 443, to: 443 }),
            remote: "0.0.0.0/0".into(),
        };
        let err = dp
            .program(
                "projects/p1/ports/web",
                &PortSpec::default(),
                &NetworkSpec::default(),
                &[rule],
            )
            .await
            .expect_err("a datapath that filters nothing accepted a filtered port");
        assert!(err.to_string().contains("security-group rule"), "{err}");
    }

    #[tokio::test]
    async fn a_port_with_a_ceiling_is_refused_too() {
        // An unenforced rate limit is how one guest takes a node's network with
        // it, and the port would have said the limit was in force.
        let dp = TapDatapath::new("vt", None);
        let spec = PortSpec {
            rate_limit_mbit: Some(100),
            ..PortSpec::default()
        };
        let err = dp
            .program(
                "projects/p1/ports/loud",
                &spec,
                &NetworkSpec::default(),
                &[],
            )
            .await
            .expect_err("a datapath with no shaper accepted a shaped port");
        assert!(err.to_string().contains("100 Mbit"), "{err}");
    }

    #[tokio::test]
    async fn the_refusal_happens_before_the_machine_is_touched() {
        // Order matters: a refused port must leave no tap behind, or the next
        // pass would adopt one carrying a port nobody agreed to program. Proved
        // by making the kernel unreachable — if anything had been attempted, the
        // error would name `ip` instead.
        let mut dp = TapDatapath::new("vt", None);
        dp.ip = "/nonexistent/bin/ip".to_string();
        let spec = PortSpec {
            rate_limit_mbit: Some(10),
            ..PortSpec::default()
        };
        let err = dp
            .program("projects/p1/ports/x", &spec, &NetworkSpec::default(), &[])
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Mbit ceiling"), "{err}");
    }
}
