//! The agent, as a process.
//!
//! One node, one cell, one stream. It serves the metadata service for the
//! guests on this machine and runs the reconcile loop until it is asked to
//! stop — and stopping it does not stop the guests, which is the whole point of
//! [`velstra_cloud_nodeagent::cloud_hypervisor`] putting them under systemd.

use std::{net::SocketAddr, path::PathBuf, sync::Arc, time::Duration};

use clap::{Parser, ValueEnum};
use velstra_cloud_fetch::Fetcher;
use velstra_cloud_model::network::{networks, reserved_networks};
use velstra_cloud_nodeagent::{
    Agent, AgentConfig, Boot, Datapath, Deadline, FakeDatapath, FakeVmm, Layout, Scope, Vmm,
    api_cell::ApiCell,
    cloud_hypervisor::CloudHypervisorVmm,
    console_address,
    datapath::TapDatapath,
    dhcp,
    fabric::{FabricDatapath, Underlay},
    fabric_agent::FabricAgent,
    hostguard,
    image_fetch::Fetching,
    keeping::{self, Keeping},
    localnet::LocalNet,
    metadata,
    qemu::QemuVmm,
    signals::{GRACE, stop_within},
};
use velstra_cloud_store::Store;
use velstra_cloud_wire::shared_state::{SHARED_STATE_KEY, is_shared};

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum VmmKind {
    /// In-process guests. Real enough to run the platform against, and the
    /// only one that works without a hypervisor on the machine.
    Fake,
    /// One `cloud-hypervisor` process per guest, under its own systemd slice.
    CloudHypervisor,
    /// One `qemu-system-*` process per guest, driven over QMP.
    Qemu,
}

#[derive(Debug, Parser)]
#[command(
    name = "velstra-cloud-nodeagent",
    about = "Watches the objects assigned to this node, does what they ask, reports what is"
)]
struct Args {
    /// Where the state lives: `memory`, or one or more etcd endpoints.
    ///
    /// `memory` is a single process talking to itself — useful for a demo and
    /// for nothing else, because the state dies with the process and no second
    /// binary can see it. Anything else is read as a comma-separated list of
    /// etcd endpoints, which is what makes the API, the controllers and the
    /// node agents parts of one cell rather than three separate universes.
    #[arg(long, env = "VELSTRA_STORE", default_value = "memory")]
    store: String,
    /// This node's id. It must match the id in the node object, because that
    /// is what every assignment is written against.
    #[arg(long, value_parser = node_id)]
    node: String,

    #[arg(long)]
    cell: String,

    #[arg(long)]
    region: String,

    #[arg(long, value_enum, default_value_t = VmmKind::Fake)]
    vmm: VmmKind,

    /// Where the console service listens.
    ///
    /// The **API** connects here, never a browser: a tenant's browser has no
    /// business on the machines a cell is made of, and a console it could reach
    /// directly would be one it could reach without asking the API first.
    ///
    /// Not fatal to bind: a node whose console port is taken still runs guests,
    /// and it reports no console endpoint rather than one that answers nothing.
    ///
    /// Left out, it is every address on port 8447, or loopback alone when the
    /// API is on this machine and no `--console-advertise` sends anybody else
    /// here.
    #[arg(long, env = "VELSTRA_CONSOLE_LISTEN", default_value = "")]
    console_listen: String,

    /// A certificate and key for the console listener, so the stream between
    /// the API and this node is private.
    ///
    /// **Why this one connection is worth a certificate.** What crosses it is a
    /// serial line — the bytes a guest writes and the bytes an operator types,
    /// which on a console is very often a root password. The API's own port has
    /// spoken TLS from the start; this hop behind it went in the clear across
    /// whatever network a cell's machines share, and a passive listener there
    /// got something immediately useful.
    ///
    /// Both or neither. Given, the console is served over TLS and the node says
    /// so on its status, which is what makes the API connect with `wss://` and
    /// what lets a console screen tell somebody whether their keystrokes are
    /// private. Missing, it is plaintext — and the platform says *that*, rather
    /// than leaving it to be assumed.
    #[arg(long, env = "VELSTRA_CONSOLE_TLS_CERT", requires = "console_tls_key")]
    console_tls_cert: Option<std::path::PathBuf>,
    #[arg(long, env = "VELSTRA_CONSOLE_TLS_KEY", requires = "console_tls_cert")]
    console_tls_key: Option<std::path::PathBuf>,

    /// What to tell the cell this node's console address is.
    ///
    /// Empty derives it, which is what a single-homed machine wants: the local
    /// address this node would use to reach the API is by definition one the API
    /// can reach it back on. A node behind an address translation, or one that
    /// should be reached on a different interface, says so here.
    #[arg(long, env = "VELSTRA_CONSOLE_ADVERTISE", default_value = "")]
    console_advertise: String,

    /// Where the metadata service listens. The guests' side of it is always
    /// `169.254.169.254:80`; this is configurable so a test, or a node whose
    /// link-local address is not up yet, can bind somewhere else.
    #[arg(long, default_value = "169.254.169.254:80")]
    metadata_listen: SocketAddr,

    /// Answer DHCP on the taps of the guests this node runs.
    ///
    /// On by default, because a guest that boots a stock cloud image asks for
    /// its address before it can ask anything else, and a node that does not
    /// answer leaves it with no network and no way to say so. Turn it off on a
    /// cell where something else is authoritative for these subnets — two
    /// servers answering one guest is how an address ends up in two places.
    #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
    dhcp: bool,

    /// How long a guest may hold its address before asking again. Nothing is
    /// reserved, so this is a staleness bound rather than a resource question.
    #[arg(long, default_value = "3600")]
    dhcp_lease_secs: u64,

    /// Servers that images may be fetched from without being at a public address:
    /// a name or an address, with a port unless it is 80 or 443. Repeat the flag,
    /// or separate them with commas in the variable. The controller, which reads
    /// every image first, needs the same list.
    #[arg(long, env = "VELSTRA_IMAGE_SERVERS", value_delimiter = ',')]
    image_server: Vec<String>,

