//! What this node keeps free of its guests, beside the networks it is on: the addresses
//! it has to reach itself, and the ranges an operator reserved.
//!
//! A guest's network is a route in the node's own routing table. On a node that is its
//! guests' first hop that is the range of a subnet, on a fabric the address of one guest.
//! Either is closer than the default route. So a range with the cell's API in it, or the
//! store, a resolver or a Ceph monitor, would take the node off its control plane or its
//! storage, however far away they are.
//!
//! Both datapaths ask the same question of the same answer: [`Kept::in_the_way_of`].

use std::{
    collections::{BTreeMap, BTreeSet},
    net::{IpAddr, SocketAddr},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use velstra_cloud_fetch::Fetcher;
use velstra_cloud_model::{network::Cidr, public::NEXT_HOP_V4};

use crate::{hostguard::resolve, localnet::With};

/// The port of a Ceph monitor that names none.
const MONITOR: u16 = 6789;
const DNS: u16 = 53;

/// What a node is for all of its guests. No project may take these over.
const TOWARDS_GUESTS: [(IpAddr, &str); 2] = [
    (IpAddr::V4(crate::metadata::ADDRESS), "the metadata service"),
    (IpAddr::V4(NEXT_HOP_V4), "the next hop of public addresses"),
];

/// What this node was told when it started.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Told {
    /// What it talks to, as `host:port`. The API, the store and the other machines of
    /// the cell are not here: [`crate::hostguard`] looks for those.
    pub endpoints: Vec<String>,
    /// Files with `nameserver` lines.
    pub resolv_confs: Vec<PathBuf>,
    /// Files with a `mon_host`.
    pub ceph_confs: Vec<PathBuf>,
    /// Ranges no guest of this cell may have.
    pub reserved: Vec<Cidr>,
}

/// The same with the addresses behind the names, looked at again with every pass.
#[derive(Debug, Default)]
pub struct Keeping {
    told: Told,
    seen: Mutex<Seen>,
}

#[derive(Clone, Debug, Default)]
struct Seen {
    /// The endpoints each file named when it could last be read.
    named: BTreeMap<PathBuf, Vec<String>>,
    /// Where each endpoint led when its name last resolved.
    found: BTreeMap<String, Vec<IpAddr>>,
}

/// What is kept free now.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Kept {
    /// An address, and what this node reaches there.
    pub needed: Vec<(IpAddr, String)>,
    pub reserved: Vec<Cidr>,
}

impl Kept {
    /// The first thing kept free that this range of a guest overlaps. The one judgement
    /// for both datapaths: a subnet on a first hop, one address on a fabric.
    pub fn in_the_way_of(&self, range: &Cidr) -> Option<With> {
        let reserved = || self.reserved.iter().find(|r| r.overlaps(range));
        self.needed_in(range)
            .or_else(|| reserved().map(|r| With::Reserved(*r)))
    }

    /// The first address in this range that the node needs itself.
    pub fn needed_in(&self, range: &Cidr) -> Option<With> {
        let needed = self.needed.iter().map(|(at, what)| (*at, what.as_str()));
        needed
            .chain(TOWARDS_GUESTS)
            .find(|(at, _)| range.contains(*at))
            .map(|(at, what)| With::Needed(at, what.to_string()))
    }

    /// What is at this address, in words for the log of this machine.
    fn what_is_at(&self, ip: IpAddr) -> Option<String> {
        self.in_the_way_of(&Cidr::host(ip)).map(|with| match with {
            With::Needed(_, what) => what,
            other => format!("{other:?}"),
        })
    }

    /// All of it as ranges, for the node's own report.
    pub fn ranges(&self) -> impl Iterator<Item = Cidr> + '_ {
        let needed = self.needed.iter().map(|(at, _)| Cidr::host(*at));
        needed.chain(self.reserved.iter().copied())
    }
}

/// Let no image come from what a node keeps free, which looks for that with its passes.
pub fn keeping_off(fetcher: Fetcher, keeping: Arc<Keeping>) -> Fetcher {
    fetcher.keeping_off(move |ip| {
        let found = keeping.now().what_is_at(ip);
        std::future::ready(Ok(found))
    })
}

