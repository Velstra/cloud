//! A segment that works and cannot be set up again.
//!
//! Every pass sets up every segment, and one step that `ip` refuses, on a node that
//! is busy for a moment, must not cut off the guests that are running there. What
//! they have goes on as it is: their bridge, its gateway, the translation and the
//! advertisements. Their rules are written as always. Only what would be new waits.
//!
//! What there is to go on with is read from the machine, so an agent that has just
//! started knows it as well.

use std::{
    collections::{BTreeMap, BTreeSet},
    net::IpAddr,
};

use velstra_cloud_model::network::Cidr;

use super::{Bridge, Segment, no_hosts_addresses, parse_cidr};

/// How far the segments of a node came the last time they were set up.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Wiring {
    /// The taps that are not on their segment, and why. They are closed until they
    /// are.
    pub closed: BTreeMap<String, String>,
    /// The segments that go on as they were, and why.
    pub held: BTreeMap<String, String>,
    /// The gateways of those that are to have another one.
    pub gateways: BTreeMap<String, IpAddr>,
}

/// What was in force when a pass began.
#[derive(Clone, Debug, Default)]
pub(super) struct Before {
    /// The taps whose ports had their rules.
    pub open: BTreeSet<String>,
    /// See [`Wiring::gateways`].
    pub gateways: BTreeMap<String, IpAddr>,
}

impl Wiring {
    /// What an operator is told of the segments that go on as they were.
    pub fn said_of_held(&self) -> Option<String> {
        let held = self.held.iter();
        let held: Vec<String> = held
            .map(|(subnet, why)| format!("{subnet}: {why}"))
            .collect();
        (!held.is_empty()).then(|| {
            format!(
                "these segments could not be set up again and go on as they were: {}",
                held.join("; ")
            )
        })
    }
}

/// This segment as it works at the moment: with the gateway its bridge has, and with
/// those of its taps that are on that bridge. `None` if it does not.
///
/// A tap is put on its bridge last, so one that is there was on a segment that had
/// everything. The range has to be the same: with another one it is another segment,
/// and nobody has made sure that this one is still free.
pub(super) fn as_it_works(segment: &Segment, bridge: &str, observed: &[Bridge]) -> Option<Segment> {
    if no_hosts_addresses(segment).is_some() {
        return None;
    }
    let bridge = observed.iter().find(|b| b.name == bridge)?;
    let taps = segment
        .taps
        .iter()
        .filter(|tap| bridge.members.contains(tap));
    let taps: Vec<String> = taps.cloned().collect();
    let range = Cidr::parse(&segment.network).ok()?;
    let in_range = bridge
        .addresses
        .iter()
        .filter_map(|address| parse_cidr(address))
        .filter(|(address, len)| *len == segment.prefix_len && range.contains(*address))
        .map(|(address, _)| address);
    // With two of them the new one came last, and something after it was refused.
    let (new, old): (Vec<_>, Vec<_>) = in_range.partition(|address| *address == segment.gateway);
    let gateway = old.into_iter().chain(new).next()?;
    (!taps.is_empty()).then(|| Segment {
        gateway,
        taps,
        ..segment.clone()
    })
}

#[cfg(test)]
mod tests {
    use super::{super::*, *};

    fn segment() -> Segment {
        Segment {
            subnet: "projects/p/subnets/s".into(),
            gateway: "10.1.0.1".parse().unwrap(),
            prefix_len: 24,
            network: "10.1.0.0/24".into(),
            taps: vec!["vta".into(), "vtb".into()],
            vips: vec!["10.1.0.9".parse().unwrap()],
            public: Vec::new(),
        }
    }

    fn bridge(addresses: &[&str], members: &[&str]) -> Vec<Bridge> {
        let all = |list: &[&str]| list.iter().map(ToString::to_string).collect();
        vec![Bridge {
            name: "vbrs".into(),
            addresses: all(addresses),
            members: all(members),
        }]
    }

    fn works(segment: &Segment, observed: &[Bridge]) -> Option<(String, Vec<String>)> {
        as_it_works(segment, "vbrs", observed).map(|s| (s.gateway.to_string(), s.taps))
    }

    #[test]
    fn only_what_is_on_the_bridge_goes_on() {
        let there = bridge(&["10.1.0.9/32", "10.1.0.1/24"], &["vta", "vtz"]);
        let expected = Some(("10.1.0.1".to_string(), vec!["vta".to_string()]));
        assert_eq!(works(&segment(), &there), expected);
    }