    /// How much stays free on the disk that images are fetched to, in GiB.
    #[arg(long, env = "VELSTRA_IMAGE_RESERVE_GIB", default_value_t = 5)]
    image_reserve_gib: u64,

    /// A public key an image's signature must verify under before this node
    /// fetches it: Ed25519, the raw 32 bytes as base64. Repeat the flag, or
    /// separate keys with commas in the variable. The same keys the API was
    /// started with, normally.
    #[arg(long, env = "VELSTRA_IMAGE_SIGNING_KEYS", value_delimiter = ',')]
    image_signing_key: Vec<String>,

    /// Fetch signed images only: an image with no signature is refused with
    /// the reason on the guest that needed it. Needs at least one key.
    #[arg(long, env = "VELSTRA_REQUIRE_SIGNED_IMAGES")]
    require_signed_images: bool,
    /// Answer DNS for the guests on this node.
    ///
    /// On for the same reason DHCP is: a guest that comes up with an address
    /// and no resolver cannot install a package or reach any host by name,
    /// which is the first thing anybody tries. It answers for this cell's own
    /// guests and forwards everything else to whatever this node resolves
    /// with. Turn it off where something else is authoritative for these
    /// subnets.
    #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
    dns: bool,

    /// The suffix this cell's own names live under.
    ///
    /// Never a real public suffix: a guest asking for `db-1.<zone>` must not
    /// be answerable by somebody else's zone if this responder is ever
    /// bypassed.
    #[arg(long, default_value = velstra_cloud_nodeagent::dns::DEFAULT_ZONE)]
    dns_zone: String,

    /// Where questions this cell cannot answer are sent.
    ///
    /// Empty means "whatever this node itself resolves with", read from
    /// `/etc/resolv.conf` at startup. Naming them explicitly is for a node
    /// whose own resolver is not one a guest should be sent to.
    #[arg(long, value_delimiter = ',')]
    dns_forward_to: Vec<std::net::IpAddr>,

    /// How often the responder looks for taps that have appeared or gone.
    #[arg(long, default_value = "2")]
    dhcp_scan_secs: u64,

    /// Read and write the cell through the API instead of the store, as this
    /// node's own token.
    ///
    /// Two things at once, and both matter. **Reads** are bounded: without this,
    /// the agent lists every instance, port, attachment and migration in the cell
    /// on every pass and watches them unfiltered, so a thousand nodes are a
    /// thousand watchers on one store; with it, the API serves every node from
    /// one watch per collection and hands each one its own objects. **Writes**
    /// are a trust boundary: a status report goes through the API authenticated
    /// as this node, and the API refuses anything that is not this node's — so
    /// the credential a node holds can write only its own objects' status, which
    /// the direct-store default (a shared operator token) never was.
    #[arg(long)]
    api: Option<String>,

    /// The per-node token for `--api`, from the `nodeToken` a registration
    /// returned once. A file rather than a flag, so it is not in anybody's
    /// process list.
    #[arg(long)]
    api_token_file: Option<PathBuf>,

    /// The floor under everything a watch can miss.
    #[arg(long, default_value = "30")]
    resync_secs: u64,

    /// Where guests and images live, for the cloud-hypervisor backend.
    #[arg(long, default_value = "/var/lib/velstra")]
    state_dir: PathBuf,

    /// Where the sockets of the guests on this machine are made. It must be this
    /// machine's own, whatever it shares: a socket answers only where its
    /// process runs. Not given, it is /run/velstra-guests, or with `--scope user`
    /// the guest's own directory.
    #[arg(long)]
    sockets_dir: Option<PathBuf>,

    /// What this node offers for guest disks, in GiB. Reported to the
    /// scheduler; not derivable from `std`, so it is stated rather than
    /// guessed at.
    #[arg(long, env = "VELSTRA_DISK_GIB", default_value = "0")]
    disk_gib: u64,

    /// The address other nodes reach this one at to move a guest here.
    ///
    /// Left out, this node only accepts a transfer over a unix socket — one
    /// machine, which is what an in-place VMM upgrade is. Nothing on the
    /// machine can tell which of its addresses its peers route to, so it is
    /// stated rather than guessed at.
    #[arg(long, env = "VELSTRA_MIGRATION_ADDRESS")]
    migration_address: Option<String>,

