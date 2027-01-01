//! [`FabricDatapath`] against a real fabric controller.
//!
//! The unit tests in `src/fabric.rs` ask whether a cloud rule becomes the right
//! fabric rule. This asks the only question they cannot: whether the fabric
//! accepts what this agent sends it. A schema is vendored from another
//! repository, and a copy that compiles is not a copy that is *right* about what
//! the far end expects.
//!
//! Skips loudly rather than failing when either half is missing — the fabric
//! controller has to be built, and creating a tap needs `CAP_NET_ADMIN`:
//!
//!     cargo build --manifest-path ../fabric/Cargo.toml
//!     unshare -Urn cargo test -p velstra-cloud-nodeagent --test fabric_datapath

mod common;
mod wires;

use std::{collections::BTreeMap, path::PathBuf, process::Child, sync::Arc, time::Duration};

use velstra_cloud_model::{
    access::Writer,
    loadbalancer::{Listener, LoadBalancerSpec, LoadBalancerStatus, Protocol as Service},
    network::Cidr,
    resources::{NetworkSpec, PortSpec, Resource},
    security::{Direction, PortRange, Protocol, ResolvedRule},
};
use velstra_cloud_nodeagent::{
    Agent, AgentConfig, Datapath, HostError,
    datapath::TapDatapath,
    fabric::{FabricDatapath, METADATA_ROUTE_METRIC, METADATA_ROUTE_PROTOCOL, Underlay, pb},
    fabric_agent::FabricAgent,
    keeping::{Keeping, Told},
};
use velstra_cloud_store::TypedStore;
use wires::{Host, NODE, in_a_namespace, run, site::*, tap_of};

const VNI: u32 = 5001;
const PORT: &str = "projects/p1/ports/web";

/// Fails when the SRv6 end-to-end case could not run at all, unless somebody
/// said that is fine.
///
/// The other skips in this file guard a *datapath* the unit tests in
/// `src/fabric.rs` already cover from the cloud side. SRv6 is different: the
/// config served back — with its derived service SIDs — is the fabric's own
/// logic, reachable only over gRPC, so there is no unit fallback for it. A CI
/// that never built the fabric would skip
/// [`a_node_that_states_a_locator_is_served_an_srv6_overlay`] and go green,
/// which looks exactly like a run that proved SRv6 works. This turns that into
/// one loud failure. Set `VELSTRA_FABRIC_OPTIONAL=1` to accept the gap
/// deliberately.
#[test]
fn the_srv6_overlay_was_actually_tested() {
    if controller_binary().is_some() {
        return;
    }
    assert!(
        std::env::var("VELSTRA_FABRIC_OPTIONAL").is_ok(),
        "the fabric controller is not built, so the SRv6 end-to-end case skipped \
         and nothing exercised the served SRv6 config or its derived SIDs. A green \
         run here would look identical to one that proved SRv6 works, which is why \
         this one is red. Build it (cargo build --manifest-path ../fabric/Cargo.toml), \
         or set VELSTRA_FABRIC_OPTIONAL=1 to accept the gap."
    );
}

/// Set where a case that needs the fabric controller has to run.
const CONTROLLER: &str = "VELSTRA_FABRIC_REQUIRED";
/// Set where a case that makes taps has to run.
const TAPS: &str = "VELSTRA_NETNS_REQUIRED";

const NOT_BUILT: &str = "build the fabric controller first (cargo build in ../fabric)";
const NOT_UP: &str = "the fabric controller would not start on its ports";
const NO_TAPS: &str = "no CAP_NET_ADMIN here — run under `unshare -Urn`";

/// A case that cannot run says so, and fails where it has to run: a skipped test
/// prints `ok` like one that proved something.
fn skip(has_to_run: &str, why: &str) {
    assert!(
        std::env::var_os(has_to_run).is_none(),
        "{has_to_run} is set: {why}"
    );
    eprintln!("skipped: {why}");
}

fn controller_binary() -> Option<PathBuf> {
    for candidate in [
        "../../fabric/target/debug/velstra-controller",
        "../fabric/target/debug/velstra-controller",
    ] {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(candidate);
        if path.exists() {
            return Some(path);
        }
    }
    None
}

fn may_make_a_tap() -> bool {
    static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    // Parallel cases must not mistake another fixture's probe for missing
    // CAP_NET_ADMIN and silently skip their actual datapath assertions.
    let probe = format!(
        "vp{:08x}{:04x}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed) as u16
    );
    let made = std::process::Command::new("ip")
        .args(["tuntap", "add", "dev", &probe, "mode", "tap"])
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if made {
        let _ = std::process::Command::new("ip")
            .args(["tuntap", "del", "dev", &probe, "mode", "tap"])
            .status();
    }
    made
}

/// A controller that stops when it drops.
struct Fabric {
    child: Child,
    admin: String,
    /// The agent-facing channel. A node's *config* is served here, and that is
    /// where a host declaration has to end up to have meant anything.
    control: String,
}

impl Drop for Fabric {
    fn drop(&mut self) {
        let _ = self.child.kill();
        // Reaped, not just signalled: until the process is gone its listeners
        // are still bound, and the next fixture on these ports — the same test
        // run again straight away — found them taken.
        let _ = self.child.wait();
    }
}

/// Whether nothing is already listening here.
///
/// Checked before spawning, because the failure it prevents is silent: a
/// fixture whose port is taken does not fail to start — it connects to
/// whatever *is* there and tests against somebody else's state. That is either
/// a leftover controller from a killed run or another test binary using the
/// same number, and both should be loud.
///
/// It is only a first look, though: a port free now can be taken before the
/// controller binds it. [`listens_on`] is what proves the fixture got them.
fn port_is_free(port: u16) -> bool {
    std::net::TcpListener::bind(("127.0.0.1", port)).is_ok()
}

/// Whether process `pid` itself is the one listening on each of `ports` on
/// 127.0.0.1.
///
/// "Something answers on the port" is not the same question. When two runs of
/// this suite start at once — two checkouts on one machine — both see the
/// ports free, both spawn a controller, and the one that loses the bind either
/// exits or carries on without that listener. Its fixture still found a server
/// answering on its ports, the winner's, and went on to test somebody else's
/// fabric: it passed or failed by luck, and when it failed the failure looked
/// like a bug in whatever it happened to be asserting. So readiness asks the
/// kernel who owns each listener — the socket inodes in `/proc/net/tcp`
/// against the controller's own descriptors — rather than trusting whoever
/// answers.
fn listens_on(pid: u32, ports: &[u16]) -> bool {
    let Ok(table) = std::fs::read_to_string("/proc/net/tcp") else {
        return false;
    };
    let Ok(fds) = std::fs::read_dir(format!("/proc/{pid}/fd")) else {
        return false;
    };
    let sockets: std::collections::HashSet<String> = fds
        .flatten()
        .filter_map(|fd| std::fs::read_link(fd.path()).ok())
        .filter_map(|link| {
            let link = link.to_str()?;
            Some(link.strip_prefix("socket:[")?.strip_suffix(']')?.to_owned())
        })
        .collect();
    // The address column is the raw 32-bit value printed in hex, so it is in
    // host byte order.
    let loopback = u32::from_ne_bytes([127, 0, 0, 1]);
    const LISTEN: &str = "0A";
    ports.iter().all(|&port| {
        table.lines().skip(1).any(|line| {
            let fields: Vec<&str> = line.split_whitespace().collect();
            let (Some(local), Some(state), Some(inode)) =
                (fields.get(1), fields.get(3), fields.get(9))
            else {
                return false;
            };
            let Some((addr, p)) = local.split_once(':') else {
                return false;
            };
            u32::from_str_radix(addr, 16) == Ok(loopback)
                && u16::from_str_radix(p, 16) == Ok(port)
                && *state == LISTEN
                && sockets.contains(*inode)
        })
    })
}

