//! Addresses that everybody reaches and that no image may come from all the same:
//! those of the cell and of the machine that asks.
//!
//! What listens there may answer a machine of the cell otherwise than a stranger.

use std::{
    collections::BTreeMap,
    io,
    net::{IpAddr, SocketAddr, UdpSocket},
    sync::{Arc, Mutex},
    time::Duration,
};

use futures::future::{BoxFuture, join_all};
use velstra_cloud_model::network::servers;

use crate::Resolve;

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

/// The same for each of a list with commas, which is how several stores or Fabric
/// controllers are named. The store in memory is nowhere.
pub fn endpoints_of(urls: &str) -> impl Iterator<Item = String> + '_ {
    let somewhere = servers(urls).filter(|url| !url.is_empty() && *url != "memory");
    somewhere.map(endpoint_of)
}

/// How long one name may take. A resolver that is away is left after five seconds for
/// the next one.
const PATIENCE: Duration = Duration::from_secs(10);

/// What this machine talks to, each `host:port`, and where that was when its name last
/// resolved.
pub(crate) struct Endpoints {
    named: Vec<String>,
    resolve: Resolve,
    were_at: Mutex<BTreeMap<String, Vec<IpAddr>>>,
}

impl Endpoints {
    pub(crate) fn new(named: Vec<String>, resolve: Resolve) -> Self {
        Self {
            named,
            resolve,
            were_at: Mutex::default(),
        }
    }

    /// The one that is at this address. While a name does not resolve, it counts for
    /// where it was. One that never did may be anywhere, so then nobody can tell.
    pub(crate) async fn at(&self, ip: IpAddr) -> Found {
        let mut nowhere = Vec::new();
        for (endpoint, are_at) in self.look().await {
            match are_at {
                Ok(are_at) if are_at.contains(&ip) => return Ok(Some(endpoint.to_string())),
                Ok(_) => {}
                Err(why) => nowhere.push(format!("{endpoint} does not resolve: {why}")),
            }
        }
        match nowhere.is_empty() {
            true => Ok(None),
            false => Err(nowhere.join("; ")),
        }
    }

    pub(crate) async fn look(&self) -> Vec<(&str, io::Result<Vec<IpAddr>>)> {
        let all = self.named.iter();
        join_all(all.map(async |endpoint| (endpoint.as_str(), self.addresses(endpoint).await)))
            .await
    }

    async fn addresses(&self, endpoint: &str) -> io::Result<Vec<IpAddr>> {
        let found = self.found(endpoint).await;
        let mut were_at = self.were_at.lock().expect("never poisoned");
        match found {
            Ok(are_at) => {
                were_at.insert(endpoint.to_string(), are_at.clone());
                Ok(are_at)
            }
            Err(error) => {
                let before = were_at.get(endpoint).cloned().ok_or(error)?;
                tracing::warn!(%endpoint, "does not resolve; it counts for where it was");
                Ok(before)
            }
        }
    }

    async fn found(&self, endpoint: &str) -> io::Result<Vec<IpAddr>> {
        let named = endpoint.rsplit_once(':');
        let named = named.and_then(|(host, port)| Some((host, port.parse().ok()?)));
        let (host, port) = named.ok_or(io::ErrorKind::InvalidInput)?;
        let host = host.trim_start_matches('[').trim_end_matches(']');
        if let Ok(ip) = host.parse::<IpAddr>() {
            return Ok(vec![ip.to_canonical()]);
        }
        let asked = (self.resolve)(host.to_string(), port);
        let found = tokio::time::timeout(PATIENCE, asked).await??;
        match found.is_empty() {
            true => Err(io::ErrorKind::NotFound.into()),
            false => Ok(found.iter().map(|at| at.ip().to_canonical()).collect()),
        }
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
    fn each_of_several_urls_is_an_endpoint() {
        let all = |urls| endpoints_of(urls).collect::<Vec<_>>();
        assert_eq!(
            all("https://a:50052,https://b, http://[fd00::1]:2379,"),
            ["a:50052", "b:443", "[fd00::1]:2379"]
        );
        assert_eq!(all("https://a:50052"), ["a:50052"]);
        assert!(all("memory").is_empty() && all("").is_empty());
    }

    #[test]
    fn this_machine_knows_its_own_addresses() {
        assert!(is_of_this_machine("127.0.0.1".parse().unwrap()));
        assert!(!is_of_this_machine("1.1.1.1".parse().unwrap()));
        assert!(!is_of_this_machine("2606:4700::1111".parse().unwrap()));
    }
}
