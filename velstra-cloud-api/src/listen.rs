//! Where the API listens: the addresses it was given, and this machine.
//!
//! A cell with a network for its operators and another for its own machines
//! needs the API on both and on nothing else. One setting that took one address
//! offered two answers: a single network, or every network there is.
//!
//! What runs beside the API reaches it over loopback whatever the addresses
//! are — the seed says `https://localhost:8443` to the agents here, and so do
//! the health checks — so loopback is always among them. Left out, a control
//! plane bound to its own address is one whose agent cannot speak to it.

use std::{
    io,
    net::{IpAddr, Ipv4Addr, SocketAddr},
};

use anyhow::{Context, Result};
use axum::Router;
use axum_server::tls_rustls::RustlsConfig;
use tokio::{net::TcpListener, sync::watch, task::JoinSet};

/// How long in-flight work has once shutdown has been asked for.
pub const SHUTDOWN_GRACE: std::time::Duration = std::time::Duration::from_secs(20);

/// Open every address in `stated`, and loopback if none of them covers it.
///
/// An address that cannot be opened is an error that names it: serving on the
/// rest would be an API that looks up from one network and is down on another.
pub async fn open(stated: &[String]) -> Result<Vec<TcpListener>> {
    let mut addresses = Vec::new();
    for text in stated.iter().map(|s| s.trim()).filter(|s| !s.is_empty()) {
        let named: Vec<SocketAddr> = tokio::net::lookup_host(text)
            .await
            .with_context(|| format!("{text:?} is not an address to listen on"))?
            .collect();
        let address =
            one_of(&named).with_context(|| format!("{text:?} has no address to listen on"))?;
        if stays_here(text, address) {
            tracing::warn!(
                %address,
                "{text:?} is this machine's loopback, so no other machine reaches the API there. \
                 If others should, state the address itself"
            );
        }
        addresses.push(address);
    }
    let addresses = distinct(&addresses);
    anyhow::ensure!(!addresses.is_empty(), "no address to listen on");

    let mut listeners = Vec::new();
    for address in &addresses {
        let listener = bind(*address).with_context(|| format!("cannot listen on {address}"))?;
        tracing::info!(address = %listener.local_addr()?, "listening");
        listeners.push(listener);
    }
    if let Some(address) = loopback_beside(&addresses) {
        match bind(address) {
            Ok(listener) => {
                tracing::info!(%address, "listening, for what runs on this machine");
                listeners.push(listener);
            }
            // Nobody asked for this one, and there is a cell where it is taken:
            // a proxy on loopback in front of an API on the machine's address.
            Err(error) => tracing::warn!(
                %address, %error,
                "cannot listen on loopback as well: what runs on this machine reaches the API \
                 only through whatever holds that port"
            ),
        }
    }
    Ok(listeners)
}

/// The one address to serve of all that a name has.
///
/// The first this machine holds, and one that others reach before loopback:
/// Debian's `/etc/hosts` gives a machine's own name as 127.0.1.1, beside whatever
/// the network says it is. A name that also resolves to somebody else's
/// address, or to IPv6 on a machine without any, would otherwise be served where
/// nobody can connect, because [`bind`] waits for an address that is missing.
/// It does that for the first one when there is no better choice.
fn one_of(named: &[SocketAddr]) -> Option<SocketAddr> {
    let is_here =
        |address: &&SocketAddr| std::net::UdpSocket::bind(SocketAddr::new(address.ip(), 0)).is_ok();
    let mut here: Vec<_> = named.iter().filter(is_here).collect();
    here.sort_by_key(|address| address.ip().is_loopback());
    here.first().copied().or(named.first()).copied()
}

/// Whether a name that does not say so stands for loopback alone.
fn stays_here(text: &str, address: SocketAddr) -> bool {
    let host = text.rsplit_once(':').map_or(text, |(host, _)| host);
    address.ip().is_loopback() && host != "localhost" && text.parse::<SocketAddr>().is_err()
}

/// The addresses without repeats, and without those a wildcard already takes.
///
/// `0.0.0.0:8443,10.0.0.5:8443` is one listener. Opening both is an "address in
/// use" about this process itself.
fn distinct(addresses: &[SocketAddr]) -> Vec<SocketAddr> {
    let taken_by = |wildcard: &SocketAddr, other: &SocketAddr| {
        wildcard.ip().is_unspecified()
            && wildcard.port() == other.port()
            // `[::]` takes IPv4 with it: see `socket`.
            && (wildcard.is_ipv6() || other.is_ipv4())
    };
    let mut kept: Vec<SocketAddr> = Vec::new();
    for address in addresses {
        let covered = addresses
            .iter()
            .any(|other| other != address && taken_by(other, address));
        if !covered && !kept.contains(address) {
            kept.push(*address);
        }
    }
    kept
}