/// The same for an agent that does not look otherwise.
pub fn keeping_off_and_looking(fetcher: Fetcher, told: Told) -> Fetcher {
    let keeping = Arc::new(Keeping::new(told));
    fetcher.keeping_off(move |ip| {
        let keeping = keeping.clone();
        async move {
            keeping.look(&BTreeMap::new()).await;
            Ok(keeping.now().what_is_at(ip))
        }
    })
}

impl Keeping {
    pub fn new(told: Told) -> Self {
        Self {
            told,
            seen: Mutex::default(),
        }
    }

    fn seen(&self) -> std::sync::MutexGuard<'_, Seen> {
        self.seen.lock().expect("never poisoned")
    }

    pub fn now(&self) -> Kept {
        let mut needed = Vec::new();
        for (what, at) in &self.seen().found {
            let far = at
                .iter()
                .filter(|a| !a.is_loopback() && !a.is_unspecified());
            needed.extend(far.map(|at| (*at, what.clone())));
        }
        Kept {
            needed,
            reserved: self.told.reserved.clone(),
        }
    }

    /// Look again. `cell` is where the machines of the cell are. A name that does not
    /// resolve and a file that cannot be read leave what they said last time.
    pub async fn look(&self, cell: &BTreeMap<String, Vec<SocketAddr>>) {
        let before = self.seen().clone();
        let named = self.read(before.named).await;
        let endpoints: BTreeSet<&String> = self
            .told
            .endpoints
            .iter()
            .chain(named.values().flatten())
            .collect();
        let asked = endpoints.into_iter().map(async |endpoint| {
            let found = match resolve(endpoint).await {
                Some(found) => addresses(&found),
                None => before.found.get(endpoint).cloned().unwrap_or_default(),
            };
            (endpoint.clone(), found)
        });
        let mut found: BTreeMap<_, _> =
            futures::future::join_all(asked).await.into_iter().collect();
        found.extend(cell.iter().map(|(what, at)| (what.clone(), addresses(at))));
        *self.seen() = Seen { named, found };
    }

    async fn read(
        &self,
        mut before: BTreeMap<PathBuf, Vec<String>>,
    ) -> BTreeMap<PathBuf, Vec<String>> {
        type Reader = fn(&str) -> Vec<String>;
        let resolvers = self.told.resolv_confs.iter();
        let monitors = self.told.ceph_confs.iter();
        let files = resolvers
            .map(|path| (path, resolvers_in as Reader))
            .chain(monitors.map(|path| (path, monitors_in as Reader)));
        let mut named = BTreeMap::new();
        for (path, endpoints_in) in files {
            let endpoints = match text_of(path).await {
                Some(text) => endpoints_in(&text),
                None => before.remove(path).unwrap_or_default(),
            };
            named.insert(path.clone(), endpoints);
        }
        named
    }
}

/// The text of a file, nothing for one that is not there, or `None` when nobody can say.
async fn text_of(path: &Path) -> Option<String> {
    match tokio::fs::read_to_string(path).await {
        Ok(text) => Some(text),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Some(String::new()),
        Err(error) => {
            tracing::warn!(path = %path.display(), %error, "cannot read which addresses this node needs; it keeps to the ones it knew");
            None
        }
    }
}

fn addresses(of: &[SocketAddr]) -> Vec<IpAddr> {
    let addresses: BTreeSet<IpAddr> = of.iter().map(SocketAddr::ip).collect();
    addresses.into_iter().collect()
}

fn resolvers_in(text: &str) -> Vec<String> {
    let resolvers = crate::dns::upstreams_from_resolv_conf(text);
    let endpoint = |at: IpAddr| SocketAddr::new(at, DNS).to_string();
    resolvers.into_iter().map(endpoint).collect()
}