    #[test]
    fn a_gateway_that_moved_is_the_old_one_until_the_new_one_works() {
        let moved = Segment {
            gateway: "10.1.0.254".parse().unwrap(),
            ..segment()
        };
        for addresses in [&["10.1.0.1/24"][..], &["10.1.0.1/24", "10.1.0.254/24"]] {
            let there = bridge(addresses, &["vta"]);
            assert_eq!(works(&moved, &there).unwrap().0, "10.1.0.1");
        }
        let there = bridge(&["10.1.0.254/24"], &["vta"]);
        assert_eq!(works(&moved, &there).unwrap().0, "10.1.0.254");
    }

    #[test]
    fn what_never_worked_does_not_go_on() {
        let gateway = &["10.1.0.1/24"];
        assert_eq!(works(&segment(), &[]), None, "no bridge");
        assert_eq!(works(&segment(), &bridge(gateway, &[])), None, "no tap");
        assert_eq!(works(&segment(), &bridge(gateway, &["vtz"])), None);
        assert_eq!(works(&segment(), &bridge(&[], &["vta"])), None);
        let vip = bridge(&["10.1.0.9/32"], &["vta"]);
        assert_eq!(works(&segment(), &vip), None, "an address of a balancer");
    }

    #[test]
    fn another_range_is_another_segment() {
        let there = bridge(&["10.1.0.1/24"], &["vta"]);
        let moved = Segment {
            gateway: "10.2.0.1".parse().unwrap(),
            network: "10.2.0.0/24".into(),
            ..segment()
        };
        assert_eq!(works(&moved, &there), None);
    }

    #[test]
    fn an_address_no_machine_can_hold_ends_it() {
        let there = bridge(&["10.1.0.1/24"], &["vta"]);
        let odd = Segment {
            vips: vec!["127.0.0.9".parse().unwrap()],
            ..segment()
        };
        assert_eq!(works(&odd, &there), None);
    }