    /// This machine's state directory is storage every node in the cell reaches.
    ///
    /// Stated rather than guessed at, like `--migration-address` and for a
    /// stronger reason: nothing on a machine can tell whether
    /// `/var/lib/velstra` is a local filesystem or one mount of an NFS export
    /// that every other node has too, and being wrong about it is a guest
    /// started twice on two machines over the same disk.
    ///
    /// It is what makes moving a guest possible. A migration transfers memory
    /// and not disks, so a guest whose root disk is private to one machine
    /// cannot arrive anywhere — `may_migrate` refuses the move and says so
    /// rather than leaving it to hang.
    #[arg(
        long,
        env = SHARED_STATE_KEY,
        value_parser = is_shared,
        action = clap::ArgAction::Set,
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "1",
        default_value = "0"
    )]
    shared_state: bool,

    /// JSON with pinned SSH peers for cold local-root-disk migration.
    #[arg(long, env = "VELSTRA_DISK_TRANSFER_CONFIG")]
    disk_transfer_config: Option<PathBuf>,

    /// The first port a receiver may bind. One arriving guest needs one port.
    #[arg(long, default_value = "4900")]
    migration_port_first: u16,

    /// The last one, which it may bind as well.
    #[arg(long, default_value = "4950")]
    migration_port_last: u16,

    /// Certificates for an encrypted transfer. Only used over TCP — both VMMs
    /// refuse TLS over a unix socket, and there is no network between the two
    /// ends of one of those.
    #[arg(long, env = "VELSTRA_MIGRATION_TLS_DIR")]
    migration_tls_dir: Option<PathBuf>,

    /// Boot every guest from this kernel, with the host supplying the command
    /// line (`--boot-cmdline`) and optionally an initramfs (`--boot-initrd`).
    ///
    /// This is not an exotic mode. **Cloud Hypervisor has no firmware of its
    /// own**: `--kernel` takes a Linux kernel or a PVH blob and nothing else, and
    /// a BIOS-partitioned cloud image simply does not boot. Until this flag
    /// existed the model could express a kernel boot and no command line could
    /// ask for one, so the cloud-hypervisor backend could be selected and had no
    /// way to start anything.
    ///
    /// Left out, guests boot from firmware (`--boot-firmware`) and their own
    /// disk, which is what QEMU does by default and what a cloud image expects.
    #[arg(long)]
    boot_kernel: Option<PathBuf>,

    #[arg(long)]
    boot_initrd: Option<PathBuf>,

    /// `ceph.conf`, for a guest whose disk is an RBD image.
    ///
    /// The same two answers the pool agent is given, and the same two seed
    /// keys — because the process that *creates* a volume and the process that
    /// *opens* it are on different machines whenever Ceph is worth having.
    /// Without them QEMU falls back to `/etc/ceph/ceph.conf` and the default
    /// client, which is right on a machine where Ceph was installed the usual
    /// way and impossible on the sealed appliance, whose `/etc` is a read-only
    /// verity store.
    #[arg(long, env = "VELSTRA_CEPH_CONF")]
    ceph_conf: Option<String>,

    /// The Ceph client id to open images as — `admin`, not `client.admin`.
    #[arg(long, env = "VELSTRA_CEPH_USER")]
    ceph_user: Option<String>,

    /// The kernel command line. `console=ttyS0` is not decoration: without it a
    /// kernel boots perfectly and says nothing, which is indistinguishable from
    /// not booting at all.
    #[arg(long, default_value = "console=ttyS0 root=/dev/vda rw")]
    boot_cmdline: String,

    /// Firmware to boot guests with, when they boot from their own disk. Unset
    /// leaves it to the VMM's own default, which is what QEMU's SeaBIOS is.
    #[arg(long)]
    boot_firmware: Option<PathBuf>,

    /// The same for Cloud Hypervisor, which has none of its own. Not used with
    /// another hypervisor, or when `--boot-firmware` or `--boot-kernel` says
    /// something else. The same path on every node a guest can be moved to.
    #[arg(
        long,
        env = velstra_cloud_wire::hypervisor::CLOUD_HYPERVISOR_FIRMWARE_KEY,
        default_value = velstra_cloud_wire::hypervisor::CLOUD_HYPERVISOR_FIRMWARE
    )]
    cloud_hypervisor_firmware: PathBuf,

    /// Run guests as this user's own units (`systemd-run --user`) instead of
    /// system units.
    ///
    /// A data path that can only be exercised as root is one nobody exercises.
    /// The default stays `system`, because that is what a node in a cell is.
    #[arg(long, default_value = "system")]
    scope: ScopeKind,

    /// The VMM to run, when it is not simply on the path.
    ///
    /// Guests are started as systemd units, and a unit does **not** inherit the
    /// PATH of whoever started the agent — a system unit gets the system default.
    /// So a hypervisor installed anywhere else (a Nix profile, `/opt`, a
    /// hand-built binary) is not found by name, and the only symptom is a guest
    /// that will not start on a machine where the VMM plainly works.
    ///
    /// Left out, the backend's own name is used, which is right when the VMM is
    /// installed the way the distribution installs it.
    #[arg(long)]
    vmm_binary: Option<String>,

    /// What gives a guest its network.
    ///
    /// The default follows `--vmm`, because the pairing anybody wants is the
    /// obvious one: a fake hypervisor with a fake network, a real one with real
    /// taps. Naming it explicitly is for the case those come apart — a real
    /// hypervisor on a machine where something else already made the taps.
    #[arg(long, value_enum)]
    datapath: Option<DatapathKind>,

    /// Prefix for the tap devices this node makes, and how it recognises its
    /// own.
    ///
    /// **Every node in a cell must use the same one.** A live migration carries
    /// the guest's configuration to the destination, and that configuration
    /// names the tap — the destination opens the device the source named rather
    /// than one of its own. The rest of the name is derived from the port, so
    /// every node computes the same one; the prefix is the only part anybody can
    /// set differently, and setting it differently means guests on that node
    /// cannot be moved.
    ///
    /// Two agents on **one machine** are the exception that proves it: they need
    /// two prefixes to stay out of each other's way, and a guest with a NIC
    /// cannot be migrated between them anyway, because there is only one device.
    #[arg(long, env = "VELSTRA_TAP_PREFIX", default_value = "vt")]
    tap_prefix: String,

    /// Be the far end of the wire: hold each segment's gateway, and let its
    /// guests out through this node.
    ///
    /// Without this, `--datapath tap` creates a tap that leads **nowhere** —
    /// which is correct on a node whose fabric carries the segment, and a silent
    /// dead end on one without. The dead end costs more than reachability: a
    /// guest whose cloud-init cannot reach `169.254.169.254` over its own link
    /// gets no user, no SSH key and no network configuration, and boots to a
    /// login prompt that nothing opens.
    ///
    /// So: on for one box that is the whole cell, off for a node joining a cell
    /// that has a fabric. Needs `nft` and CAP_NET_ADMIN.
    #[arg(
        long,
        env = "VELSTRA_LOCAL_NETWORK",
        default_value_t = false,
        num_args = 0..=1,
        default_missing_value = "true",
        value_parser = truthy,
    )]
    local_network: bool,

    /// The bridge-name prefix, for the same reason `--tap-prefix` exists: two
    /// agents on one machine need two, and everything else derives from the
    /// subnet.
    #[arg(long, default_value = "vbr")]
    bridge_prefix: String,

    /// More networks no guest may be forwarded to, separated by commas.
    ///
    /// Every network this machine is on is one of them already, except the one its
    /// default route leads through, and so is every machine of the cell. This is
    /// for what lies behind that way out: a management network, a storage network
    /// somebody routes.
    #[arg(long, env = "VELSTRA_GUEST_DENY_NETWORKS", value_delimiter = ',')]
    guest_deny_network: Vec<String>,

    /// Ranges no guest of this cell may have, separated by commas: a management
    /// network, or a company's networks behind the router.
    ///
    /// A subnet that overlaps one gets no network on this node. Set the same on every
    /// machine of the cell: the API refuses to make such a subnet.
    #[arg(long, env = "VELSTRA_RESERVED_NETWORKS", value_delimiter = ',')]
    reserved_network: Vec<String>,
    /// The same from the NixOS module, which counts beside the ones above.
    #[arg(
        long,
        env = "VELSTRA_MODULE_RESERVED_NETWORKS",
        value_delimiter = ',',
        hide = true
    )]
    module_reserved_network: Vec<String>,

    /// Networks guests may be forwarded to although this machine is on them,
    /// separated by commas.
    ///
    /// What is named here and in the denied ones comes before what this machine finds
    /// out by itself. Of the named ones the closest description of a destination
    /// decides, and of two that are the same the denied one.
    #[arg(long, env = "VELSTRA_GUEST_ALLOW_NETWORKS", value_delimiter = ',')]
    guest_allow_network: Vec<String>,

    /// Let guests reach the cell's API, at the address this node reaches it at.
    ///
    /// Off, because a guest has no business there unless somebody runs automation
    /// in one. It opens that one address and port, and nothing else of the
    /// machine it is on.
    #[arg(
        long,
        env = "VELSTRA_GUEST_API",
        default_value_t = false,
        num_args = 0..=1,
        default_missing_value = "true",
        value_parser = truthy,
    )]
    guest_api: bool,

    /// The uid created taps are owned by, so a guest running as that user can
    /// open one. Unset means this process's own, which is what a root agent
    /// running root guests wants.
    #[arg(long)]
    tap_owner: Option<u32>,

    /// The Velstra fabric orchestrator, for `--datapath fabric`.
    ///
    /// This is what turns a tap into a tenant port: the VNI of its network, the
    /// address and MAC the platform allocated, and the security groups resolved
    /// into rules the data plane enforces. Without it a port carrying groups is
    /// refused rather than programmed unfiltered.
    #[arg(long)]
    fabric: Option<String>,

    /// Where the Fabric agent of this machine has its configuration from. No guest gets
    /// an address of that.
    #[arg(long, env = "VELSTRA_FABRIC_CONTROL")]
    fabric_control: Option<String>,

    /// The address other hosts send this one's encapsulated frames to.
    ///
    /// Stated rather than guessed at, for the same reason `--migration-address`
    /// is: nothing on a machine can tell which of its addresses its peers route
    /// to, and picking one would be picking wrong on every host with more than
    /// one interface.
    #[arg(long)]
    fabric_vtep: Option<String>,

    /// The interface that address is on. Its MAC is read from the machine.
    #[arg(long)]
    fabric_underlay: Option<String>,

    /// This host's SRv6 locator, as `prefix/len` (e.g. `fc00:0:1::/64`).
    ///
    /// Setting it puts the host on the SRv6 wire family instead of VXLAN. Stated
    /// rather than derived, and for a different reason than `--fabric-vtep`: a
    /// locator is a slice of the operator's own IPv6 address plan, has to be
    /// routable in the underlay, and has to be unique per host. Nothing on the
    /// machine knows any of that.
    ///
    /// Everything else SRv6 needs — this host's tunnel source, and the service
    /// SID of every segment it serves — is derived from this one value, so it is
    /// the only SRv6 knob a node has.
    #[arg(long)]
    fabric_srv6_locator: Option<String>,

    /// A file with the path of the `--query-socket` of Fabric's agent on this machine.
    /// While it is there, a new port is left down until that agent says that its rules
    /// are in force. Whoever starts the agent writes the file, or takes it away if the
    /// agent cannot say that. The agent's `--guest-prefix` has to be the prefix above,
    /// or no guest arrives here by a live migration.
    #[arg(long, env = "VELSTRA_FABRIC_AGENT_SOCKET_FILE")]
    fabric_agent_socket_file: Option<PathBuf>,
}

