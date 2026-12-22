//! Where this control plane can be reached, worked out in one place.
//!
//! Three things have to agree on it: the certificate, the URLs a join token
//! carries, and the address the machine's own screen shows. Each used to read
//! the port off the end of `VELSTRA_LISTEN` and take every address the machine
//! has — so on a machine with a storage network, a joining node was sent there
//! first and waited out a connection nothing answers.
//!
//! The order of precedence, and it is the same for all three:
//!
//! 1. `VELSTRA_ADVERTISE_ADDRESSES`, when an operator wrote it.
//! 2. The addresses in `VELSTRA_LISTEN`, when it names some: nothing answers on
//!    the others.
//! 3. Every global address of the machine, when it listens on all of them.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use anyhow::{Result, bail};

use crate::setup::Machine;

const DEFAULT_PORT: &str = "8443";

/// A name or an address, and the port the API answers on there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Endpoint {
    pub host: String,
    pub port: String,
}

impl Endpoint {
    pub fn url(&self) -> String {
        if self.host.contains(':') {
            format!("https://[{}]:{}", self.host, self.port)
        } else {
            format!("https://{}:{}", self.host, self.port)
        }
    }

    /// Whether this is the machine talking to itself, which is no answer for
    /// anybody else.
    fn is_loopback(&self) -> bool {
        self.host == "localhost"
            || self
                .host
                .parse::<IpAddr>()
                .is_ok_and(|address| address.is_loopback())
    }

    fn is_wildcard(&self) -> bool {
        self.host
            .parse::<IpAddr>()
            .is_ok_and(|address| address.is_unspecified())
    }

    /// Whether a connection to `localhost` arrives here.
    fn answers_locally(&self) -> bool {
        self.host == "localhost"
            || self.is_wildcard()
            || self.host.parse() == Ok(IpAddr::V4(Ipv4Addr::LOCALHOST))
            || self.host.parse() == Ok(IpAddr::V6(Ipv6Addr::LOCALHOST))
    }
}

/// `host:port`, `[v6]:port`, or either without the port.
fn endpoint(text: &str, port: &str) -> Endpoint {
    let text = text.trim();
    let (host, stated) = match text.strip_prefix('[') {
        Some(rest) => match rest.split_once(']') {
            Some((host, after)) => (host, after.strip_prefix(':').unwrap_or_default()),
            None => (rest, ""),
        },
        // More than one colon and no brackets is an IPv6 address by itself.
        None if text.matches(':').count() == 1 => text.split_once(':').unwrap_or((text, "")),
        None => (text, ""),
    };
    Endpoint {
        host: host.to_string(),
        port: if stated.is_empty() { port } else { stated }.to_string(),
    }
}

fn split(list: &str) -> impl Iterator<Item = &str> {
    list.split(',').map(str::trim).filter(|s| !s.is_empty())
}

/// The addresses in a `VELSTRA_LISTEN`, which may be one or several.
fn listening(listen: &str) -> Vec<Endpoint> {
    split(listen).map(|a| endpoint(a, DEFAULT_PORT)).collect()
}

/// The port the API answers on over loopback.
///
/// The API adds loopback to whatever it is given, on the first address's port,
/// unless one of them is loopback already.
pub(crate) fn local_port(listen: &str) -> String {
    let listening = listening(listen);
    listening
        .iter()
        .find(|e| e.answers_locally())
        .or(listening.first())
        .map_or(DEFAULT_PORT.to_string(), |e| e.port.clone())
}