/// The monitors a `ceph.conf` names, in any of the spellings Ceph reads:
/// `10.0.0.1, mon-b:6789` or `[v2:10.0.0.1:3300/0,v1:10.0.0.1:6789/0]`.
fn monitors_in(text: &str) -> Vec<String> {
    let mut found = BTreeSet::new();
    for line in text.lines() {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        if key.trim().replace([' ', '-'], "_") != "mon_host" {
            continue;
        }
        let value = value.split(['#', ';']).next().unwrap_or_default();
        let named = value.split(|c: char| c == ',' || c.is_whitespace());
        found.extend(named.filter_map(monitor));
    }
    found.into_iter().collect()
}

/// `host:port` of one monitor.
fn monitor(text: &str) -> Option<String> {
    let text = text.split('/').next()?;
    let versioned = |text: &str| -> Option<String> {
        let (version, rest) = text.trim_start_matches('[').split_once(':')?;
        matches!(version, "v1" | "v2" | "any").then(|| rest.to_string())
    };
    let host = versioned(text).unwrap_or_else(|| text.to_string());
    // The bracket that closes the list, and not the one of an IPv6 address.
    let host = match host.contains('[') {
        true => host.as_str(),
        false => host.trim_end_matches(']'),
    };
    (!host.is_empty()).then(|| with_port(host, MONITOR))
}