/// Which systemd scope guests run in.
#[derive(Clone, Copy, Debug, clap::ValueEnum)]
enum ScopeKind {
    System,
    User,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum DatapathKind {
    /// A network in a process: ports are programmed by being remembered. Only
    /// honest alongside `--vmm fake`.
    Fake,
    /// Real tap devices on this machine, created and labelled here. Gives a
    /// guest a wire and enforces nothing, so it refuses a port carrying
    /// security groups or a ceiling instead of reporting them in force.
    Tap,
    /// The same taps, plus a port on the Velstra fabric's overlay with the
    /// tenant's rules actually programmed. Needs `--fabric`.
    Fabric,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Chosen before any TLS is spoken, because rustls will not choose: with
    // two providers compiled in (reqwest brings one, tokio-rustls the other) it
    // panics at first use — the same failure the API had, found the same way,
    // on a machine serving real traffic. This time it took the whole agent
    // down in a restart loop.
    // Deprecated in rustls 0.23.48 for lacking post-quantum key exchange;
    // ring stays until aws-lc-rs is decided on separately.
    #[allow(deprecated)]
    let _ = tokio_rustls::rustls::crypto::ring::default_provider().install_default();
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();

    let args = Args::parse();

    // A kernel wins over firmware when both are given: naming one is the more
    // specific instruction, and refusing the pair would be refusing a command
    // line somebody could reasonably build from a config template.
    let boot = match args.boot_kernel.clone() {
        Some(kernel) => Boot::Kernel {
            kernel,
            cmdline: args.boot_cmdline.clone(),
            initrd: args.boot_initrd.clone(),
        },
        None => Boot::Firmware(args.boot_firmware.clone().or_else(|| {
            matches!(args.vmm, VmmKind::CloudHypervisor)
                .then(|| args.cloud_hypervisor_firmware.clone())
        })),
    };
    let layout = Layout {
        run_dir: args.state_dir.join("instances"),
        sockets_dir: args.sockets_dir.clone().or(match args.scope {
            ScopeKind::System => Some(velstra_cloud_nodeagent::guest_sockets::DIRECTORY.into()),
            ScopeKind::User => None,
        }),
        image_dir: args.state_dir.join("images"),
        incoming_dir: args.state_dir.join("images/incoming"),
        disk_gib: args.disk_gib,
        migration_address: args.migration_address.clone(),
        migration_ports: args.migration_port_first..args.migration_port_last.saturating_add(1),
        migration_tls_dir: args.migration_tls_dir.clone(),
        // Unless the seed says otherwise, the files this agent writes from the
        // cell's own Ceph cluster — see `agent/ceph.rs`. They may not exist
        // yet, and that is fine: QEMU only reads them to open an RBD image,
        // and by then the cluster that minted them has been reported.
        ceph: velstra_cloud_nodeagent::ceph_access::CephAccess::new(
            args.ceph_conf
                .clone()
                .or_else(|| Some(args.state_dir.join("ceph/ceph.conf").display().to_string())),
            args.ceph_user.clone().or_else(|| Some("velstra".into())),
        ),
        boot,
        scope: match args.scope {
            ScopeKind::System => Scope::System,
            ScopeKind::User => Scope::User,
        },
        ..Default::default()
    };
    let deadline = Arc::new(Deadline::open(
        Some(layout.guests_file(&args.node)),
        &args.cell,
        &args.node,
    ));
    let layout = Layout {
        lease: deadline.lease(),
        ..layout
    };
    // Taken before the hypervisor is built, because building one moves fields
    // out of the layout — and the console service needs only where a guest's
    // directory is.
    let console_layout = layout.clone();
    let vmm: Arc<dyn Vmm> = match args.vmm {
        VmmKind::Fake => Arc::new(FakeVmm::new()),
        VmmKind::CloudHypervisor => Arc::new(CloudHypervisorVmm::new(Layout {
            binary: args.vmm_binary.clone().unwrap_or(layout.binary),
            ..layout
        })),
        VmmKind::Qemu => Arc::new(QemuVmm::new(Layout {
            binary: args
                .vmm_binary
                .clone()
                .unwrap_or_else(|| "qemu-system-x86_64".to_string()),
            ..layout
        })),
    };

    // Before anything that can fail or hang, because it is what ends guests when
    // something does.
    deadline.watch(vmm.clone())?;

    // A fake hypervisor gets a fake network and a real one gets real taps,
    // unless told otherwise. Pairing a real VMM with the fake network is what
    // used to happen unconditionally, and it does not merely program nothing: a
    // remembered tap does not exist on the machine, and both backends name the
    // tap on their command line and require it to be there, so an instance with
    // a port could not start at all.
    let kind = args.datapath.unwrap_or(match args.vmm {
        VmmKind::Fake => DatapathKind::Fake,
        VmmKind::CloudHypervisor | VmmKind::Qemu => DatapathKind::Tap,
    });
    let keeping = Arc::new(Keeping::new(kept_free(&args)?));
    let datapath: Arc<dyn Datapath> = match kind {
        DatapathKind::Fake => Arc::new(FakeDatapath::new()),
        DatapathKind::Tap => {
            let tap = TapDatapath::new(&args.tap_prefix, args.tap_owner);
            // A node that holds its guests' gateways also holds the chain
            // where their firewall belongs, and writes one — so a port
            // carrying rules is programmed rather than refused. Without the
            // flag a bare tap still refuses, which is the honest answer when
            // nothing on the machine would enforce them.
            Arc::new(if args.local_network {
                tap.filtered_elsewhere()
            } else {
                tap
            })
        }
        DatapathKind::Fabric => {
            let Some(endpoint) = &args.fabric else {
                return Err(
                    "--datapath fabric needs --fabric <url>: without it there is nothing \
                            to program the tenant's rules into, and a port carrying security \
                            groups would be refused on every pass"
                        .into(),
                );
            };
            let (Some(vtep), Some(iface)) = (&args.fabric_vtep, &args.fabric_underlay) else {
                return Err(
                    "--datapath fabric needs --fabric-vtep and --fabric-underlay: the \
                            fabric has to be told where this host's encapsulated frames arrive, \
                            and nothing on the machine can work out which of its addresses its \
                            peers route to"
                        .into(),
                );
            };
            let underlay =
                Underlay::read(vtep, iface)?.with_srv6_locator(args.fabric_srv6_locator.clone());
            tracing::info!(
                vtep = %underlay.vtep, iface = %underlay.iface, mac = %underlay.mac,
                mtu = underlay.mtu,
                srv6_locator = underlay.srv6_locator.as_deref().unwrap_or("-"),
                "declaring this host to the fabric"
            );
            let taps = TapDatapath::new(&args.tap_prefix, args.tap_owner);
            let fabric = FabricDatapath::new(taps, endpoint, &args.node, underlay);
            let fabric = match &args.fabric_agent_socket_file {
                Some(file) => fabric.asking(FabricAgent::named_in(file.clone())),
                None => fabric,
            };
            Arc::new(fabric.keeping_free(keeping.clone()))
        }
    };
    // Asked before anything else happens, so the answer is in the log from the
    // first line on. The backend asks again before every guest it starts.
    if let Some(why) = vmm.refuses_to_start().await {
        tracing::error!(
            %why,
            "this node starts no guests until its hypervisor is replaced; running guests are left alone"
        );
    }

    // The same for the rules that keep the guests apart. What is in force stays
    // in force, and every pass says which table could not be loaded.
    let is_gateway = args.local_network;
    let check = move || velstra_cloud_wire::nftables::check_nftables("nft", is_gateway);
    if kind != DatapathKind::Fake
        && let Err(why) = tokio::task::spawn_blocking(check).await?
    {
        tracing::error!(%why, "this node cannot put the rules of its guests in force with the nftables it has");
    }

    // The cell's store. There is no client to a remote cell yet — that surface
    // belongs to the API crate — so this process currently reconciles against
    // an empty in-process store and is useful for exercising the loop, the
    // metadata service and the VMM backends, not for running a cell.
    let store: Arc<dyn Store> = velstra_cloud_store::open(&args.store).await?;

    let mut config = AgentConfig::new(&args.node, &args.region, &args.cell);
    config.resync = Duration::from_secs(args.resync_secs);
    config.shared_state = args.shared_state;
    let reached_at = [&args.migration_address, &args.fabric_vtep];
    config.reached_at = reached_at.into_iter().flatten().cloned().collect();
    config.disk_transfer = args
        .disk_transfer_config
        .as_deref()
        .map(velstra_cloud_nodeagent::disk_transfer::Config::read)
        .transpose()?;
    // The same place the VMM is told to look (see `Layout.ceph` above).
    config.ceph_client_dir = Some(args.state_dir.join("ceph"));
    let updates = args.state_dir.join("updates");
    config.updates =
        velstra_cloud_nodeagent::update::Place::new(&updates, &args.node, args.shared_state);
    config.image_signing_keys = args
        .image_signing_key
        .iter()
        .map(|k| k.trim())
        .filter(|k| !k.is_empty())
        .map(|k| {
            velstra_cloud_model::images::SigningKey::parse(k)
                .map_err(|e| format!("--image-signing-key {k:?}: {e}"))
        })
        .collect::<Result<Vec<_>, String>>()?;
    config.require_signed_images = args.require_signed_images;
    config.fetching = Fetching::new(
        keeping::keeping_off(
            Fetcher::new(velstra_cloud_fetch::internal_servers(&args.image_server)?),
            keeping.clone(),
        ),
        args.image_reserve_gib.saturating_mul(1 << 30),
    );
    if args.require_signed_images && config.image_signing_keys.is_empty() {
        return Err(
            "--require-signed-images without an --image-signing-key would refuse every \
                    image; name the key the signatures are made under"
                .into(),
        );
    }
    let agent = match &args.api {
        Some(url) => {
            let token = match &args.api_token_file {
                Some(path) => std::fs::read_to_string(path)
                    .map_err(|e| format!("reading {}: {e}", path.display()))?
                    .trim()
                    .to_string(),
                None => {
                    return Err("--api needs --api-token-file: the API will refuse an \
                                unauthenticated reader, and finding that out as an empty cell is \
                                the worst way to learn it"
                        .into());
                }
            };
            // One client, used for both halves: reads are handed this node's
            // share, and writes are reported back through it as this node's own
            // token — which is what makes `--api` a trust boundary rather than a
            // reader in front of a writer that still holds the operator's store.
            let client = Arc::new(ApiCell::for_node(url, &token, &args.node)?);
            Agent::reading(store, config, vmm, datapath, client.clone()).with_status_sink(client)
        }
        None => Agent::new(store, config, vmm, datapath),
    };
    // Every agent gets the speaker; the pass is a no-op until an operator
    // writes a `bgp-peers` object naming this machine, so a host without FRR
    // installed is never asked to reload it.
    let agent = agent
        .with_deadline(deadline)
        .with_bgp(Arc::new(velstra_cloud_nodeagent::bgp::FrrSpeaker::new()));
    // Both would own the far end of the same taps, and the fabric's answer is
    // the one with the tenant separation in it. Said here rather than letting
    // the last writer win.
    if args.local_network && matches!(args.datapath, Some(DatapathKind::Fabric)) {
        return Err("--local-network and --datapath fabric both claim the far end of every tap.                     The fabric carries the segment on a node that has one; --local-network is for                     a cell that does not."
            .into());
    }
    let agent = if args.local_network {
        tracing::info!(prefix = %args.bridge_prefix, "this node is the first hop for its guests");
        // On the volatile root: what is in the kernel does not outlive a
        // reboot, and a record of it must not either.
        let record = PathBuf::from("/run/velstra-first-hop");
        agent.with_first_hop(
            LocalNet::new(&args.bridge_prefix)
                .recording_in(record.join(format!("{}.json", args.bridge_prefix))),
        )
    } else {
        agent
    };

    // Guests that are none have nothing to be kept from.
    let agent = match kind {
        DatapathKind::Fake => agent,
        DatapathKind::Tap | DatapathKind::Fabric => {
            let agent = agent.guarding_its_host(host_guard(&args, kind)?);
            agent.keeping_free(keeping)
        }
    };

    // The console service, before the agent starts reporting: what it binds is
    // what the node advertises, and a node that advertised an address before
    // knowing it had it would be publishing a hope.
    let mut agent = agent;
    match agent.status_sink() {
        // A console has one thing to write — that a ticket has been spent — and
        // without somewhere to write it a ticket could be replayed. So a node
        // with no status sink serves no console and says which it is: this is
        // the developer cell, where the agent writes straight to a store.
        None => tracing::info!(
            "no console service: this agent writes to a store directly and has no status sink"
        ),
        Some(sink) => {
            let consoles = velstra_cloud_nodeagent::console::Consoles {
                node: args.node.clone(),
                cell: agent.cell(),
                layout: console_layout.clone(),
                sink: Arc::new(velstra_cloud_nodeagent::console::SessionStatus {
                    sink,
                    node: args.node.clone(),
                }),
            };
            let console_tls = args
                .console_tls_cert
                .clone()
                .zip(args.console_tls_key.clone())
                .map(|(cert, key)| velstra_cloud_nodeagent::console::ConsoleTls { cert, key });
            let private = console_tls.is_some();
            agent.set_console_tls(private);
            let api = args.api.as_deref();
            let listen =
                console_address::listen(&args.console_listen, &args.console_advertise, api)?;
            match velstra_cloud_nodeagent::console::serve(listen, consoles, console_tls).await {
                Ok((bound, task)) => {
                    let advertised =
                        console_address::advertised(&args.console_advertise, bound, api);
                    if !private && !bound.ip().is_loopback() {
                        // Served all the same: refusing would take the console
                        // away from every cell that has it today. But a password
                        // typed into one crosses this network, and the machine
                        // that decides that is this one.
                        tracing::warn!(
                            %bound,
                            "guest consoles are served in PLAINTEXT on an address other machines \
                             reach: what is typed there can be read on that network. Set \
                             VELSTRA_CONSOLE_TLS_CERT and VELSTRA_CONSOLE_TLS_KEY, and \
                             VELSTRA_CONSOLE_LISTEN to choose the network"
                        );
                    }
                    tracing::info!(%bound, %advertised, "serving guest consoles");
                    agent.set_console_endpoint(&advertised);
                    // Detached on purpose: it outlives this scope and stops when
                    // the process does.
                    std::mem::forget(task);
                }
                Err(e) => {
                    // Not fatal. A node that cannot bind its console port still
                    // runs guests, and it says it has no console rather than
                    // advertising one that answers nothing.
                    tracing::error!(
                        %listen,
                        error = %e,
                        "no console service on this node; guests here cannot be attached to"
                    );
                }
            }
        }
    }
    let agent = agent;

    // Named, because the bare OS error is not enough to act on. A node whose
    // link-local address is not up yet fails here with "Cannot assign requested
    // address" and nothing to say which address that was — and the agent then
    // exits, so the node never becomes ready and the only symptom anybody sees
    // is an instance stuck on `NoValidHost`.
    let (bound, _server) = metadata::serve(args.metadata_listen, agent.guests())
        .await
        .map_err(|e| {
            std::io::Error::other(format!(
                "the metadata service could not listen on {}: {e}. Guests expect \
                 169.254.169.254:80, so a node serves it there once that address \
                 is up; pass --metadata-listen to bind somewhere else.",
                args.metadata_listen
            ))
        })?;

    // DHCP is not fatal to start, unlike the metadata service: it binds one
    // socket per tap as guests arrive, so there is nothing to fail here and now.
    // A tap it cannot bind is reported on that tap and costs that one guest its
    // address, rather than taking down a node that is running others.
    if args.dhcp {
        tokio::spawn(dhcp::serve(
            agent.guests(),
            dhcp::Server {
                lease: Duration::from_secs(args.dhcp_lease_secs),
                ..Default::default()
            },
            Duration::from_secs(args.dhcp_scan_secs),
        ));
    }

    // Beside DHCP and for the same reason, with the same failure posture: a
    // device it cannot bind costs those guests their names, not the node.
    let upstreams = if args.dns_forward_to.is_empty() {
        let text = tokio::fs::read_to_string("/etc/resolv.conf")
            .await
            .unwrap_or_default();
        velstra_cloud_nodeagent::dns::upstreams_from_resolv_conf(&text)
    } else {
        args.dns_forward_to.clone()
    };
    if args.dns {
        if upstreams.is_empty() {
            // Said once, loudly. Guests still get each other's names; what
            // they cannot do is reach anything off the cell by name, and an
            // operator debugging that should not have to guess why.
            tracing::warn!(
                "answering DNS with nowhere to forward: this node has no resolver of its own, \
                 so guests will resolve each other and nothing else. Pass --dns-forward-to."
            );
        }
        tokio::spawn(velstra_cloud_nodeagent::dns::serve(
            agent.guests(),
            agent.names(),
            // Beside the metadata service, on the address every guest already
            // reaches. See the note on `dns::serve`.
            std::net::SocketAddr::from((
                velstra_cloud_nodeagent::metadata::ADDRESS,
                velstra_cloud_nodeagent::dns::PORT,
            )),
            args.dns_zone.clone(),
            upstreams.clone(),
            Duration::from_secs(args.dhcp_scan_secs),
        ));
    }

    let asked = stop_within(GRACE);
    tracing::info!(
        node = %args.node, cell = %args.cell, region = %args.region,
        metadata = %bound, dhcp = args.dhcp, dns = args.dns,
        forwarding_to = upstreams.len(), "agent up"
    );

    Arc::new(agent)
        .run(async {
            let signal = asked.await;
            tracing::info!(signal, "stopping; the guests keep running");
        })
        .await;
    Ok(())
}

/// What this node keeps its guests from.
fn host_guard(args: &Args, kind: DatapathKind) -> Result<hostguard::HostGuard, String> {
    let api = args.api.as_deref().unwrap_or_default();
    let api: Vec<String> = hostguard::endpoints_of(api).collect();
    let guard = hostguard::HostGuard {
        taps: args.tap_prefix.clone(),
        bridges: args.local_network.then(|| args.bridge_prefix.clone()),
        routes_taps: kind == DatapathKind::Fabric,
        metadata: args.metadata_listen,
        denied: networks("--guest-deny-network", &args.guest_deny_network)?,
        allowed: networks("--guest-allow-network", &args.guest_allow_network)?,
        cell: hostguard::endpoints_of(&args.store)
            .chain(api.clone())
            .collect(),
        open_api: api.into_iter().next().filter(|_| args.guest_api),
    };
    guard.check()?;
    Ok(guard)
}

/// What this node keeps free of its guests beside the networks it is on.
fn kept_free(args: &Args) -> Result<keeping::Told, String> {
    let transfers = args.disk_transfer_config.as_deref();
    let transfers = transfers.map(velstra_cloud_nodeagent::disk_transfer::Config::read);
    let transfers = transfers.transpose().map_err(|e| e.to_string())?;
    let machines = transfers.into_iter().flat_map(|t| t.peers.into_values());
    let resolvers = args.dns_forward_to.iter();
    let ceph = args.ceph_conf.as_ref().map(PathBuf::from);
    let fabric = [&args.fabric, &args.fabric_control].into_iter().flatten();
    Ok(keeping::Told {
        endpoints: fabric
            .flat_map(|urls| hostguard::endpoints_of(urls))
            .chain(machines.map(|m| keeping::with_port(&m.host, 22)))
            .chain(resolvers.map(|at| SocketAddr::new(*at, 53).to_string()))
            .collect(),
        // The second names the resolvers behind the one that listens on loopback.
        resolv_confs: ["/etc/resolv.conf", "/run/systemd/resolve/resolv.conf"]
            .map(PathBuf::from)
            .to_vec(),
        ceph_confs: ceph
            .into_iter()
            .chain([
                args.state_dir.join("ceph/ceph.conf"),
                PathBuf::from("/etc/ceph/ceph.conf"),
            ])
            .collect(),
        reserved: reserved_networks(&args.reserved_network, &args.module_reserved_network)?,
    })
}

/// A yes or a no, spelled the way a shell-sourced seed spells them.
///
/// A bare `#[arg(long, env)]` on a `bool` takes only `true` and `false` from the
/// environment, and `VELSTRA_LOCAL_NETWORK=1` — which is what the wizard writes,
/// and what anybody would write by hand — makes the agent exit at startup with
/// `invalid value '1'`. It restarts, exits again, and the node never becomes
/// ready; the only symptom anybody sees is instances stuck on `NoValidHost`.
///
/// Found by installing the package on a machine, which is the only place it
/// could be found: every test in this repository passes the flag on a command
/// line, where clap never consults this parser at all.
fn truthy(raw: &str) -> std::result::Result<bool, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "y" | "on" => Ok(true),
        "0" | "false" | "no" | "n" | "off" | "" => Ok(false),
        other => Err(format!(
            "expected a yes or a no (1, true, yes, on — or 0, false, no, off), not {other:?}"
        )),
    }
}