/// Where to reach this control plane, best first, never loopback.
///
/// `own` is every global address of the machine. The machine's name is not in
/// here: whoever asks adds it, because a name is a guess that somebody's DNS
/// knows it and an advertised address is not.
pub(crate) fn endpoints(m: &Machine, own: &[String]) -> Vec<Endpoint> {
    let listening = listening(&m.listen);
    // The machine's own addresses answer where it listens on all of them, which
    // may be another port than the one on an address named beside it.
    let port = listening
        .iter()
        .find(|e| e.is_wildcard())
        .or_else(|| listening.iter().find(|e| !e.is_loopback()))
        .or(listening.first())
        .map_or(DEFAULT_PORT, |e| e.port.as_str());
    let named: Vec<Endpoint> = if !m.advertise_addresses.is_empty() {
        m.advertise_addresses
            .iter()
            .map(|a| endpoint(a, port))
            .collect()
    } else if listening.iter().any(Endpoint::is_wildcard) || listening.is_empty() {
        own.iter()
            .map(|host| Endpoint {
                host: host.clone(),
                port: port.to_string(),
            })
            .collect()
    } else {
        listening.clone()
    };
    let mut out: Vec<Endpoint> = Vec::new();
    for e in named {
        if !e.is_loopback() && !out.contains(&e) {
            out.push(e);
        }
    }
    out
}

/// The URLs a joining machine should try, in order, for `VELSTRA_ADVERTISE`.
///
/// Addresses first, they need no DNS, then the machine's name. An operator's
/// list is the whole answer and gets nothing added to it.
pub(crate) fn urls(m: &Machine, own: &[String], hostname: &str) -> String {
    let endpoints = endpoints(m, own);
    let mut urls: Vec<String> = endpoints.iter().map(Endpoint::url).collect();
    if m.advertise_addresses.is_empty() {
        let port = endpoints
            .first()
            .map_or_else(|| local_port(&m.listen), |e| e.port.clone());
        for name in [hostname, hostname.split('.').next().unwrap_or(hostname)] {
            let name = Endpoint {
                host: name.trim().to_string(),
                port: port.clone(),
            };
            if !name.host.is_empty() && !name.is_loopback() && !urls.contains(&name.url()) {
                urls.push(name.url());
            }
        }
    }
    urls.join(",")
}

/// The hosts the certificate has to name, beside the machine's own names.
pub(crate) fn hosts(m: &Machine, own: &[String]) -> Vec<String> {
    let mut hosts: Vec<String> = Vec::new();
    for e in endpoints(m, own) {
        if !hosts.contains(&e.host) {
            hosts.push(e.host);
        }
    }
    hosts
}

/// `VELSTRA_ADVERTISE_ADDRESSES`, or why it cannot be used.
///
/// Checked when it is read: a token is minted with these, and one that names
/// something no machine can dial is found out on the machine being joined.
pub(crate) fn parse_advertised(list: &str) -> Result<Vec<String>> {
    let entries: Vec<String> = split(list).map(String::from).collect();
    for entry in &entries {
        let e = endpoint(entry, DEFAULT_PORT);
        let host_is_plain = e
            .host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || ".-:".contains(c));
        if e.host.is_empty() || !host_is_plain || !e.port.parse::<u16>().is_ok_and(|p| p != 0) {
            bail!(
                "{entry:?} is not a name or address to advertise — expected `host`, `host:port` \
                 or `[ipv6]:port`, without a scheme"
            );
        }
        if e.is_loopback() || e.is_wildcard() {
            bail!("{entry:?} is not an address another machine can reach this one at");
        }
    }
    Ok(entries)
}