impl Fabric {
    /// The ports this crate's fabric fixtures use.
    ///
    /// **Below 32768, deliberately.** These numbers used to be 50900–50999,
    /// which sits *inside* the range the kernel hands out on its own
    /// (`net.ipv4.ip_local_port_range`, 32768–60999 on a stock Linux). So any
    /// other process on the machine that opened an outbound connection — or
    /// any of the many fixtures in this workspace that bind port 0 — could be
    /// given one of these by the kernel, and then this fixture failed. It
    /// failed *loudly*, which is what `port_is_free` is for, but the collision
    /// was self-inflicted: a range nothing auto-assigns cannot be taken from
    /// under a fixture. Seen in CI on a run that changed nothing near the
    /// fabric.
    ///
    /// **20900–20949 belongs to `velstra-cloud-nodeagent`.** The controller
    /// crate has 20950–20999, and the two must not overlap: `cargo test`
    /// runs test *binaries* concurrently, so a fixture here and one there can
    /// be starting at the same moment. When they picked the same port, the
    /// second one did not fail — it connected to the first one's controller and
    /// found somebody else's fabric already in it. That produced three
    /// different intermittent failures in three different files, each looking
    /// like a bug in whatever it happened to hit:
    ///
    /// * a network whose address was "already allocated",
    /// * an SRv6 endpoint that was not served,
    /// * a floating IP that had not appeared.
    ///
    /// `port_is_free` below is what makes a future collision loud instead.
    async fn start(binary: &PathBuf) -> Option<Self> {
        Self::start_on(binary, 20901).await
    }

