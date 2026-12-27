//! Every controller in one process, one cell.
//!
//! One process because they are all the same loop over the same store, and
//! splitting them into four deployments before there is a reason to buys four
//! things to operate and nothing else. The seam is already where it needs to
//! be: each controller is an independent task with its own queue, so pulling
//! one out is moving a `tokio::spawn`, not an untangling.

use std::{sync::Arc, time::Duration};

use clap::Parser;
use tokio::sync::watch;
use tracing::{error, info};
use velstra_cloud_controller::{
    LoopConfig, Metrics,
    election::{ElectionConfig, elect},
    signals::asked_to_stop,
};
use velstra_cloud_store::Store;

/// Loopback: what these numbers say about a cell is not for whoever asks.
const METRICS_ADDR: &str = "127.0.0.1:9310";

#[derive(Parser, Debug)]
#[command(name = "velstra-cloud-controller", about = "Velstra Cloud controllers")]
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
    /// The failure domain this process serves. Every key it reads and writes is
    /// under it, and nothing it does crosses into another.
    #[arg(long, env = "VELSTRA_CELL", default_value = "cell-1")]
    cell: String,

    #[arg(long, env = "VELSTRA_REGION", default_value = "eu-central")]
    region: String,

    /// Where releases are kept: what the release controller fetches into and
    /// verifies, and what the API on this machine serves nodes and install
    /// media from. The same directory for both, on the control plane's disk.
    #[arg(
        long,
        env = "VELSTRA_RELEASES_DIR",
        default_value = "/var/lib/velstra/releases"
    )]
    releases_dir: std::path::PathBuf,

    /// The node this control plane is. A rollout moves it last, because the
    /// controller's own reboot ends the pass; the seed says it.
    #[arg(long, env = "VELSTRA_NODE")]
    node: Option<String>,

    /// How often to re-list everything and reconcile it again, in seconds.
    ///
    /// This is the longest a missed watch event can cost, which is the only
    /// thing it buys — and the reason it can be short is that a reconcile of a
    /// settled object writes nothing.
    #[arg(long, default_value_t = 300)]
    resync_interval: u64,

    /// The shortest interval between two reconciles in one controller, in
    /// milliseconds. The ceiling on what any one controller can cost.
    #[arg(long, default_value_t = 5)]
    rate_limit_ms: u64,

    /// Where to serve Prometheus metrics, or `off`.
    ///
    /// Plain HTTP that asks nothing of its reader, so an address other machines
    /// reach belongs on a network only the monitoring is on.
    #[arg(long, env = "VELSTRA_CONTROLLER_METRICS", default_value = METRICS_ADDR)]
    metrics_addr: String,

    /// What this process calls itself in the leader lease.
    ///
    /// Defaults to the hostname, which is what makes a lease record readable
    /// during an incident: "which machine is acting" is the first question, and
    /// a random id answers it with a lookup. Two processes on one host must be
    /// given distinct identities — the election is correct either way (the
    /// compare-and-swap does not care what the holder is called), but a lease
    /// naming a host twice tells an operator nothing.
    #[arg(long, env = "VELSTRA_IDENTITY")]
    identity: Option<String>,

    /// How long an unrenewed lease stands before another process may take it,
    /// in seconds. Also the longest a leader's death pauses reconciliation.
    /// The leader renews at a third of it. At least 3, at most 3600: shorter
    /// leaves no room for a slow store call before a healthy leader has to
    /// stand down, and the process refuses to start.
    #[arg(long, default_value_t = 15)]
    lease_seconds: u64,

    /// Where the fabric's orchestrator answers, if this cell has one.
    ///
    /// Given, this process mirrors each tenant network to the fabric — the one
    /// fact no node can state, because it belongs to the cell rather than to any
    /// machine. Omitted, nothing is mirrored and nothing pretends to be: a cell
    /// with no fabric is a control plane that runs and programs no data plane,
    /// which is exactly what a test cell is.
    #[arg(long, env = "VELSTRA_FABRIC")]
    fabric: Option<String>,

    /// Where a Fabric agent on this machine has its configuration from. No image comes
    /// from there.
    #[arg(long, env = "VELSTRA_FABRIC_CONTROL")]
    fabric_control: Option<String>,

    /// Run without leader election, acting unconditionally.
    ///
    /// For a single-process deployment and for a developer cell, where the
    /// lease is one more thing to wait for and nothing else is contending. Never
    /// for two processes against one store — that is the case the election
    /// exists for.
    #[arg(long)]
    no_leader_election: bool,

    /// Servers that images may be fetched from without being at a public address:
    /// a name or an address, with a port unless it is 80 or 443. Repeat the flag,
    /// or separate them with commas in the variable. The nodes and pools that
    /// fetch images need the same list.
    #[arg(long, env = "VELSTRA_IMAGE_SERVERS", value_delimiter = ',')]
    image_server: Vec<String>,

    /// Ranges of the cell or its operator, separated by commas. No image is fetched
    /// from there. The API and the node agents have the same list.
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

    /// The largest image this cell takes, in GiB.
    #[arg(long, env = "VELSTRA_LARGEST_IMAGE_GIB", default_value_t = 100)]
    largest_image_gib: u64,

    /// Where to POST an alert — one JSON object per transition, `firing` or
    /// `resolved`. Nothing is posted without it.
    #[arg(long, env = "VELSTRA_ALERT_WEBHOOK")]
    alert_webhook: Option<String>,

    /// Who to mail an alert, through the sendmail binary below. Repeat the
    /// flag, or separate addresses with commas in the variable.
    #[arg(long, env = "VELSTRA_ALERT_MAIL_TO", value_delimiter = ',')]
    alert_mail_to: Vec<String>,

    /// The sender an alert mail carries.
    #[arg(
        long,
        env = "VELSTRA_ALERT_MAIL_FROM",
        default_value = "velstra-cloud@localhost"
    )]
    alert_mail_from: String,

    /// A sendmail-compatible binary; it is given the message on stdin with
    /// `-t`, so any MTA or msmtp will do.
    #[arg(
        long,
        env = "VELSTRA_ALERT_SENDMAIL",
        default_value = "/usr/sbin/sendmail"
    )]
    alert_sendmail: std::path::PathBuf,

    /// A pool is "nearly full" at this share of its capacity, in percent.
    #[arg(long, default_value_t = 80)]
    alert_pool_full_percent: u8,

    /// An object that has disagreed with itself for this many seconds is
    /// "stuck".
    #[arg(long, default_value_t = 900)]
    alert_stuck_after: u64,

    /// A pool whose agent has not reported for this many seconds is
    /// "unwatched" — nothing is provisioned into it and nothing released
    /// from it.
    #[arg(long, default_value_t = 600)]
    alert_pool_silent_after: u64,
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();

    let args = Args::parse();
    let image_servers = match velstra_cloud_fetch::internal_servers(&args.image_server) {
        Ok(servers) => servers,
        Err(error) => {
            error!(%error, "refusing this --image-server");
            std::process::exit(2);
        }
    };
    let reserved = match velstra_cloud_model::network::reserved_networks(
        &args.reserved_network,
        &args.module_reserved_network,
    ) {
        Ok(ranges) => ranges,
        Err(error) => {
            error!(%error, "refusing to start");
            std::process::exit(2);
        }
    };
    // Checked before anything is opened, so a timing under which a healthy
    // leader would flap is a refusal to start rather than an incident.
    let election_config = ElectionConfig::for_lease(Duration::from_secs(args.lease_seconds));
    if !args.no_leader_election
        && let Err(error) = election_config.validate()
    {
        error!(%error, lease_seconds = args.lease_seconds, "refusing this --lease-seconds");
        std::process::exit(2);
    }
    let config = LoopConfig {
        resync: Duration::from_secs(args.resync_interval),
        rate: Duration::from_millis(args.rate_limit_ms),
        ..LoopConfig::default()
    };
    let metrics = Metrics::new();

    // Everything above the `Store` trait is written against etcd semantics —
    // monotonic revisions, compare-and-swap, watch from a revision — which is
    // why choosing a backend here changes nothing below it.
    let store: Arc<dyn Store> = match velstra_cloud_store::open(&args.store).await {
        Ok(store) => store,
        Err(error) => {
            error!(%error, store = %args.store, "cannot reach the state store");
            std::process::exit(1);
        }
    };
    let cell = args.cell.as_str();

    let (stop, shutdown) = watch::channel(false);
    // Before the campaign starts: a process told to stop the moment it wins has
    // a lease to give back.
    let asked = asked_to_stop();

    // Exactly one process acts; the others stand ready. Every controller below
    // is gated on this, so a follower holds no watch and no queue — see
    // `runner::run_when_leading`.
    let identity = args.identity.clone().unwrap_or_else(|| {
        std::process::Command::new("hostname")
            .output()
            .ok()
            .and_then(|o| String::from_utf8(o.stdout).ok())
            .map(|h| h.trim().to_string())
            .filter(|h| !h.is_empty())
            .unwrap_or_else(|| format!("controller-{}", std::process::id()))
    });
    let (leader, election) = if args.no_leader_election {
        info!("leader election disabled; this process acts unconditionally");
        let (tx, rx) = watch::channel(true);
        // Held for the life of the process: dropping the sender would close the
        // channel and every controller would read it as a stand-down.
        std::mem::forget(tx);
        (rx, None)
    } else {
        let (rx, handle) = elect(
            store.clone(),
            cell,
            &identity,
            election_config,
            shutdown.clone(),
        );
        info!(identity = %identity, lease_s = args.lease_seconds, "campaigning for the cell");
        (rx, Some(handle))
    };
    let mut tasks = tokio::task::JoinSet::new();
    // The one list of controllers, shared with the development cell — see
    // `wiring`. What this process adds is the election in front of them.
    let wiring = velstra_cloud_controller::wiring::Cell {
        store: store.clone(),
        region: args.region.clone(),
        cell: args.cell.clone(),
        fabric: args.fabric.clone(),
        releases_dir: args.releases_dir.clone(),
        node: args.node.clone().filter(|n| !n.trim().is_empty()),
        images: velstra_cloud_controller::image::HttpVerifier::new(
            velstra_cloud_fetch::Fetcher::new(image_servers)
                .reserving(reserved)
                .keeping_off_endpoints(talks_to(&args))
                .await
                .keeping_off(velstra_cloud_controller::image::nodes_at(
                    store.clone(),
                    &args.cell,
                )),
            args.largest_image_gib.saturating_mul(1 << 30),
        ),
    };
    let alerts = velstra_cloud_controller::alerts::Config {
        targets: velstra_cloud_controller::alerts::Targets {
            webhook: args.alert_webhook.clone(),
            mail_to: args
                .alert_mail_to
                .iter()
                .map(|a| a.trim().to_string())
                .filter(|a| !a.is_empty())
                .collect(),
            mail_from: args.alert_mail_from.clone(),
            sendmail: args.alert_sendmail.clone(),
        },
        rules: velstra_cloud_controller::alerts::Rules {
            pool_full_percent: args.alert_pool_full_percent,
            stuck_after: std::time::Duration::from_secs(args.alert_stuck_after),
            pool_silent_after: std::time::Duration::from_secs(args.alert_pool_silent_after),
            ..Default::default()
        },
    };
    if alerts.targets.is_empty() {
        info!("alerts are judged but nobody is told: no --alert-webhook or --alert-mail-to");
    }
    let loops = velstra_cloud_controller::wiring::Loops {
        config,
        metrics: metrics.clone(),
        shutdown: shutdown.clone(),
        leader: leader.clone(),
        alerts,
    };
    for (name, task) in velstra_cloud_controller::wiring::every_controller(&wiring, &loops) {
        tracing::debug!(controller = name, "starting");
        tasks.spawn(task);
    }

    // A seed that names the setting and leaves it blank has not answered it.
    let metrics_addr = match args.metrics_addr.trim() {
        "" => METRICS_ADDR,
        stated => stated,
    };
    if metrics_addr != "off" {
        tasks.spawn(serve_metrics(
            metrics_addr.to_string(),
            metrics.clone(),
            shutdown.clone(),
        ));
    }

    info!(
        cell = args.cell,
        region = args.region,
        resync_seconds = args.resync_interval,
        "controllers running"
    );

    let failed = tokio::select! {
        signal = asked => {
            info!(signal, "stopping");
            false
        },
        result = tasks.join_next() => {
            error!(?result, "a controller stopped on its own");
            true
        },
    };
    let _ = stop.send(true);
    tasks.shutdown().await;
    // Awaited, not aborted: the campaign releases the lease on its way out, so a
    // planned restart costs a follower one poll instead of a whole lease. Aborting
    // here would throw that away and make every deliberate restart look like a
    // crash to the rest of the cell.
    if let Some(election) = election {
        let _ = election.await;
    }
    // A worker panic used to take the whole process down with exit status 0.
    // systemd's Restart=on-failure then left every controller off indefinitely.
    if failed {
        std::process::exit(1);
    }
}