/// `host:port` of a host that may name its port, and may be an IPv6 address with or
/// without brackets.
pub fn with_port(host: &str, port: u16) -> String {
    if let Ok(at) = host.trim_matches(['[', ']']).parse::<IpAddr>() {
        return SocketAddr::new(at, port).to_string();
    }
    let named = host.rsplit_once(':').map(|(_, port)| port.parse::<u16>());
    match named {
        Some(Ok(_)) => host.to_string(),
        _ => format!("{host}:{port}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cidr(text: &str) -> Cidr {
        Cidr::parse(text).unwrap()
    }

    fn needed(keeping: &Keeping) -> Vec<String> {
        let now = keeping.now().needed;
        now.iter()
            .map(|(at, what)| format!("{at} {what}"))
            .collect()
    }

    #[test]
    fn a_range_is_in_the_way_of_what_is_in_it() {
        let kept = Kept {
            needed: vec![("10.1.0.7".parse().unwrap(), "etcd:2379".into())],
            reserved: vec![cidr("10.2.0.0/16"), cidr("fd00:2::/32")],
        };
        let hit = |range: &str| kept.in_the_way_of(&cidr(range));
        let store = With::Needed("10.1.0.7".parse().unwrap(), "etcd:2379".into());
        assert_eq!(hit("10.1.0.0/24"), Some(store.clone()));
        assert_eq!(hit("10.1.0.7/32"), Some(store));
        assert_eq!(hit("10.1.0.8/32"), None);
        assert_eq!(hit("10.1.1.0/24"), None);
        for inside_or_around in ["10.2.3.0/24", "10.2.3.4/32", "10.2.0.0/15"] {
            let reserved = Some(With::Reserved(cidr("10.2.0.0/16")));
            assert_eq!(hit(inside_or_around), reserved);
        }
        let reserved = Some(With::Reserved(cidr("fd00:2::/32")));
        assert_eq!(hit("fd00:2:1::/64"), reserved);
        assert_eq!(hit("fd00:3::/64"), None);
    }

    #[test]
    fn monitors_are_read_in_every_spelling() {
        let monitors = |value: &str| monitors_in(&format!("[global]\nfsid = 1\n{value}\n"));
        assert_eq!(
            monitors("mon_host = 10.0.0.1, mon-b:3300 mon-c # and no other"),
            ["10.0.0.1:6789", "mon-b:3300", "mon-c:6789"]
        );
        assert_eq!(
            monitors("\tmon host = [v2:10.0.0.1:3300/0,v1:10.0.0.1:6789/0] [v2:10.0.0.2:3300/0]"),
            ["10.0.0.1:3300", "10.0.0.1:6789", "10.0.0.2:3300"]
        );
        assert_eq!(
            monitors("mon_host = [v2:[fd00::1]:3300/0,v1:[fd00::1]:6789/0],fd00::2,[fd00::3]"),
            [
                "[fd00::1]:3300",
                "[fd00::1]:6789",
                "[fd00::2]:6789",
                "[fd00::3]:6789"
            ]
        );
        assert!(monitors("mon_host =").is_empty());
        assert!(monitors("mon_initial_members = a, b").is_empty());
    }

    /// Everything it was told, everything the files say, and the cell's machines; what
    /// is on this machine itself is in nobody's way.
    #[tokio::test]
    async fn it_knows_what_it_was_told_and_what_the_files_say() {
        let dir = tempfile::tempdir().unwrap();
        let (resolv, ceph) = (dir.path().join("resolv.conf"), dir.path().join("ceph.conf"));
        std::fs::write(&resolv, "nameserver 10.1.0.53\nnameserver 127.0.0.53\n").unwrap();
        std::fs::write(&ceph, "mon_host = 10.3.0.1\n").unwrap();
        let keeping = Keeping::new(Told {
            endpoints: vec!["10.4.0.1:50052".into(), "127.0.0.1:50052".into()],
            resolv_confs: vec![resolv.clone(), dir.path().join("none")],
            ceph_confs: vec![ceph.clone()],
            reserved: Vec::new(),
        });
        let api = (
            "api:8443".to_string(),
            vec!["10.5.0.1:8443".parse().unwrap()],
        );
        let cell = BTreeMap::from([api]);
        keeping.look(&cell).await;
        let all = [
            "10.1.0.53 10.1.0.53:53",
            "10.3.0.1 10.3.0.1:6789",
            "10.4.0.1 10.4.0.1:50052",
            "10.5.0.1 api:8443",
        ];
        assert_eq!(needed(&keeping), all);

        // Looked at again with every pass. A file that cannot be read says nothing new.
        std::fs::write(&resolv, "nameserver 10.1.0.54\n").unwrap();
        std::fs::remove_file(&ceph).unwrap();
        std::fs::create_dir(&ceph).unwrap();
        keeping.look(&cell).await;
        let mut now = all;
        now[0] = "10.1.0.54 10.1.0.54:53";
        assert_eq!(needed(&keeping), now);
        std::fs::remove_dir(&ceph).unwrap();
        keeping.look(&cell).await;
        assert!(!needed(&keeping).contains(&all[1].to_string()));
    }

    /// A name that does not resolve now leads where it led before, and one that never
    /// did keeps nothing free.
    #[tokio::test]
    async fn a_name_that_does_not_resolve_leads_where_it_did() {
        let gone = "store.velstra.invalid:2379".to_string();
        let keeping = Keeping::new(Told {
            endpoints: vec![gone.clone()],
            ..Default::default()
        });
        keeping.look(&BTreeMap::new()).await;
        assert!(needed(&keeping).is_empty());
        let before = vec!["10.1.0.7".parse().unwrap()];
        keeping.seen().found.insert(gone.clone(), before);
        keeping.look(&BTreeMap::new()).await;
        assert_eq!(needed(&keeping), [format!("10.1.0.7 {gone}")]);
    }

    /// Public addresses, so nothing but this keeps an image from coming from there.
    #[tokio::test]
    async fn no_image_comes_from_what_is_kept_free() {
        let told = || Told {
            endpoints: vec![
                "8.8.4.4:443".into(),
                "lost.velstra.invalid:443".into(),
                "1.0.0.1:443".into(),
            ],
            reserved: vec![cidr("9.9.9.0/24")],
            ..Told::default()
        };
        let keeping = Arc::new(Keeping::new(told()));
        keeping.look(&BTreeMap::new()).await;
        for fetcher in [
            keeping_off(Fetcher::new(vec![]), keeping),
            keeping_off_and_looking(Fetcher::new(vec![]), told()),
        ] {
            for (url, what) in [
                ("http://8.8.4.4:8080/image", "8.8.4.4:443"),
                ("http://[64:ff9b::808:404]/image", "8.8.4.4:443"),
                ("http://1.0.0.1/image", "1.0.0.1:443"),
                ("http://9.9.9.9/image", "Reserved"),
            ] {
                let failed = fetcher.open(url, 1).await.err().expect(url);
                assert!(failed.detail().contains(what), "{}", failed.detail());
            }
        }
    }
}