/// The loopback address to add, when none of `addresses` answers there.
///
/// On the first one's port, which is the port every other setting names. None
/// for port 0: a port the kernel picks is one nobody here was told.
fn loopback_beside(addresses: &[SocketAddr]) -> Option<SocketAddr> {
    let covered = addresses.iter().any(|a| {
        a.ip().is_unspecified()
            || a.ip() == IpAddr::V4(Ipv4Addr::LOCALHOST)
            || a.ip() == IpAddr::V6(std::net::Ipv6Addr::LOCALHOST)
    });
    let port = addresses.first()?.port();
    (!covered && port != 0).then(|| SocketAddr::from((Ipv4Addr::LOCALHOST, port)))
}

/// Bind one address, including one this machine does not hold yet.
///
/// A control plane's shared address is on one replica at a time, and a lease
/// can arrive after this process does. Refusing either would leave a standby
/// that cannot start, or an API that is down for as long as DHCP is — so the
/// socket waits for the address instead, and the log says that it is waiting.
fn bind(address: SocketAddr) -> io::Result<TcpListener> {
    match socket(address, false) {
        Err(error) if error.kind() == io::ErrorKind::AddrNotAvailable => {
            let listener = socket(address, true)?;
            tracing::warn!(
                %address,
                "this machine does not hold that address: nothing reaches the API there until it does"
            );
            Ok(listener)
        }
        other => other,
    }
}

fn socket(address: SocketAddr, before_it_exists: bool) -> io::Result<TcpListener> {
    use socket2::{Domain, Protocol, Socket, Type};
    let socket = Socket::new(
        Domain::for_address(address),
        Type::STREAM,
        Some(Protocol::TCP),
    )?;
    // What tokio's own bind does, so a restart does not wait out TIME_WAIT.
    socket.set_reuse_address(true)?;
    if address.is_ipv6() && address.ip().is_unspecified() {
        // Said rather than inherited from a sysctl: `distinct` counts on it.
        socket.set_only_v6(false)?;
    }
    if before_it_exists {
        match address {
            SocketAddr::V4(_) => socket.set_freebind(true)?,
            SocketAddr::V6(_) => socket.set_freebind_ipv6(true)?,
        }
    }
    socket.set_nonblocking(true)?;
    socket.bind(&address.into())?;
    socket.listen(1024)?;
    TcpListener::from_std(socket.into())
}