async fn serve_metrics(addr: String, metrics: Metrics, mut shutdown: watch::Receiver<bool>) {
    let app = axum::Router::new().route(
        "/metrics",
        axum::routing::get(move || {
            let metrics = metrics.clone();
            async move { metrics.render() }
        }),
    );
    let listener = match tokio::net::TcpListener::bind(&addr).await {
        Ok(listener) => listener,
        Err(error) => {
            error!(addr, %error, "cannot serve metrics");
            return;
        }
    };
    info!(addr, "serving metrics");
    let served = axum::serve(listener, app).with_graceful_shutdown(async move {
        let _ = shutdown.changed().await;
    });
    if let Err(error) = served.await {
        error!(%error, "the metrics server stopped");
    }
}

/// What this process connects to, as `host:port`.
fn talks_to(args: &Args) -> Vec<String> {
    let fabric = [&args.fabric, &args.fabric_control].into_iter().flatten();
    std::iter::once(&args.store)
        .chain(fabric)
        .map(String::as_str)
        .flat_map(velstra_cloud_fetch::endpoints_of)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_talks_to_each_store_and_each_fabric_controller() {
        let args = |fabric: &str| {
            let store = "https://10.0.0.1:2379, https://10.0.0.2:2379";
            let control = ["--fabric-control", "https://10.0.1.3:50051"];
            let named = ["controller", "--store", store, "--fabric", fabric];
            Args::parse_from(named.into_iter().chain(control))
        };
        let stores = ["10.0.0.1:2379", "10.0.0.2:2379"];
        let three = args("https://a.example:50052,https://b.example:50052, https://10.0.0.3:50052");
        let fabric = ["a.example:50052", "b.example:50052", "10.0.0.3:50052"];
        let control = ["10.0.1.3:50051"];
        assert_eq!(talks_to(&three), [&stores[..], &fabric, &control].concat());
        assert_eq!(talks_to(&args("")), [&stores[..], &control].concat());
    }

    /// Public addresses, so nothing but this keeps an image from coming from there. The
    /// one name nobody knows may be that of any address.
    #[tokio::test]
    async fn no_image_comes_from_any_of_three_fabric_controllers() {
        const LOST: &str = "http://lost.velstra.invalid:50052";
        let refused = async |fabric: &str, url: &str| {
            let args = Args::parse_from(["controller", "--fabric", fabric]);
            let fetcher = velstra_cloud_fetch::Fetcher::new(vec![]);
            let fetcher = fetcher.keeping_off_endpoints(talks_to(&args)).await;
            let refused = fetcher.open(url, 1).await.err().expect(url);
            refused.detail().to_string()
        };
        let known = "http://8.8.4.4:50052,http://9.9.9.9:50052, http://[2620:fe::fe]:50052";
        for fabric in [known.to_string(), format!("{LOST},{known}")] {
            for (url, which) in [
                ("http://8.8.4.4/image", "8.8.4.4:50052"),
                ("http://9.9.9.9/image", "9.9.9.9:50052"),
                ("http://[2620:fe::fe]/image", "[2620:fe::fe]:50052"),
            ] {
                let why = refused(&fabric, url).await;
                assert!(why.contains(which), "{url}: {why}");
            }
        }
        let why = refused(&format!("{LOST},{known}"), "http://8.8.8.8/image").await;
        assert!(why.contains("lost.velstra.invalid:50052 does not"), "{why}");
    }
}
