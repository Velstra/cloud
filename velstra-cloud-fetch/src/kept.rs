//! Addresses that everybody reaches and that no image may come from all the same:
//! those of the cell and of the machine that asks.
//!
//! What listens there may answer a machine of the cell otherwise than a stranger.

use std::{
    net::{IpAddr, SocketAddr, UdpSocket},
    sync::Arc,
};

use futures::future::BoxFuture;

/// What is at an address, if it is one of the cell's. An error is that nobody can tell.
pub type Found = Result<Option<String>, String>;

pub(crate) type Look = Arc<dyn Fn(IpAddr) -> BoxFuture<'static, Found> + Send + Sync>;

/// In a block for documentation, so that no machine has it.
const NOBODYS: [IpAddr; 2] = [
    IpAddr::V4(std::net::Ipv4Addr::new(192, 0, 2, 1)),
    IpAddr::V6(std::net::Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1)),
];

/// `host:port` of a URL, or of something that already is one.
pub fn endpoint_of(url: &str) -> String {
    let url = url.trim();
    let (scheme, rest) = url.split_once("://").unwrap_or(("", url));
    let host = rest.split('/').next().unwrap_or_default();
    let has_port = host
        .rsplit_once(':')
        .is_some_and(|(before, port)| port.parse::<u16>().is_ok() && !before.ends_with(':'))
        && (!host.starts_with('[') || host.contains("]:"));
    match (has_port, scheme) {
        (true, _) => host.to_string(),
        (false, "http") => format!("{host}:80"),
        (false, _) => format!("{host}:443"),
    }
}

/// Whether this machine has the address itself.
///
/// A socket can be bound to such a one only. Where it can be bound to any, which is a
/// setting for machines that take addresses over, the address that would be used
/// towards it says the same of all but an additional one.
pub(crate) fn is_of_this_machine(ip: IpAddr) -> bool {
    let binds = |ip: IpAddr| UdpSocket::bind(SocketAddr::new(ip, 0)).ok();
    let Some(socket) = binds(ip) else {
        return false;
    };
    let binds_any = NOBODYS
        .iter()
        .any(|nobodys| nobodys.is_ipv4() == ip.is_ipv4() && binds(*nobodys).is_some());
    if !binds_any {
        return true;
    }
    drop(socket);
    let any = match ip {
        IpAddr::V4(_) => IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED),
        IpAddr::V6(_) => IpAddr::V6(std::net::Ipv6Addr::UNSPECIFIED),
    };
    // Nothing is sent: this only looks up the route.
    let towards = binds(any).and_then(|socket| {
        socket.connect(SocketAddr::new(ip, 9)).ok()?;
        socket.local_addr().ok()
    });
    towards.is_some_and(|from| from.ip() == ip)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn this_machine_knows_its_own_addresses() {
        assert!(is_of_this_machine("127.0.0.1".parse().unwrap()));
        assert!(!is_of_this_machine("1.1.1.1".parse().unwrap()));
        assert!(!is_of_this_machine("2606:4700::1111".parse().unwrap()));
    }
}
