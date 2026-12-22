//! Where this node's console service listens, and what the cell is told.
//!
//! Two addresses, because `0.0.0.0:8447` is a place to listen and not a place
//! anybody can be sent. Both may be stated in the seed. Left out, both follow
//! from the one thing every node knows, which is where its API is.

use std::net::{IpAddr, SocketAddr};

const EVERYWHERE: &str = "0.0.0.0:8447";
const THIS_MACHINE: &str = "127.0.0.1:8447";

/// Where to listen, from what was stated and where the API is.
///
/// The API is the only client this service has. When it is on this machine and
/// nobody said otherwise, no other machine has a reason to connect, and a
/// listener on every network was one nobody had asked for. An advertised address
/// says otherwise: a second control plane reaches this node there.
///
/// `stated` and `advertise` may be empty, which is how a seed spells a question
/// nobody answered.
pub fn listen(stated: &str, advertise: &str, api: Option<&str>) -> Result<SocketAddr, String> {
    let stated = stated.trim();
    let chosen = if !stated.is_empty() {
        stated
    } else if advertise.trim().is_empty() && api.is_some_and(|api| reached_from(api, true)) {
        THIS_MACHINE
    } else {
        EVERYWHERE
    };
    chosen.parse().map_err(|_| {
        format!("{chosen:?} is not an address to serve consoles on, like 10.0.10.21:8447")
    })
}

/// The address to tell the cell this node's console is at.
///
/// A bound address is often `0.0.0.0:8447`, which is a promise nobody can keep:
/// it is where this node listens, not where anybody reaches it. What the API can
/// reach is, by definition, the local address this node uses to reach the API —
/// so that is what gets asked for.
///
/// A node whose bind was already specific keeps it. A node with no API to
/// measure against reports nothing rather than guessing: an endpoint that is
/// wrong is worse than one that is absent, because the absent one makes the
/// console button say why it is not there.
pub fn advertised(stated: &str, bound: SocketAddr, api: Option<&str>) -> String {
    let stated = stated.trim();
    if !stated.is_empty() {
        return stated.to_string();
    }
    if bound.ip().is_loopback() && api.is_some_and(|api| reached_from(api, false)) {
        // The API would look for this console on its own machine.
        return String::new();
    }
    if !bound.ip().is_unspecified() {
        return bound.to_string();
    }
    api.and_then(source_towards)
        .map(|ip| SocketAddr::new(ip, bound.port()).to_string())
        .unwrap_or_default()
}

fn reached_from(api: &str, loopback: bool) -> bool {
    source_towards(api).is_some_and(|ip| ip.is_loopback() == loopback)
}

/// This machine's own address on the way to `api`.
///
/// Asked with a connected UDP socket, which picks a route and a source address
/// without sending a packet.
fn source_towards(api: &str) -> Option<IpAddr> {
    let host = api.rsplit("://").next()?.split('/').next()?;
    // The port is irrelevant to the answer — only the route matters — but a
    // socket has to be connected to something, so the API's own is used.
    let target = if host.contains(':') {
        host.to_string()
    } else {
        format!("{host}:443")
    };
    let probe = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    probe.connect(&target).ok()?;
    probe.local_addr().ok().map(|local| local.ip())
}

#[cfg(test)]
mod tests {
    use super::*;

    const HERE: Option<&str> = Some("https://localhost:8443");
    /// The machine's own way out, which every build machine has or has not; the
    /// tests that need it do not say which address it is.
    const ELSEWHERE: Option<&str> = Some("https://192.0.2.1:8443");

    #[test]
    fn a_stated_address_is_the_address() {
        let stated = "10.0.10.21:8447";
        for api in [HERE, ELSEWHERE, None] {
            assert_eq!(listen(stated, "", api).unwrap().to_string(), stated);
        }
        assert_eq!(
            advertised("", "10.0.10.21:8447".parse().unwrap(), HERE),
            stated
        );
    }

    /// One machine that is the whole cell: its API is the only client there is.
    #[test]
    fn a_console_only_this_machine_asks_for_stays_on_it() {
        assert_eq!(listen("", "", HERE).unwrap().to_string(), THIS_MACHINE);
        assert_eq!(
            listen(" ", " ", Some("http://127.0.0.1:8443"))
                .unwrap()
                .to_string(),
            THIS_MACHINE
        );
    }

    /// What every other node did before, and still does.
    #[test]
    fn a_console_another_machine_asks_for_is_reachable() {
        assert_eq!(listen("", "", ELSEWHERE).unwrap().to_string(), EVERYWHERE);
        assert_eq!(listen("", "", None).unwrap().to_string(), EVERYWHERE);
        // A control plane whose API is local and whose console a second control
        // plane is sent to.
        assert_eq!(
            listen("", "10.0.10.11:8447", HERE).unwrap().to_string(),
            EVERYWHERE
        );
    }

    #[test]
    fn a_name_that_is_not_an_address_is_said_by_name() {
        let why = listen("mgmt0:8447", "", HERE).unwrap_err();
        assert!(why.contains("mgmt0:8447"), "{why}");
        assert!(listen("10.0.10.21", "", HERE).is_err());
    }

    /// Without a route to it the API cannot be told apart from one that is
    /// here, and then the agent has nobody to report to either.
    #[test]
    fn a_console_only_this_machine_reaches_is_not_offered_to_an_api_elsewhere() {
        let here = THIS_MACHINE.parse().unwrap();
        assert_eq!(advertised("", here, HERE), THIS_MACHINE);
        if reached_from(ELSEWHERE.unwrap(), false) {
            assert_eq!(advertised("", here, ELSEWHERE), "");
        }
    }

    #[test]
    fn the_cell_is_never_told_a_wildcard() {
        let everywhere = EVERYWHERE.parse().unwrap();
        assert_eq!(advertised("", everywhere, None), "");
        assert_eq!(advertised("", everywhere, HERE), THIS_MACHINE);
        assert_eq!(
            advertised("hv1.example.net:8447", everywhere, HERE),
            "hv1.example.net:8447"
        );
    }
}