    /// Its own three ports, so two fixtures in one test binary do not race for
    /// a listener. A fixture that hard-codes one port is a fixture that passes
    /// alone and fails the moment a second test needs the same thing.
    ///
    /// The directory below is per-fixture for the same reason, and it is worth
    /// being honest about what that did **not** fix. This suite fails
    /// intermittently, and a shared directory looked like the culprit — it was
    /// not: the controller is started without `--raft-dir`, so its state is in
    /// memory and this directory is never passed to it at all. What it was is
    /// in [`listens_on`] (a fixture testing a fabric that was not its own) and
    /// in [`Fabric::served_with`] (a node's config read before it was derived).
    async fn start_on(binary: &PathBuf, base: u16) -> Option<Self> {
        // `lo` is down in a fresh network namespace, and the controller and this
        // test talk to each other over it.
        let _ = std::process::Command::new("ip")
            .args(["link", "set", "lo", "up"])
            .status();
        let dir = std::env::temp_dir().join(format!("velstra-fab-{}-{base}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).ok()?;
        let (listen, admin, raft) = (base, base + 1, base + 2);
        for port in [listen, admin, raft] {
            assert!(
                port_is_free(port),
                "127.0.0.1:{port} is already listening. This fixture would connect to it and \
                 test against somebody else's fabric — which is how an intermittent failure \
                 that looks like a bug in the code under test is really a port collision. \
                 Kill the leftover controller, or give this fixture a port nothing else uses."
            );
        }
        let stderr_path = dir.join("controller.stderr");
        let stderr = std::fs::File::create(&stderr_path).ok()?;
        let child = std::process::Command::new(binary)
            .args([
                "serve",
                "--node-id",
                "1",
                "--peer",
                &format!("1=127.0.0.1:{raft}"),
                "--bootstrap",
                "--listen",
                &format!("127.0.0.1:{listen}"),
                "--admin-listen",
                &format!("127.0.0.1:{admin}"),
                "--raft-listen",
                &format!("127.0.0.1:{raft}"),
            ])
            .stdout(std::process::Stdio::null())
            .stderr(stderr)
            .spawn()
            .ok()?;
        let mut me = Self {
            child,
            admin: format!("http://127.0.0.1:{admin}"),
            control: format!("http://127.0.0.1:{listen}"),
        };
        // Waited for by asking it something, not by sleeping: a fixture that
        // sleeps is a fixture that is flaky on a busy machine. Ready means this
        // child holds all three listeners — not merely that something answers
        // on them, see `listens_on` — and leads, so it takes a write.
        let ports = [listen, admin, raft];
        for _ in 0..80 {
            if let Ok(Some(status)) = me.child.try_wait() {
                let details = std::fs::read_to_string(&stderr_path).unwrap_or_default();
                panic!("fabric controller exited during startup ({status}): {details}");
            }
            if listens_on(me.child.id(), &ports) && me.leads().await {
                return Some(me);
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let details = std::fs::read_to_string(&stderr_path).unwrap_or_default();
        panic!(
            "fabric controller did not become ready (holds its own listeners on {ports:?}: {}): \
             {details}",
            listens_on(me.child.id(), &ports)
        );
    }

    /// Whether this controller is the Raft leader, so a write to it is taken
    /// rather than redirected.
    async fn leads(&self) -> bool {
        let Ok(mut client) = self.client().await else {
            return false;
        };
        client
            .get_leader(pb::LeaderRequest {})
            .await
            .is_ok_and(|r| r.into_inner().leader)
    }

    /// This node's config stream, asked for again while the controller is not ready.
    ///
    /// Right after its start a controller gives out nothing until it knows that
    /// what it has is current, and says `Unavailable`. An agent asks again then.
    /// Any other refusal is an answer.
    async fn watch(&self, node: &str) -> tonic::Streaming<pb::NodeConfig> {
        let mut control = self.control().await.expect("the agent-facing channel");
        let ask = async {
            loop {
                let request = pb::NodeRequest {
                    node_id: node.into(),
                    has_config: false,
                };
                match control.watch_config(request).await {
                    Ok(stream) => return stream.into_inner(),
                    Err(status) if status.code() == tonic::Code::Unavailable => {
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                    Err(status) => panic!("watching the config of {node}: {status}"),
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(15), ask)
            .await
            .unwrap_or_else(|_| panic!("the controller was not ready for {node} in time"))
    }

    /// The config `node` is served, once it reflects the port on `tap`.
    ///
    /// Not asked once, straight after the write: in cluster mode the fabric
    /// acknowledges a write when Raft has applied it to the topology, and a
    /// node's served config is re-derived from that topology *afterwards*, by
    /// the task the apply notification wakes. A read in between is served the
    /// config from before the write — for an SRv6 host, its endpoint with no
    /// SIDs yet, which looked exactly like the fabric not deriving them. Agents
    /// are not exposed to this: they watch their config and take each version
    /// as it is derived. So does this — the same stream, waited on until the
    /// port is in it.
    ///
    /// The port's interface is the condition because it says only that the
    /// write was derived, and nothing about what the caller then asserts: the
    /// derivation that adds it is the one that adds everything else the port
    /// brings.
    async fn served_with(&self, node: &str, tap: &str) -> pb::NodeConfig {
        let mut stream = self.watch(node).await;
        let mut last = None;
        let derived = tokio::time::timeout(Duration::from_secs(10), async {
            while let Some(config) = stream.message().await.expect("this node's config stream") {
                if config.interfaces.iter().any(|i| i.name == tap) {
                    return Some(config);
                }
                last = Some(config);
            }
            None
        })
        .await;
        match derived {
            Ok(Some(config)) => config,
            Ok(None) => {
                panic!("the config stream for {node} ended before {tap} was in it: {last:?}")
            }
            Err(_) => panic!("{node} was not served a config with {tap} within 10 s: {last:?}"),
        }
    }

    async fn client(
        &self,
    ) -> Result<
        pb::velstra_orchestrator_client::VelstraOrchestratorClient<tonic::transport::Channel>,
        tonic::transport::Error,
    > {
        pb::velstra_orchestrator_client::VelstraOrchestratorClient::connect(self.admin.clone())
            .await
    }

    async fn control(
        &self,
    ) -> Result<
        pb::velstra_control_client::VelstraControlClient<tonic::transport::Channel>,
        tonic::transport::Error,
    > {
        pb::velstra_control_client::VelstraControlClient::connect(self.control.clone()).await
    }
}

fn rule(protocol: Protocol, from: u16, to: u16) -> ResolvedRule {
    ResolvedRule {
        direction: Direction::Ingress,
        protocol,
        ports: Some(PortRange { from, to }),
        remote: "10.20.0.0/24".into(),
    }
}

#[tokio::test]
async fn a_port_with_rules_reaches_the_fabric() {
    let Some(binary) = controller_binary() else {
        skip(CONTROLLER, NOT_BUILT);
        return;
    };
    if !may_make_a_tap() {
        skip(TAPS, NO_TAPS);
        return;
    }
    let Some(fabric) = Fabric::start(&binary).await else {
        skip(CONTROLLER, NOT_UP);
        return;
    };
    let mut client = fabric.client().await.expect("a client");

    // The one thing a node cannot state: a network is a cell-wide fact, not a
    // fact about any machine. In a real cell something above the nodes mirrors
    // it; here the test plays that part, which is exactly the gap it documents.
    client
        .add_network(pb::NetworkSpec {
            vni: VNI,
            name: "blue".into(),
            subnet: "10.20.0.0/24".into(),
            default_action: pb::Action::Drop as i32,
            drop_icmp: false,
            inbound_default: pb::InboundDefault::Unspecified as i32,
            strict_link_local: false,
        })
        .await
        .expect("declaring the network");

    let underlay = Underlay {
        vtep: "127.0.0.1".into(),
        iface: "lo".into(),
        mac: "02:00:00:00:00:01".into(),
        mtu: 1450,
        srv6_locator: None,
    };
    let datapath = FabricDatapath::new(
        TapDatapath::new("vt", None),
        &fabric.admin,
        "node-a",
        underlay,
    );

    // Built field by field, with **no** `..Default::default()`. A fixture that
    // leaves a field at its default cannot tell "it travelled" from "nothing was
    // there to travel", and every assertion about that field then passes for the
    // wrong reason. The destructuring below is the other half: adding a field to
    // `PortSpec` is a compile error here until somebody says where it goes.
    let spec = PortSpec {
        network: "projects/p1/networks/n1".into(),
        subnet: "projects/p1/subnets/s1".into(),
        node: Some("node-a".into()),
        address: Some("10.20.0.7".into()),
        mac: Some("02:ab:cd:ef:00:07".into()),
        security_groups: vec!["projects/p1/security-groups/web".into()],
        // Carried all the way down to the datapath and, until this was fixed,
        // dropped there — the tap datapath refuses a ceiling it cannot enforce
        // and says so, and this one, which can, silently ignored it.
        rate_limit_mbit: Some(250),
    };
    {
        // Where each field goes. Not a check that runs — a decision that cannot
        // be skipped, because the pattern has no `..` and the compiler will not
        // let a new field past it unnamed.
        //
        // This is the guard that was missing when `rate_limit_mbit` was carried
        // all the way here and dropped: everything else about the port arrived,
        // so nothing looked wrong.
        let PortSpec {
            network,
            subnet,
            node,
            address,
            mac,
            security_groups,
            rate_limit_mbit,
        } = &spec;
        // Deliberately **not** sent: the fabric is told the VNI, and a resource
        // name means nothing to it.
        let _ = network;
        // Deliberately not sent: the subnet is how *this* side decided the
        // address; the fabric is told the address itself.
        let _ = subnet;
        // Deliberately not sent: which node holds the port is what makes this
        // agent the one programming it, not something the request carries — the
        // host it declares is its own.
        let _ = node;
        // Sent, and asserted above, every one of them.
        assert!(address.is_some() && mac.is_some());
        assert!(!security_groups.is_empty());
        assert!(rate_limit_mbit.is_some());
    }
    let network = NetworkSpec {
        host_bridge: String::new(),
        vni: VNI,
        mtu: 1450,
        external: false,
        announce: Default::default(),
    };
    let rules = vec![
        rule(Protocol::Tcp, 443, 443),
        rule(Protocol::Tcp, 8000, 8001),
    ];

    let tap = datapath
        .program(PORT, &spec, &network, &rules)
        .await
        .expect("programming a port with rules");
    assert!(tap.starts_with("vt"), "{tap}");

    // What the fabric actually holds, asked of the fabric.
    let ports = client
        .list_ports(pb::ListPortsRequest {})
        .await
        .expect("listing ports")
        .into_inner()
        .ports;
    let mine = ports
        .iter()
        .find(|p| p.tap == tap)
        .expect("the fabric does not have the port this agent just created");
    let fabric_port_id = mine.id.clone();
    assert_eq!(mine.vni, VNI);
    assert_eq!(
        mine.ip, "10.20.0.7",
        "the platform's address did not arrive"
    );
    assert_eq!(
        mine.mac, "02:ab:cd:ef:00:07",
        "the platform's MAC did not arrive, so port security would drop every frame"
    );
    assert_eq!(
        mine.host, "node-a",
        "the host this agent declared is not the one it used"
    );
    assert_eq!(
        mine.rate_limit_mbit,
        Some(250),
        "the send ceiling never reached the fabric, so one guest can take the node's network"
    );

    // The underlay MTU, read back where it actually matters: the config this
    // node is served. The fabric derives the overlay MTU and the MSS clamp from
    // it and reads an absent one as 1500 — so a node on a 1450-byte underlay
    // (every guest-in-a-guest cloud) was clamping to a size its own path cannot
    // carry, and the symptom is large transfers that hang on some paths rather
    // than a network that is visibly broken.
    let config = fabric.served_with("node-a", &tap).await;
    assert_eq!(
        config.overlay.as_ref().map(|o| o.underlay_mtu),
        Some(1450),
        "this node's real underlay MTU never reached the config it is served"
    );

    let groups = client
        .list_security_groups(pb::ListSecurityGroupsRequest {})
        .await
        .expect("listing groups")
        .into_inner()
        .groups;
    let group = groups
        .iter()
        .find(|g| g.name == format!("cloud:{PORT}"))
        .expect("the port's rules never reached the fabric");
    // Three tenant rules plus the DHCP bootstrap allowance.
    assert_eq!(group.rules.len(), 4, "{:?}", group.rules);
    let mut ports_allowed: Vec<u32> = group.rules.iter().map(|r| r.port).collect();
    ports_allowed.sort_unstable();
    assert_eq!(ports_allowed, vec![68, 443, 8000, 8001]);
    assert_eq!(
        group.default_action,
        pb::Action::Pass as i32,
        "guest-originated traffic must pass by default"
    );
    assert!(
        group.egress_default_drop,
        "unsolicited guest ingress must be denied"
    );

    // Restating is what keeps a port current as its groups' members come and go.
    // It used to be refused, which left that inexpressible.
    let fewer = vec![rule(Protocol::Tcp, 443, 443)];
    datapath
        .program(PORT, &spec, &network, &fewer)
        .await
        .expect("restating the port's rules");
    let groups = client
        .list_security_groups(pb::ListSecurityGroupsRequest {})
        .await
        .expect("listing groups")
        .into_inner()
        .groups;
    let group = groups
        .iter()
        .find(|g| g.name == format!("cloud:{PORT}"))
        .expect("the group vanished when it was restated");
    assert_eq!(
        group.rules.len(),
        2,
        "restating the rules did not replace them: {:?}",
        group.rules
    );

    // ---- and now the question the agent actually asks every pass ----------
    //
    // "Is this port still current?" The agent used to answer it by comparing
    // the rules the datapath *reported* with the ones it wanted. This datapath
    // cannot report them: it observes through the tap layer, which is programmed
    // with no rules on purpose because the fabric is what enforces them. So the
    // comparison was `[] == [something]` on every pass, for ever — and starting
    // a guest is gated on its ports being current, so an instance with any
    // security group never started on a real fabric.
    let observed = datapath.observe().await.expect("observing this machine");
    let mine = observed
        .get(PORT)
        .expect("the port this machine is carrying");
    assert!(
        mine.rules.is_empty(),
        "this datapath cannot report its rules, and a test that expected it to would be \
         testing a datapath that does not exist"
    );
    assert!(
        datapath.agrees(PORT, mine, &fewer),
        "the fabric holds exactly these rules and the datapath said otherwise"
    );

    // The range is the case a naive inverse could never get right: two rules in
    // become three out, so comparing what the fabric holds against what was
    // asked for has to happen in the fabric's vocabulary.
    datapath
        .program(PORT, &spec, &network, &rules)
        .await
        .expect("restating with a range");
    let observed = datapath.observe().await.expect("observing again");
    let mine = observed.get(PORT).expect("still carried");
    assert!(
        datapath.agrees(PORT, mine, &rules),
        "a rule carrying a port range never compares equal to the rules it became"
    );
    // And a different set is *not* agreed, or the answer would be worthless.
    assert!(
        !datapath.agrees(PORT, mine, &fewer),
        "this datapath agrees with anything"
    );

    // A tap is only half a fabric port. If the controller loses its half, the
    // node must report the port absent so the next reconciliation recreates it;
    // otherwise the guest remains Ready behind a wire that reaches nowhere.
    client
        .remove_port(pb::RemovePortRequest { id: fabric_port_id })
        .await
        .expect("removing only the fabric half");
    let observed = datapath
        .observe()
        .await
        .expect("observing after the fabric lost its port");
    assert!(
        !observed.contains_key(PORT),
        "a bare tap was reported as a programmed fabric port"
    );

    datapath
        .program(PORT, &spec, &network, &rules)
        .await
        .expect("recreating the missing fabric port");

    let _ = datapath.unprogram(PORT).await;
}

#[tokio::test]
async fn a_rule_the_fabric_cannot_key_leaves_no_port_behind() {
    // The refusal has to happen before anything is created. A port that exists
    // on the fabric with three of its four rules in force is open where its
    // author believes it is closed.
    if !may_make_a_tap() {
        skip(TAPS, NO_TAPS);
        return;
    }
    let datapath = FabricDatapath::new(
        TapDatapath::new("vy", None),
        // Deliberately unreachable: if the refusal did not come first, this
        // would fail with a connection error instead of the sentence about the
        // rule, and the test would still be red — but for the wrong reason.
        "http://127.0.0.1:1",
        "node-a",
        Underlay {
            vtep: "127.0.0.1".into(),
            iface: "lo".into(),
            mac: "02:00:00:00:00:01".into(),
            mtu: 1450,
            srv6_locator: None,
        },
    );
    let unsayable = ResolvedRule {
        direction: Direction::Ingress,
        protocol: Protocol::Any,
        ports: None,
        remote: "10.20.0.0/24".into(),
    };
    let why = datapath
        .program(
            "projects/p1/ports/wide",
            &PortSpec::default(),
            &NetworkSpec {
                host_bridge: String::new(),
                vni: VNI,
                mtu: 1450,
                external: false,
                announce: Default::default(),
            },
            &[unsayable],
        )
        .await
        .expect_err("a rule the fabric cannot key was accepted")
        .to_string();
    assert!(why.contains("every protocol"), "{why}");
    assert!(
        std::process::Command::new("ip")
            .args(["link", "show", "dev", "vywide"])
            .output()
            .map(|o| !o.status.success())
            .unwrap_or(true),
        "a refused port left a tap behind"
    );
}

/// On a fabric a guest's address is a route of the node, so it takes the node off
/// whatever it reaches there by its default route.
#[tokio::test]
async fn an_address_the_node_keeps_free_is_given_to_no_guest() {
    if !may_make_a_tap() {
        skip(TAPS, NO_TAPS);
        return;
    }
    let keeping = Arc::new(Keeping::new(Told {
        endpoints: vec!["10.66.0.7:2379".into()],
        reserved: vec![Cidr::parse("10.67.0.0/16").unwrap()],
        ..Default::default()
    }));
    keeping.look(&BTreeMap::new()).await;
    let datapath = FabricDatapath::new(
        TapDatapath::new("vk", None),
        // Unreachable, and asked only for a port that is not refused before.
        "http://127.0.0.1:1",
        "node-a",
        Underlay {
            vtep: "127.0.0.1".into(),
            iface: "lo".into(),
            mac: "02:00:00:00:00:01".into(),
            mtu: 1450,
            srv6_locator: None,
        },
    )
    .keeping_free(keeping);
    let network = NetworkSpec {
        vni: VNI,
        mtu: 1450,
        ..Default::default()
    };
    let refusal = async |address: &str| {
        let spec = PortSpec {
            address: Some(address.into()),
            ..Default::default()
        };
        let port = "projects/p1/ports/kept";
        let error = datapath.program(port, &spec, &network, &[]).await;
        error.unwrap_err().to_string()
    };
    let tap = || {
        let links = std::process::Command::new("ip")
            .args(["-o", "link"])
            .output();
        let links = String::from_utf8(links.unwrap().stdout).unwrap();
        let name = |line: &str| line.split(": ").nth(1).map(str::to_string);
        links.lines().filter_map(name).find(|n| n.starts_with("vk"))
    };
    for address in ["10.66.0.7", "10.67.3.4"] {
        let why = refusal(address).await;
        assert!(why.contains("Give the subnet another range"), "{why}");
        // A tenant reads this.
        assert!(!why.contains("2379") && !why.contains("/16"), "{why}");
        assert_eq!(tap(), None);
        // Before the guest leaves the machine it runs on.
        let spec = PortSpec {
            address: Some(address.into()),
            ..Default::default()
        };
        let port = "projects/p1/ports/kept";
        let arrival = datapath.prepare_incoming(port, &spec, &network, &[]).await;
        assert_eq!(arrival.unwrap_err().to_string(), why);
        assert_eq!(tap(), None);
    }
    let why = refusal("10.66.0.8").await;
    assert!(why.contains("reaching the fabric"), "{why}");

    // A guest that has the address already keeps it.
    let ip = |args: &str| {
        let done = std::process::Command::new("ip")
            .args(args.split(' '))
            .status();
        assert!(done.unwrap().success(), "ip {args}");
    };
    let tap = tap().expect("the port that was not refused has its tap");
    ip(&format!("link set {tap} up"));
    let (protocol, metric) = (METADATA_ROUTE_PROTOCOL, METADATA_ROUTE_METRIC);
    ip(&format!(
        "route add 10.66.0.7/32 dev {tap} proto {protocol} metric {metric}"
    ));
    let why = refusal("10.66.0.7").await;
    ip(&format!("link del {tap}"));
    assert!(why.contains("reaching the fabric"), "{why}");
}

/// A member of a balancer is asked on the wire of its guest, by the route the agent
/// makes for it, and the answer comes back.
#[tokio::test]
async fn a_member_on_a_fabric_is_asked_on_its_own_wire() {
    let Some(binary) = controller_binary() else {
        skip(CONTROLLER, NOT_BUILT);
        return;
    };
    if !in_a_namespace("a_member_on_a_fabric_is_asked_on_its_own_wire") {
        return;
    }
    const ADDRESS: &str = "10.0.0.5";
    let site = Site::new().await;
    let fabric = Fabric::start_on(&binary, 20931).await.expect("a fabric");
    let network: Resource<NetworkSpec, velstra_cloud_model::resources::NetworkStatus> =
        TypedStore::new(site.store.clone(), common::CELL, "networks")
            .get(V4.network)
            .await
            .unwrap()
            .unwrap();
    let declared = pb::NetworkSpec {
        vni: network.spec.vni,
        name: "blue".into(),
        subnet: "10.0.0.0/24".into(),
        default_action: pb::Action::Drop as i32,
        drop_icmp: false,
        inbound_default: pb::InboundDefault::Unspecified as i32,
        strict_link_local: false,
    };
    let mut client = fabric.client().await.unwrap();
    client.add_network(declared).await.unwrap();

    let web = site.plug(V4, WEB_GUEST, WEB, ADDRESS, &[]).await;
    web.run(&format!(
        "ip addr add {ADDRESS}/24 dev eth0; ip route add default dev eth0"
    ));
    let spec = LoadBalancerSpec {
        network: V4.network.into(),
        subnet: V4.name.into(),
        vip: Some("10.0.0.9".into()),
        listeners: vec![Listener {
            protocol: Service::Tcp,
            port: 8443,
            member_port: 80,
        }],
        members: vec![WEB.into()],
        ..Default::default()
    };
    let name = common::meta("projects/p1/load-balancers/lb");
    TypedStore::new(site.store.clone(), common::CELL, "load-balancers")
        .create(
            &Resource::new(name, spec, LoadBalancerStatus::default()),
            &Writer::controller("test"),
        )
        .await
        .unwrap();

    let datapath = FabricDatapath::new(
        TapDatapath::new("vt", None),
        &fabric.admin,
        NODE,
        Underlay {
            vtep: "127.0.0.1".into(),
            iface: "lo".into(),
            mac: "02:00:00:00:00:01".into(),
            mtu: 1450,
            srv6_locator: None,
        },
    );
    let agent = Agent::reading(
        site.store.clone(),
        AgentConfig::new(NODE, common::REGION, common::CELL),
        Arc::new(site.vmm.clone()),
        Arc::new(datapath),
        Arc::new(common::ApiShaped::new(site.store.clone(), NODE)),
    );
    let answering = async || {
        let port = common::read_port(&site.store, WEB).await;
        println!("{:?}", port.status);
        port.status.answering
    };
    for _ in 0..3 {
        agent.resync().await;
    }
    assert_eq!(answering().await, [0u32; 0], "nothing listens in the guest");
    let route = wires::says(&format!("ip route get {ADDRESS}"));
    assert!(route.contains(&tap_of(WEB)), "{route}");

    // The same address on a machine beside the node, by a better route.
    let machine = Host::behind("mgmt0", "02:00:00:00:02:09");
    run(&format!(
        "ip link set mgmt0 up; ip route add {ADDRESS}/32 dev mgmt0 metric 1"
    ));
    machine.run(&format!(
        "ip addr add {ADDRESS}/24 dev eth0; ip route add default dev eth0"
    ));
    machine.serve(80);
    agent.resync().await;
    assert_eq!(answering().await, [0u32; 0], "the machine was asked");
    drop(machine);
    run("ip link del mgmt0 2>/dev/null || true");

    web.serve(80);
    agent.resync().await;
    assert_eq!(answering().await, [80]);
}

#[tokio::test]
async fn unprogramming_a_port_leaves_the_fabric_holding_nothing() {
    // The teardown half, which nothing asked the fabric about until now: the
    // one test that ran it ended with `let _ = datapath.unprogram(PORT).await`
    // and then looked at nothing, so it would have passed with the function
    // empty — and the function very nearly was. It removed the tap, asked for
    // the security group to go and threw the answer away, and never mentioned
    // the *port*. The fabric refuses to remove a group a port is still bound
    // to, so the discarded answer was always a refusal and both objects leaked:
    // an address and a MAC allocated for ever, on a host with no such device.
    //
    // Deliberately does not go through `program`, so it needs no `CAP_NET_ADMIN`
    // and runs wherever the fabric controller is built. What it sets up is
    // exactly what `program` leaves behind, and the tap name is the one `program`
    // would have derived — which is also the only handle `unprogram` has on the
    // fabric's port id.
    let Some(binary) = controller_binary() else {
        skip(CONTROLLER, NOT_BUILT);
        return;
    };
    let Some(fabric) = Fabric::start_on(&binary, 20911).await else {
        skip(CONTROLLER, NOT_UP);
        return;
    };
    let mut client = fabric.client().await.expect("a client");

    const VNI_2: u32 = 5002;
    client
        .add_network(pb::NetworkSpec {
            vni: VNI_2,
            name: "green".into(),
            subnet: "10.30.0.0/24".into(),
            default_action: pb::Action::Drop as i32,
            drop_icmp: false,
            inbound_default: pb::InboundDefault::Unspecified as i32,
            strict_link_local: false,
        })
        .await
        .expect("declaring the network");

    let taps = TapDatapath::new("vz", None);
    let tap = taps.tap_for(PORT);
    let group = format!("cloud:{PORT}");

    client
        .add_host(pb::HostSpec {
            id: "node-a".into(),
            vtep: "127.0.0.1".into(),
            underlay_iface: "lo".into(),
            underlay_mac: "02:00:00:00:00:01".into(),
            encap: 0,
            srv6_locator: String::new(),
            udp_port: 0,
            underlay_mtu: 0,
        })
        .await
        .expect("declaring the host");
    client
        .add_security_group(pb::SecurityGroupSpec {
            name: group.clone(),
            default_action: pb::Action::Drop as i32,
            egress_default_drop: false,
            drop_icmp: false,
            stateful: true,
            blocklist: Vec::new(),
            rules: Vec::new(),
            inbound_default: pb::InboundDefault::Unspecified as i32,
        })
        .await
        .expect("declaring the group");
    let info = client
        .create_port(pb::CreatePortRequest {
            network: VNI_2,
            host: "node-a".into(),
            tap: tap.clone(),
            ip: "10.30.0.9".into(),
            policy: None,
            mac: Some("02:ab:cd:ef:00:09".into()),
            security_group: None,
            router: false,
        })
        .await
        .expect("creating the port")
        .into_inner();
    client
        .bind_port_security_group(pb::BindPortSecurityGroupRequest {
            port_id: info.id.clone(),
            group: Some(group.clone()),
        })
        .await
        .expect("binding the group");

    let datapath = FabricDatapath::new(
        taps,
        &fabric.admin,
        "node-a",
        Underlay {
            vtep: "127.0.0.1".into(),
            iface: "lo".into(),
            mac: "02:00:00:00:00:01".into(),
            mtu: 1450,
            srv6_locator: None,
        },
    );
    datapath
        .unprogram(PORT)
        .await
        .expect("tearing a port down was refused");

    let ports = client
        .list_ports(pb::ListPortsRequest {})
        .await
        .expect("listing ports")
        .into_inner()
        .ports;
    assert!(
        !ports.iter().any(|p| p.tap == tap),
        "the fabric still holds the port, with its address and MAC allocated: {ports:?}"
    );
    let groups = client
        .list_security_groups(pb::ListSecurityGroupsRequest {})
        .await
        .expect("listing groups")
        .into_inner()
        .groups;
    assert!(
        !groups.iter().any(|g| g.name == group),
        "the port's rules outlived the port: {groups:?}"
    );

    // Asking twice is asking once. A teardown that failed on a port already
    // gone would be retried for ever by a level-triggered agent.
    datapath
        .unprogram(PORT)
        .await
        .expect("tearing down an already-torn-down port was an error");

    // A migration reuses the port identity and policy on another host. A late
    // source cleanup must preserve both, including the bound security group.
    client
        .add_host(pb::HostSpec {
            id: "node-b".into(),
            vtep: "127.0.0.2".into(),
            underlay_iface: "lo".into(),
            underlay_mac: "02:00:00:00:00:02".into(),
            encap: 0,
            srv6_locator: String::new(),
            udp_port: 0,
            underlay_mtu: 0,
        })
        .await
        .unwrap();
    client
        .add_security_group(pb::SecurityGroupSpec {
            name: group.clone(),
            default_action: pb::Action::Drop as i32,
            egress_default_drop: false,
            drop_icmp: false,
            stateful: true,
            blocklist: Vec::new(),
            rules: Vec::new(),
            inbound_default: pb::InboundDefault::Unspecified as i32,
        })
        .await
        .unwrap();
    let moved = client
        .create_port(pb::CreatePortRequest {
            network: VNI_2,
            host: "node-b".into(),
            tap: tap.clone(),
            ip: "10.30.0.9".into(),
            policy: None,
            mac: Some("02:ab:cd:ef:00:09".into()),
            security_group: None,
            router: false,
        })
        .await
        .unwrap()
        .into_inner();
    client
        .bind_port_security_group(pb::BindPortSecurityGroupRequest {
            port_id: moved.id.clone(),
            group: Some(group.clone()),
        })
        .await
        .unwrap();
    datapath
        .unprogram(PORT)
        .await
        .expect("source cleanup must preserve the destination policy");
    assert!(
        client
            .list_ports(pb::ListPortsRequest {})
            .await
            .unwrap()
            .into_inner()
            .ports
            .iter()
            .any(|p| p.id == moved.id)
    );
    assert!(
        client
            .list_security_groups(pb::ListSecurityGroupsRequest {})
            .await
            .unwrap()
            .into_inner()
            .groups
            .iter()
            .any(|g| g.name == group)
    );
}

/// A node that states an SRv6 locator is served an SRv6 overlay, end to end
/// through a real fabric controller.
///
/// The path this walks is the one that was previously impossible: the node agent
/// declares its wire family, the fabric stores it, and the config the node is
/// served back carries an SRv6 endpoint with derived service SIDs. Before this,
/// `NodeConfig` had no SRv6 message at all and the agent's own config conversion
/// hardcoded `srv6: None` on the way back in — so a fabric could not have served
/// an SRv6 config even if something had asked for one.
///
/// The two assertions that matter most are the negative ones. An SRv6 node must
/// get *no* VXLAN endpoint (two overlays at once is refused by the config's own
/// validation, so a node served both would fail to apply anything at all), and
/// its two service SIDs for one segment must differ (one SID means one behaviour;
/// equal SIDs would have every broadcast bridged to a single MAC).
#[tokio::test]
async fn a_node_that_states_a_locator_is_served_an_srv6_overlay() {
    let Some(binary) = controller_binary() else {
        skip(CONTROLLER, NOT_BUILT);
        return;
    };
    let Some(fabric) = Fabric::start_on(&binary, 20921).await else {
        skip(CONTROLLER, NOT_UP);
        return;
    };
    let mut client = fabric.client().await.expect("a client");

    const VNI: u32 = 5003;
    client
        .add_network(pb::NetworkSpec {
            vni: VNI,
            name: "srv6".into(),
            subnet: "10.40.0.0/24".into(),
            default_action: pb::Action::Drop as i32,
            drop_icmp: false,
            inbound_default: pb::InboundDefault::Unspecified as i32,
            strict_link_local: false,
        })
        .await
        .expect("declaring the network");

    // Exactly what `FabricDatapath::declare_host` sends for a node started with
    // `--fabric-srv6-locator`: the family follows the locator, never a separate
    // flag the two could disagree about.
    let underlay = Underlay {
        vtep: "127.0.0.1".into(),
        iface: "lo".into(),
        mac: "02:00:00:00:00:01".into(),
        mtu: 1450,
        srv6_locator: Some("fc00:0:7::/64".into()),
    };
    client
        .add_host(pb::HostSpec {
            id: "node-s".into(),
            vtep: underlay.vtep.clone(),
            underlay_iface: underlay.iface.clone(),
            underlay_mac: underlay.mac.clone(),
            encap: pb::Encap::Srv6 as i32,
            srv6_locator: underlay.srv6_locator.clone().unwrap_or_default(),
            udp_port: 0,
            underlay_mtu: underlay.mtu,
        })
        .await
        .expect("declaring the srv6 host");

    // A port is what makes the host *serve* the segment, and therefore what makes
    // it instantiate any SIDs at all.
    client
        .create_port(pb::CreatePortRequest {
            network: VNI,
            host: "node-s".into(),
            tap: "vs0".into(),
            ip: "10.40.0.9".into(),
            policy: None,
            mac: Some("02:ab:cd:ef:00:09".into()),
            security_group: None,
            router: false,
        })
        .await
        .expect("creating the port");

    let config = fabric.served_with("node-s", "vs0").await;

    let srv6 = config
        .srv6
        .as_ref()
        .expect("an srv6 host must be served an srv6 endpoint");
    // Derived from the locator, not stated anywhere: a peer computes the same
    // value from the same locator, which is what lets both ends agree with
    // nothing exchanged.
    assert_eq!(srv6.local_src, "fc00:0:7::");
    assert_eq!(srv6.underlay_iface, "lo");
    assert_eq!(srv6.underlay_mtu, 1450);

    assert!(
        config.overlay.is_none(),
        "an srv6 node must not also be served a VXLAN endpoint: the config refuses both at \
         once, so it would fail to apply anything at all"
    );

    // Both behaviours for the one segment served, on two distinct SIDs.
    let mut sids: Vec<(&str, u32, &str)> = config
        .srv6_local_sids
        .iter()
        .map(|ls| (ls.sid.as_str(), ls.vni, ls.behavior.as_str()))
        .collect();
    sids.sort_unstable();
    assert_eq!(sids.len(), 2, "{sids:?}");
    assert_eq!(sids[0].1, VNI);
    assert_eq!(sids[1].1, VNI);
    assert_ne!(
        sids[0].0, sids[1].0,
        "the unicast and flood SIDs of one segment must differ: RFC 9252 binds a SID to one \
         behaviour, and equal SIDs bridge every broadcast to a single MAC"
    );
    let behaviors: Vec<&str> = sids.iter().map(|s| s.2).collect();
    assert!(behaviors.contains(&"end.dt2u"), "{sids:?}");
    assert!(behaviors.contains(&"end.dt2m"), "{sids:?}");

    // A single-host fabric has nobody to talk to yet, and says so by omission
    // rather than by trusting the underlay: an empty peer set is fail-closed
    // decap, which is the correct state for a host no peer is sending to.
    assert!(srv6.peers.is_empty(), "{:?}", srv6.peers);
    assert!(config.srv6_routes.is_empty());
    assert!(config.srv6_floods.is_empty());
}

/// The configs a node is served from now on, as an agent sees them.
async fn every_config_of(
    fabric: &Fabric,
    node: &str,
) -> tokio::sync::mpsc::UnboundedReceiver<pb::NodeConfig> {
    let mut stream = fabric.watch(node).await;
    let (tell, configs) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Ok(Some(config)) = stream.message().await {
            if tell.send(config).is_err() {
                return;
            }
        }
    });
    configs
}

/// Wait for a config with this tap. Its rules come with it.
async fn comes_with_its_rules(
    configs: &mut tokio::sync::mpsc::UnboundedReceiver<pb::NodeConfig>,
    tap: &str,
) {
    let mut seen = 0;
    while let Ok(Some(config)) =
        tokio::time::timeout(Duration::from_millis(1500), configs.recv()).await
    {
        let Some(interface) = config.interfaces.iter().find(|i| i.name == tap) else {
            continue;
        };
        seen += 1;
        let policy = config
            .policies
            .iter()
            .find(|p| p.id == interface.policy)
            .expect("an interface without a policy");
        assert!(
            policy.egress_default_drop && policy.port_rules.iter().any(|r| r.port == 443),
            "config {}: {policy:?}",
            config.version
        );
    }
    assert!(seen > 0, "this node was never served the port");
}

/// Two nodes of one cell, and a port with a rule and a ceiling.
struct TwoNodes {
    fabric: Fabric,
    source: FabricDatapath,
    destination: FabricDatapath,
    spec: PortSpec,
    network: NetworkSpec,
    rules: Vec<ResolvedRule>,
}

impl TwoNodes {
    async fn new(base: u16, prefix: &str, address: &str) -> Option<Self> {
        let Some(binary) = controller_binary() else {
            skip(CONTROLLER, NOT_BUILT);
            return None;
        };
        if !may_make_a_tap() {
            skip(TAPS, NO_TAPS);
            return None;
        }
        let Some(fabric) = Fabric::start_on(&binary, base).await else {
            skip(CONTROLLER, NOT_UP);
            return None;
        };
        fabric
            .client()
            .await
            .expect("a client")
            .add_network(pb::NetworkSpec {
                vni: VNI,
                name: "blue".into(),
                subnet: "10.20.0.0/24".into(),
                default_action: pb::Action::Drop as i32,
                drop_icmp: false,
                inbound_default: pb::InboundDefault::Unspecified as i32,
                strict_link_local: false,
            })
            .await
            .expect("declaring the network");
        let node = |name: &str, last: u8| {
            FabricDatapath::new(
                TapDatapath::new(prefix, None),
                &fabric.admin,
                name,
                Underlay {
                    vtep: format!("127.0.0.{last}"),
                    iface: "lo".into(),
                    mac: format!("02:00:00:00:00:{last:02x}"),
                    mtu: 1450,
                    srv6_locator: None,
                },
            )
        };
        Some(Self {
            source: node("node-a", 1),
            destination: node("node-b", 2),
            fabric,
            spec: PortSpec {
                network: "projects/p1/networks/n1".into(),
                subnet: "projects/p1/subnets/s1".into(),
                node: Some("node-a".into()),
                address: Some(address.into()),
                mac: Some("02:ab:cd:ef:00:07".into()),
                security_groups: vec!["projects/p1/security-groups/web".into()],
                rate_limit_mbit: Some(250),
            },
            network: NetworkSpec {
                host_bridge: String::new(),
                vni: VNI,
                mtu: 1450,
                external: false,
                announce: Default::default(),
            },
            rules: vec![rule(Protocol::Tcp, 443, 443)],
        })
    }

    async fn ports(&self) -> Vec<pb::PortInfo> {
        self.fabric
            .client()
            .await
            .expect("a client")
            .list_ports(pb::ListPortsRequest {})
            .await
            .expect("listing ports")
            .into_inner()
            .ports
    }
}

/// A guest runs on its new node before anybody has written that down. Its port
/// comes with it then, as it is, and the source has not let go of anything.
#[tokio::test]
async fn a_port_moves_with_its_guest_and_keeps_its_rules() {
    let Some(cell) = TwoNodes::new(20931, "vm", "10.20.0.17").await else {
        return;
    };
    let (spec, network, rules) = (&cell.spec, &cell.network, &cell.rules);
    let tap = cell
        .source
        .program(PORT, spec, network, rules)
        .await
        .expect("programming the port on the source");
    let before = cell.ports().await;
    cell.destination
        .prepare_incoming(PORT, spec, network, rules)
        .await
        .expect("a wire for the receiver");
    assert_eq!(cell.ports().await, before, "moved before the guest arrived");

    // It has had no port yet. The first look of its agent makes it known, or
    // Fabric's agent there would get no config to watch.
    let carried = cell.destination.observe().await.expect("a first look");
    assert!(carried.is_empty(), "{carried:?}");
    let mut configs = every_config_of(&cell.fabric, "node-b").await;
    let is_here = (cell.destination)
        .take_over(PORT, spec, network, &["node-a"])
        .await
        .expect("taking the port over");
    assert!(is_here);
    comes_with_its_rules(&mut configs, &tap).await;

    let after = cell.ports().await;
    assert_eq!(after.len(), 1, "{after:?}");
    assert_eq!(after[0].host, "node-b");
    assert_eq!(after[0].id, before[0].id);
    assert_eq!(after[0].mac, before[0].mac);
    assert_eq!(after[0].rate_limit_mbit, Some(250));

    // Asked again, as after a restart of the agent.
    let is_here = (cell.destination)
        .take_over(PORT, spec, network, &["node-a"])
        .await
        .expect("it is here already");
    assert!(is_here);
    // The source lets go afterwards, and takes nothing with it.
    cell.source.unprogram(PORT).await.expect("letting go");
    assert_eq!(cell.ports().await, after);
    let served = cell.fabric.served_with("node-b", &tap).await;
    let policy = served
        .interfaces
        .iter()
        .find(|i| i.name == tap)
        .unwrap()
        .policy;
    assert!(
        served
            .policies
            .iter()
            .any(|p| p.id == policy && p.egress_default_drop)
    );
    let _ = cell.destination.unprogram(PORT).await;
}

/// Only the port that is meant. A tap's name is short, and two ports can come to
/// the same one.
#[tokio::test]
async fn a_port_that_is_not_the_guests_is_not_taken_over() {
    let Some(cell) = TwoNodes::new(20951, "vn", "10.20.0.27").await else {
        return;
    };
    let (spec, network, rules) = (&cell.spec, &cell.network, &cell.rules);
    assert!(
        !cell
            .destination
            .take_over(PORT, spec, network, &["node-a"])
            .await
            .expect("asking the fabric"),
        "there is nothing to take over yet"
    );
    assert!(cell.ports().await.is_empty());

    cell.source
        .program(PORT, spec, network, rules)
        .await
        .expect("programming the port on the source");
    let another = PortSpec {
        address: Some("10.20.0.28".into()),
        ..spec.clone()
    };
    assert!(
        !cell
            .destination
            .take_over(PORT, &another, network, &["node-a"])
            .await
            .expect("asking the fabric")
    );
    assert!(
        !cell
            .destination
            .take_over(PORT, spec, network, &["node-c"])
            .await
            .expect("asking the fabric"),
        "taken from a node the guest did not come from"
    );
    // The address is this port's. Another one that asks for it is told so, also
    // when its guest came from the same node.
    let other = "projects/p1/ports/other";
    assert!(
        !cell
            .destination
            .take_over(other, spec, network, &["node-a"])
            .await
            .expect("asking the fabric")
    );
    assert!(
        cell.destination
            .program(other, spec, network, rules)
            .await
            .is_err(),
        "one address for two ports"
    );
    // Both nodes are this machine here, which had refused by itself. The fabric
    // does as well.
    let refused = (cell.fabric.client().await.expect("a client"))
        .create_port(pb::CreatePortRequest {
            network: VNI,
            host: "node-a".into(),
            tap: "vnother".into(),
            mac: Some("02:ab:cd:ef:00:08".into()),
            ip: "10.20.0.27".into(),
            policy: None,
            security_group: None,
            router: false,
        })
        .await
        .expect_err("one address for two ports");
    assert!(
        refused.message().contains("already allocated"),
        "{refused:?}"
    );
    let _ = cell.destination.unprogram(other).await;
    assert_eq!(cell.ports().await[0].host, "node-a");
    let _ = cell.source.unprogram(PORT).await;
}

#[tokio::test]
async fn a_port_is_created_together_with_its_security_groups() {
    let Some(cell) = TwoNodes::new(20971, "vo", "10.20.0.37").await else {
        return;
    };
    // The host has to be there before its config can be watched.
    cell.source
        .program(PORT, &cell.spec, &cell.network, &cell.rules)
        .await
        .expect("programming the port");
    cell.source.unprogram(PORT).await.expect("and taking it");

    let mut configs = every_config_of(&cell.fabric, "node-a").await;
    let tap = cell
        .source
        .program(PORT, &cell.spec, &cell.network, &cell.rules)
        .await
        .expect("programming it again");
    comes_with_its_rules(&mut configs, &tap).await;
    let _ = cell.source.unprogram(PORT).await;
}

/// A node that lost its power gives nothing back. The guest is started on
/// another one, and its address with it.
#[tokio::test]
async fn a_port_is_taken_from_a_node_that_was_fenced() {
    let Some(cell) = TwoNodes::new(20991, "vp", "10.20.0.47").await else {
        return;
    };
    let (spec, network, rules) = (&cell.spec, &cell.network, &cell.rules);
    cell.source
        .program(PORT, spec, network, rules)
        .await
        .expect("programming the port on the node that will be lost");
    assert!(
        cell.destination
            .program(PORT, spec, network, rules)
            .await
            .is_err(),
        "an address on two nodes"
    );
    let is_here = (cell.destination)
        .take_over(PORT, spec, network, &["node-a"])
        .await
        .expect("taking it from the fenced node");
    assert!(is_here);
    cell.destination
        .program(PORT, spec, network, rules)
        .await
        .expect("and going on as with any port");
    let ports = cell.ports().await;
    assert_eq!(ports.len(), 1, "{ports:?}");
    assert_eq!(ports[0].host, "node-b");

    // What the lost node still has of it, once it is back. Both are this machine,
    // so it is one tap, and it stays here for the one that has the port.
    let left_over = |node: &FabricDatapath| node.left_over().into_iter().collect::<Vec<_>>();
    assert!(!cell.source.observe().await.unwrap().contains_key(PORT));
    assert_eq!(left_over(&cell.source), [PORT]);
    assert!(cell.destination.observe().await.unwrap().contains_key(PORT));
    assert!(left_over(&cell.destination).is_empty());
    // Taking that away leaves the port with the node that has it.
    cell.source.unprogram(PORT).await.expect("the wire goes");
    assert_eq!(cell.ports().await[0].host, "node-b");
    cell.source.observe().await.unwrap();
    assert!(left_over(&cell.source).is_empty());
    let _ = cell.destination.unprogram(PORT).await;
}

/// Fabric's agent, as far as a new port asks it. It says `answers` one after the
/// other and then the last one for ever, and notes whether the tap was up.
struct SaysOf {
    named_in: PathBuf,
    was_up: Arc<std::sync::Mutex<Vec<bool>>>,
    _dir: tempfile::TempDir,
}

impl SaysOf {
    fn new(answers: &'static [&'static str]) -> Self {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("query.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let named_in = dir.path().join("socket");
        std::fs::write(&named_in, socket.to_str().unwrap()).unwrap();
        let was_up = Arc::new(std::sync::Mutex::new(Vec::new()));
        let noted = was_up.clone();
        tokio::spawn(async move {
            let (mut next, last) = (0, answers.len() - 1);
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut line = String::new();
                BufReader::new(&mut stream)
                    .read_line(&mut line)
                    .await
                    .unwrap();
                let tap = line.trim().strip_prefix("port ").expect("the question");
                noted.lock().unwrap().push(is_up(tap));
                stream
                    .write_all(format!("{}\n", answers[next]).as_bytes())
                    .await
                    .unwrap();
                next = last.min(next + 1);
            }
        });
        Self {
            named_in,
            was_up,
            _dir: dir,
        }
    }

    fn agent(&self) -> FabricAgent {
        FabricAgent::named_in(self.named_in.clone())
    }

    fn questions(&self) -> usize {
        self.was_up.lock().unwrap().len()
    }
}

fn is_up(tap: &str) -> bool {
    let flags = std::fs::read_to_string(format!("/sys/class/net/{tap}/flags")).unwrap();
    u32::from_str_radix(flags.trim().trim_start_matches("0x"), 16).unwrap() & 1 == 1
}

#[tokio::test]
async fn a_new_port_is_down_until_its_rules_are_in_force() {
    let Some(mut cell) = TwoNodes::new(21071, "vh", "10.20.0.41").await else {
        return;
    };
    let says = SaysOf::new(&["missing", "waiting: its hooks", "closed", "filtered"]);
    cell.source = cell.source.asking(says.agent());
    let tap = cell
        .source
        .program(PORT, &cell.spec, &cell.network, &cell.rules)
        .await
        .expect("programming the port");
    assert_eq!(*says.was_up.lock().unwrap(), [false; 4]);
    assert!(is_up(&tap));
    assert!(cell.source.observe().await.unwrap().contains_key(PORT));

    // A port that is up is nobody's to ask about, and stays up.
    cell.source
        .program(PORT, &cell.spec, &cell.network, &cell.rules)
        .await
        .expect("programming it again");
    assert_eq!(says.questions(), 4);
    assert!(is_up(&tap));
    cell.source.unprogram(PORT).await.expect("and taking it");
}

#[tokio::test]
async fn a_port_that_is_not_filtered_stays_down() {
    let Some(mut cell) = TwoNodes::new(21171, "vj", "10.20.0.42").await else {
        return;
    };
    let says = SaysOf::new(&["waiting: another program has the place of the hook"]);
    cell.source = cell.source.asking(says.agent());
    let program = || {
        cell.source
            .program(PORT, &cell.spec, &cell.network, &cell.rules)
    };
    // Everything else is done, and the guest may be told of its tap.
    let HostError::Unfiltered { tap, why } = program().await.expect_err("it is not filtered")
    else {
        panic!("it says that something else is wrong");
    };
    assert!(why.contains("another program has the place"), "{why}");
    assert_eq!(cell.ports().await[0].tap, tap);
    let asked = says.questions();
    assert!(!is_up(&tap) && asked > 10, "{asked}");
    assert!(!cell.source.observe().await.unwrap().contains_key(PORT));
    // It is not forgotten either, and goes if no guest is to have it any more.
    assert!(cell.source.left_over().contains(PORT));

    // The next passes ask once each and hold up nobody.
    program().await.expect_err("still not");
    assert_eq!(says.questions(), asked + 1);
    assert!(!is_up(&tap));
    cell.source.unprogram(PORT).await.expect("and taking it");
}

/// Its port is on the node it comes from, so nothing has rules for it here yet.
#[tokio::test]
async fn a_receiver_has_a_port_through_which_nothing_passes() {
    let Some(mut cell) = TwoNodes::new(21271, "vg", "10.20.0.43").await else {
        return;
    };
    let says = SaysOf::new(&["waiting: seen a moment ago", "closed"]);
    cell.destination = cell.destination.asking(says.agent());
    let tap = cell
        .destination
        .prepare_incoming(PORT, &cell.spec, &cell.network, &cell.rules)
        .await
        .expect("a wire for the receiver");
    assert_eq!(*says.was_up.lock().unwrap(), [false; 2]);
    assert!(is_up(&tap));
    assert!(cell.ports().await.is_empty(), "nobody asked for a port");
    cell.destination
        .unprogram(PORT)
        .await
        .expect("and taking it");

    // An agent of Fabric 0.6 leaves no file, and is not asked.
    std::fs::remove_file(&says.named_in).unwrap();
    let tap = cell
        .destination
        .prepare_incoming(PORT, &cell.spec, &cell.network, &cell.rules)
        .await
        .expect("a wire as before");
    assert!(is_up(&tap));
    assert_eq!(says.questions(), 2);
    let _ = cell.destination.unprogram(PORT).await;
}