/// Serve `app` on every listener until `ending` resolves.
///
/// One router and one shutdown for all of them. The first listener to fail ends
/// the process with its error, for the reason [`open`] gives.
pub async fn serve(
    listeners: Vec<TcpListener>,
    app: Router,
    tls: Option<RustlsConfig>,
    ending: impl Future<Output = ()> + Send + 'static,
) -> Result<()> {
    let (stop, stopping) = watch::channel(false);
    tokio::spawn(async move {
        ending.await;
        let _ = stop.send(true);
    });
    let mut serving = JoinSet::new();
    for listener in listeners {
        let app = app.clone();
        let mut stopping = stopping.clone();
        let stopped = async move {
            let _ = stopping.wait_for(|stop| *stop).await;
        };
        match tls.clone() {
            None => {
                serving.spawn(async move {
                    axum::serve(listener, app)
                        .with_graceful_shutdown(stopped)
                        .await
                });
            }
            Some(config) => {
                let listener = listener.into_std()?;
                let handle = axum_server::Handle::new();
                let closing = handle.clone();
                tokio::spawn(async move {
                    stopped.await;
                    closing.graceful_shutdown(Some(SHUTDOWN_GRACE));
                });
                serving.spawn(async move {
                    axum_server::from_tcp_rustls(listener, config)
                        .handle(handle)
                        .serve(app.into_make_service())
                        .await
                });
            }
        }
    }
    while let Some(ended) = serving.join_next().await {
        ended.context("a listener panicked")??;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all(text: &[&str]) -> Vec<SocketAddr> {
        text.iter().map(|a| a.parse().unwrap()).collect()
    }

    /// A port nothing on this machine holds, on any address.
    fn free_port() -> u16 {
        std::net::TcpListener::bind("0.0.0.0:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
    }

    /// A name can have addresses that are not this machine's. 192.0.2.0/24 is
    /// nobody's.
    #[test]
    fn a_name_is_served_on_the_address_this_machine_holds() {
        let elsewhere: SocketAddr = "192.0.2.1:8443".parse().unwrap();
        let here: SocketAddr = "127.0.0.1:8443".parse().unwrap();
        assert_eq!(one_of(&[elsewhere, here]), Some(here));
        // Waited for, as any single address is.
        assert_eq!(one_of(&[elsewhere]), Some(elsewhere));
        assert_eq!(one_of(&[]), None);
    }

    /// The address towards the network, when this machine has one.
    fn towards_others() -> Option<SocketAddr> {
        let socket = std::net::UdpSocket::bind("0.0.0.0:0").unwrap();
        socket.connect("192.0.2.1:9").ok()?;
        Some(SocketAddr::new(socket.local_addr().unwrap().ip(), 8443))
    }

    /// `127.0.1.1 cell-1` in `/etc/hosts`, as Debian's installer writes it.
    #[test]
    fn a_name_is_served_where_others_reach_it_before_loopback() {
        let own_name: SocketAddr = "127.0.1.1:8443".parse().unwrap();
        assert_eq!(one_of(&[own_name]), Some(own_name));
        let Some(reached) = towards_others() else {
            println!("skipped: this machine has no route to anywhere");
            return;
        };
        assert_eq!(one_of(&[own_name, reached]), Some(reached));
    }

    #[test]
    fn a_name_that_is_loopback_alone_is_told_apart() {
        let loopback: SocketAddr = "127.0.1.1:8443".parse().unwrap();
        assert!(stays_here("cell-1:8443", loopback));
        assert!(!stays_here("localhost:8443", loopback));
        assert!(!stays_here("127.0.1.1:8443", loopback));
        assert!(!stays_here("[::1]:8443", "[::1]:8443".parse().unwrap()));
        assert!(!stays_here("cell-1:8443", "10.0.0.5:8443".parse().unwrap()));
    }

    #[test]
    fn loopback_is_added_exactly_when_nothing_stated_covers_it() {
        for (stated, added) in [
            (&["10.0.0.5:8443"][..], Some("127.0.0.1:8443")),
            (&["203.0.113.5:443", "10.0.0.5:8443"], Some("127.0.0.1:443")),
            (&["127.0.0.1:8443"], None),
            (&["[::1]:8443"], None),
            (&["0.0.0.0:8443"], None),
            (&["[::]:8443"], None),
            (&["10.0.0.5:443", "127.0.0.1:8443"], None),
            (&["10.0.0.5:0"], None),
        ] {
            assert_eq!(
                loopback_beside(&all(stated)),
                added.map(|a| a.parse().unwrap()),
                "{stated:?}"
            );
        }
    }

    #[test]
    fn a_wildcard_takes_the_addresses_it_covers() {
        assert_eq!(
            distinct(&all(&["10.0.0.5:8443", "0.0.0.0:8443", "10.0.0.5:443"])),
            all(&["0.0.0.0:8443", "10.0.0.5:443"])
        );
        assert_eq!(
            distinct(&all(&["10.0.0.5:8443", "10.0.0.5:8443"])),
            all(&["10.0.0.5:8443"])
        );
        assert_eq!(
            distinct(&all(&["[::]:8443", "10.0.0.5:8443"])),
            all(&["[::]:8443"])
        );
        // An IPv4 wildcard leaves IPv6 to whoever states it.
        assert_eq!(
            distinct(&all(&["0.0.0.0:8443", "[fd00::5]:8443"])),
            all(&["0.0.0.0:8443", "[fd00::5]:8443"])
        );
    }

    #[tokio::test]
    async fn an_address_somebody_else_holds_is_an_error_that_names_it() {
        let holder = std::net::TcpListener::bind("127.0.0.2:0").unwrap();
        let taken = holder.local_addr().unwrap().to_string();
        let why = open(std::slice::from_ref(&taken)).await.unwrap_err();
        assert!(why.to_string().contains(&taken), "{why:#}");
    }

    /// Nobody asked for loopback, so somebody else having it stops nothing.
    #[tokio::test]
    async fn a_proxy_on_loopback_does_not_keep_the_api_down() {
        let port = free_port();
        let _proxy = std::net::TcpListener::bind(("127.0.0.1", port)).unwrap();
        let listeners = open(&[format!("127.0.0.2:{port}")]).await.unwrap();
        assert_eq!(listeners.len(), 1);
    }

    /// The shared address of a replicated control plane, on the replica that
    /// does not have it.
    #[tokio::test]
    async fn an_address_that_is_not_here_yet_is_waited_for() {
        let port = free_port();
        let listeners = open(&[format!("192.0.2.77:{port}")]).await.unwrap();
        let bound: Vec<_> = listeners.iter().map(|l| l.local_addr().unwrap()).collect();
        assert_eq!(
            bound,
            all(&[&format!("192.0.2.77:{port}"), &format!("127.0.0.1:{port}")])
        );
    }

    #[tokio::test]
    async fn nothing_to_listen_on_is_an_error() {
        assert!(open(&[]).await.is_err());
        assert!(open(&[" ".into()]).await.is_err());
        assert!(open(&["8443".into()]).await.is_err());
    }
}