/// A `VELSTRA_LISTEN` somebody typed: addresses with a port each.
pub(crate) fn validate_listen(list: &str) -> Result<()> {
    let mut entries = split(list).peekable();
    if entries.peek().is_none() {
        bail!("name at least one address");
    }
    for entry in entries {
        if entry.parse::<std::net::SocketAddr>().is_err() {
            bail!("{entry:?} is not an address with a port, like 10.0.10.11:8443");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn listening_on(listen: &str) -> Machine {
        Machine {
            listen: listen.into(),
            ..Default::default()
        }
    }

    fn own() -> Vec<String> {
        vec!["10.10.10.8".into(), "10.0.20.8".into(), "fd00::8".into()]
    }

    /// What every machine installed so far does: all addresses, then the name.
    #[test]
    fn a_machine_that_listens_everywhere_offers_every_address_then_its_name() {
        assert_eq!(
            urls(&listening_on("0.0.0.0:8443"), &own(), "horst.lan"),
            "https://10.10.10.8:8443,https://10.0.20.8:8443,https://[fd00::8]:8443,\
             https://horst.lan:8443,https://horst:8443"
        );
    }

    /// A machine that only knows itself as localhost offers nothing, and the API
    /// then mints no join tokens rather than ones nobody can use.
    #[test]
    fn a_machine_nobody_can_reach_offers_nothing() {
        assert_eq!(urls(&listening_on("0.0.0.0:8443"), &[], "localhost"), "");
        assert_eq!(
            urls(&listening_on("127.0.0.1:8443"), &own(), "localhost"),
            ""
        );
    }

    /// The storage address is this machine's too, and nothing answers there.
    #[test]
    fn only_the_addresses_it_listens_on_are_offered() {
        let m = listening_on("203.0.113.8:443, 10.10.10.8:8443,127.0.0.1:8443");
        assert_eq!(
            urls(&m, &own(), "horst"),
            "https://203.0.113.8:443,https://10.10.10.8:8443,https://horst:443"
        );
        assert_eq!(hosts(&m, &own()), ["203.0.113.8", "10.10.10.8"]);
    }

    /// One port for the outside and another for everything: the machine's own
    /// addresses are offered on the port that all of them answer on.
    #[test]
    fn its_own_addresses_are_offered_where_it_listens_on_all_of_them() {
        for listen in [
            "203.0.113.8:443,0.0.0.0:8443",
            "0.0.0.0:8443,203.0.113.8:443",
        ] {
            assert_eq!(
                urls(&listening_on(listen), &["10.10.10.8".into()], "horst"),
                "https://10.10.10.8:8443,https://horst:8443",
                "{listen}"
            );
        }
    }

    /// An operator's list is the whole list: neither an address nor the name is
    /// added, and an entry without a port gets the one the API listens on.
    #[test]
    fn an_operators_list_is_the_whole_answer() {
        let m = Machine {
            advertise_addresses: parse_advertised(
                "cell-1.example.net:443, 10.10.10.8,[fd00::8]:9443,fd00::9",
            )
            .unwrap(),
            ..listening_on("0.0.0.0:8443")
        };
        assert_eq!(
            urls(&m, &own(), "horst"),
            "https://cell-1.example.net:443,https://10.10.10.8:8443,\
             https://[fd00::8]:9443,https://[fd00::9]:8443"
        );
        assert_eq!(
            hosts(&m, &own()),
            ["cell-1.example.net", "10.10.10.8", "fd00::8", "fd00::9"]
        );
    }

    #[test]
    fn an_address_no_other_machine_can_dial_is_refused() {
        for bad in [
            "https://cell-1:8443",
            "cell-1:https",
            "cell-1:0",
            "cell 1",
            "127.0.0.1",
            "localhost:8443",
            "0.0.0.0:8443",
            "[::1]",
        ] {
            assert!(parse_advertised(bad).is_err(), "{bad} was accepted");
        }
        assert!(parse_advertised(" ").unwrap().is_empty());
    }

    /// The port this machine's own agents use is loopback's, and not whichever
    /// address happens to be last.
    #[test]
    fn the_local_port_is_the_one_loopback_is_on() {
        for (listen, port) in [
            ("127.0.0.1:8443", "8443"),
            ("0.0.0.0:9443", "9443"),
            ("203.0.113.8:443,10.0.0.8:8443", "443"),
            ("203.0.113.8:443,127.0.0.1:8443", "8443"),
            ("[::]:7443", "7443"),
            ("", "8443"),
        ] {
            assert_eq!(local_port(listen), port, "{listen}");
        }
    }

    #[test]
    fn a_typed_listen_address_needs_its_port() {
        assert!(validate_listen("203.0.113.8:443, 10.0.10.11:8443").is_ok());
        assert!(validate_listen("[fd00::8]:8443").is_ok());
        for bad in [
            "",
            " , ",
            "10.0.10.11",
            "10.0.10.11:8443 10.0.0.2:8443",
            "x",
        ] {
            assert!(validate_listen(bad).is_err(), "{bad:?} was accepted");
        }
    }
}