#[cfg(test)]
mod seed_spellings {
    use super::truthy;

    #[test]
    fn the_seed_writes_one_and_the_agent_has_to_read_it() {
        for yes in ["1", "true", "yes", "on", "Y", " 1 "] {
            assert_eq!(truthy(yes), Ok(true), "{yes:?}");
        }
        for no in ["0", "false", "no", "off", ""] {
            assert_eq!(truthy(no), Ok(false), "{no:?}");
        }
        // And a typo is an answer nobody gave, said out loud rather than read
        // as a no — a node silently not being a first hop is the failure this
        // whole module exists to stop.
        assert!(truthy("maybe").is_err());
    }
}

/// It names an object in the cell, and a directory on this machine.
fn node_id(raw: &str) -> std::result::Result<String, String> {
    if matches!(raw, "" | "." | "..") || raw.contains('/') {
        return Err("a node's id is a name, without a slash".into());
    }
    Ok(raw.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_nodes_id_is_a_name_and_no_path() {
        for refused in ["", ".", "..", "/", "a/b", "../node-a"] {
            assert!(node_id(refused).is_err(), "{refused:?}");
        }
        for taken in ["node-a", "hv1.example", "Node_1"] {
            assert_eq!(node_id(taken).as_deref(), Ok(taken));
        }
    }

    #[test]
    fn a_state_directory_is_shared_only_where_that_is_said() {
        let shared = |flag: &[&str]| {
            let named = ["agent", "--node", "a", "--cell", "c", "--region", "r"];
            Args::try_parse_from(named.iter().chain(flag)).map(|args| args.shared_state)
        };
        assert!(!shared(&[]).unwrap());
        assert!(shared(&["--shared-state"]).unwrap());
        for (said, is_shared) in [
            ("1", true),
            ("true", true),
            ("", false),
            ("0", false),
            ("false", false),
        ] {
            let flag = format!("--shared-state={said}");
            assert_eq!(shared(&[&flag]).unwrap(), is_shared, "{said:?}");
        }
        for said in ["yes", "no", "2", "TRUE", " "] {
            let flag = format!("--shared-state={said}");
            let why = shared(&[&flag]).unwrap_err().to_string();
            assert!(
                why.contains("1 or true") && why.contains("0 or false"),
                "{why}"
            );
        }
    }

    #[test]
    fn what_the_seed_says_of_the_state_directory_is_read_by_the_agent() {
        use clap::CommandFactory;
        let command = Args::command();
        let flag = command
            .get_arguments()
            .find(|arg| arg.get_id() == "shared_state");
        assert_eq!(
            flag.and_then(|arg| arg.get_env()),
            Some("VELSTRA_SHARED_STATE".as_ref())
        );
        // And by nobody before it: a unit that turns it into a flag has its own idea of
        // what "0" says.
        for unit in ["node.nix", "debian.nix"] {
            let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../nix/").to_string() + unit;
            assert!(
                !std::fs::read_to_string(path)
                    .unwrap()
                    .contains("--shared-state}"),
                "{unit}"
            );
        }
    }

    #[test]
    fn ranges_named_here_and_by_the_module_are_both_reserved() {
        let named = ["agent", "--node", "a", "--cell", "c", "--region", "r"];
        let ranges = [
            ["--reserved-network", "10.20.0.0/16,10.30.0.0/16"],
            ["--module-reserved-network", "fd00:20::/32"],
        ];
        let args = Args::parse_from(named.into_iter().chain(ranges.into_iter().flatten()));
        let reserved = kept_free(&args).unwrap().reserved;
        let reserved: Vec<String> = reserved.iter().map(|range| range.to_string()).collect();
        assert_eq!(reserved, ["10.20.0.0/16", "10.30.0.0/16", "fd00:20::/32"]);
    }

    #[test]
    fn each_fabric_controller_is_kept_free_of_guests() {
        let endpoints = |fabric: &str| {
            let named = ["--node", "a", "--cell", "c", "--region", "r"];
            let named = ["agent"].into_iter().chain(named);
            let control = "https://10.0.1.3:50051";
            let fabric = ["--fabric", fabric, "--fabric-control", control];
            let mut kept = kept_free(&Args::parse_from(named.chain(fabric))).unwrap();
            assert_eq!(kept.endpoints.pop().as_deref(), Some("10.0.1.3:50051"));
            kept.endpoints
        };
        assert_eq!(
            endpoints("https://a.example:50052,https://b.example:50052, https://10.0.0.3:50052"),
            ["a.example:50052", "b.example:50052", "10.0.0.3:50052"]
        );
        assert_eq!(endpoints("http://10.0.0.3:50052"), ["10.0.0.3:50052"]);
    }
}