    /// A machine whose `ip` refuses every line with this in it, and lists one bridge
    /// with these addresses and one tap on it. `None` is that it lists nothing.
    fn machine(dir: &std::path::Path, refuses: &str, addresses: Option<&[&str]>) -> LocalNet {
        let mut net = LocalNet::new("vbr");
        let bridge = net.bridge_for(&segment6().subnet);
        let listing = addresses.map(|addresses| {
            let info = |a: &&str| {
                let (local, len) = a.split_once('/').unwrap();
                format!(r#"{{"local":"{local}","prefixlen":{len},"scope":"global"}}"#)
            };
            let info: Vec<String> = addresses.iter().map(info).collect();
            format!(
                r#"[{{"ifname":"{bridge}","addr_info":[{}]}},{{"ifname":"vta","master":"{bridge}"}}]"#,
                info.join(",")
            )
        });
        let listing = match listing {
            Some(listing) => format!("echo '{listing}'"),
            None => "exit 1".to_string(),
        };
        let asked = dir.join("asked");
        let _ = std::fs::remove_file(&asked);
        let script = format!(
            "#!/bin/sh\ncase \"$*\" in *' show'*) {listing}; exit;; esac\n\
             echo \"$*\" >> {}\ncase \"$*\" in *'{refuses}'*) exit 1;; esac\n",
            asked.display()
        );
        let ip = dir.join("ip");
        std::fs::write(&ip, script).unwrap();
        let executable = std::os::unix::fs::PermissionsExt::from_mode(0o755);
        std::fs::set_permissions(&ip, executable).unwrap();
        std::fs::create_dir_all(dir.join("ipv4")).unwrap();
        net.ip = ip.display().to_string();
        net.nft = "true".into();
        net.settings = dir.to_path_buf();
        net
    }

    /// An `nft` that lists one tap as open and one as closed, and notes what it loads.
    fn firewall(net: &mut LocalNet, dir: &std::path::Path, open: &str, closed: &str) {
        let rule = |tap: &str, verdict: &str| {
            format!(
                r#"{{"rule":{{"chain":"claims","expr":[{{"match":{{"right":"{tap}"}}}},{{"{verdict}":null}}]}}}}"#
            )
        };
        let listing = [rule(open, "jump"), rule(closed, "drop")].join(",");
        let script = format!(
            "#!/bin/sh\ncase \"$*\" in *list*antispoof*) echo '{{\"nftables\":[{listing}]}}';; \
             '-f -') cat >> {};; esac\n",
            dir.join("loaded").display()
        );
        let nft = dir.join("nft");
        std::fs::write(&nft, script).unwrap();
        let executable = std::os::unix::fs::PermissionsExt::from_mode(0o755);
        std::fs::set_permissions(&nft, executable).unwrap();
        net.nft = nft.display().to_string();
    }

    fn guarded() -> Vec<Guarded> {
        let port = |tap: &str| Guarded {
            port: format!("projects/p/ports/{tap}"),
            tap: tap.into(),
            ..Default::default()
        };
        vec![port("vta"), port("vtb")]
    }

    fn asked(dir: &std::path::Path) -> Vec<String> {
        let lines = std::fs::read_to_string(dir.join("asked")).unwrap();
        lines.lines().map(str::to_string).collect()
    }

    fn segment6() -> Segment {
        Segment {
            gateway: "fd00:11::fe".parse().unwrap(),
            prefix_len: 64,
            network: "fd00:11::/64".into(),
            taps: vec!["vta".into()],
            vips: Vec::new(),
            ..segment()
        }
    }

    const NEW: &str = "addr replace fd00:11::fe/64";
    const OLD: &[&str] = &["fd00:11::1/64"];

    async fn advertised(net: &LocalNet) -> Vec<String> {
        let _ = net.apply(&[segment6()], &[], &Unsure::None).await;
        let advertising = net.advertising.lock().unwrap();
        advertising
            .values()
            .map(|a| a.gateway.to_string())
            .collect()
    }

    /// The guests know the old gateway until the new one is there, and somebody has
    /// to be their router all the while.
    #[tokio::test]
    async fn a_gateway_goes_once_the_new_one_is_there() {
        let dir = tempfile::tempdir().unwrap();
        let net = machine(dir.path(), NEW, Some(OLD));
        assert_eq!(advertised(&net).await, ["fd00:11::1"]);
        assert!(matches!(net.trouble(), Some(Trouble::SegmentsHeld(_))));
        let gone = |line: &String| line.starts_with("addr del fd00:11::1/64");
        assert!(!asked(dir.path()).iter().any(gone));

        let net = machine(dir.path(), "nothing", Some(OLD));
        assert_eq!(advertised(&net).await, ["fd00:11::fe"]);
        assert_eq!(net.trouble(), None);
        let asked = asked(dir.path());
        let there = asked.iter().position(|line| line.starts_with(NEW));
        assert!(there.unwrap() < asked.iter().position(gone).unwrap());
    }

    /// Nobody is cut off because `ip` did not say who is there, and nobody starts
    /// whose tap could not be put on its bridge.
    #[tokio::test]
    async fn while_nobody_can_say_what_works_what_had_its_rules_goes_on() {
        let dir = tempfile::tempdir().unwrap();
        let mut net = machine(dir.path(), NEW, None);
        firewall(&mut net, dir.path(), "vta", "vtc");
        let both = Segment {
            taps: vec!["vta".into(), "vtb".into()],
            ..segment6()
        };
        let guarded = guarded();
        for _ in 0..2 {
            let _ = net
                .apply(std::slice::from_ref(&both), &guarded, &Unsure::None)
                .await;
            assert!(matches!(net.trouble(), Some(Trouble::NotInForce(_))));
            let closed: Vec<_> = net.wiring().closed.keys().cloned().collect();
            assert_eq!(closed, ["vtb"]);
            assert_eq!(net.enforces(&guarded[0]), Ok(()));
            assert!(net.enforces(&guarded[1]).is_err());
        }
        // With an address no machine can hold there is nothing to ask for.
        let odd = Segment {
            vips: vec!["ff05::9".parse().unwrap()],
            ..segment6()
        };
        let _ = net.apply(&[odd], &[], &Unsure::None).await;
        assert!(net.wiring().closed.contains_key("vta"));
    }

    /// An agent that starts finds a tap closed, and leaves it so until it is on its
    /// bridge.
    #[tokio::test]
    async fn a_new_agent_opens_a_closed_tap_once_it_is_on_its_bridge() {
        let dir = tempfile::tempdir().unwrap();
        let mut net = machine(dir.path(), "nothing", Some(OLD));
        firewall(&mut net, dir.path(), "vtb", "vta");
        net.apply(&[segment6()], &guarded(), &Unsure::None)
            .await
            .unwrap();
        let loaded = std::fs::read_to_string(dir.path().join("loaded")).unwrap();
        let first = |text: &str| loaded.find(text).unwrap();
        assert!(first("iifname \"vta\" counter drop") < first("iifname \"vta\" jump"));
    }
}
