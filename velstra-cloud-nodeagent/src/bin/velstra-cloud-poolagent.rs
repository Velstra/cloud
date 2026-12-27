//! The pool agent, as a process.
//!
//! [`velstra_cloud_nodeagent::pool::PoolAgent`] existed, was tested, and had no
//! `main`. The only thing that ever constructed one was the e2e harness, with
//! the fake — so a cell could hold a Pool object and a Volume object and there
//! was no process anywhere that would put a byte on a disk. This is that
//! process.
//!
//! It is deliberately **not** part of the node agent. A pool is not a machine:
//! several nodes reach one Ceph pool, one node may export three volume groups.
//! Tying storage to whichever hypervisor happened to be asked is how a volume
//! becomes unreachable the moment that node is drained.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use clap::{Parser, ValueEnum};
use velstra_cloud_fetch::Fetcher;
use velstra_cloud_nodeagent::{
    api_cell::ApiCell,
    cell::{PoolReader, StorePool},
    ceph_pool::{CephConfig, CephPool},
    directory_pool::DirectoryPool,
    disk_image::{Recorded, check_cached},
    image_fetch::Fetching,
    keeping,
    lvm_pool::{LvmConfig, LvmPool},
    pool::{FakePool, PoolAgent, PoolConfig, Storage},
};
use velstra_cloud_store::Store;

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum Backend {
    /// A directory of qcow2 files, made with `qemu-img`. Needs a writable
    /// directory and nothing else.
    Directory,
    /// An RBD pool in a Ceph cluster. Volumes are copy-on-write clones of an
    /// image that lives once in the cluster, so nothing is copied per node and
    /// every node reaches every image.
    Ceph,
    /// Logical volumes in one LVM volume group. A guest is handed the device
    /// itself — no image format between it and the disk — and the volume group
    /// is what most single-machine estates already have.
    Lvm,
    /// A pool in a process. Everything it holds dies with it — useful for
    /// exercising the loop and for nothing else.
    Fake,
}

#[derive(Debug, Parser)]
#[command(
    name = "velstra-cloud-poolagent",
    about = "Owns one storage pool: provisions what is asked for, reports what is there"
)]
struct Args {
    /// Where the state lives: `memory`, or one or more etcd endpoints.
    #[arg(long, env = "VELSTRA_STORE", default_value = "memory")]
    store: String,

    /// This pool's id. It must match the id in the pool object, because that is
    /// what every volume is written against.
    #[arg(long, env = "VELSTRA_POOL")]
    pool: String,

    #[arg(long, env = "VELSTRA_CELL", default_value = "cell-1")]
    cell: String,

    #[arg(long, env = "VELSTRA_REGION", default_value = "eu-central")]
    region: String,

    #[arg(long, env = "VELSTRA_POOL_BACKEND", value_enum, default_value_t = Backend::Directory)]
    backend: Backend,

    /// Where volumes live, for the directory backend. Copies live in
    /// `snapshots/` underneath it, and the whole directory belongs to the
    /// platform.
    #[arg(
        long,
        env = "VELSTRA_POOL_DIR",
        default_value = "/var/lib/velstra/pool"
    )]
    dir: PathBuf,

    /// Where an image named by a volume is found. The same directory a node
    /// agent publishes images into, so a node and a pool on one machine share
    /// one copy rather than keeping two.
    #[arg(long, default_value = "/var/lib/velstra/images")]
    images: PathBuf,

    /// Servers that images may be fetched from without being at a public address:
    /// a name or an address, with a port unless it is 80 or 443. Repeat the flag,
    /// or separate them with commas in the variable. The controller, which reads
    /// every image first, needs the same list.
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

    /// How much stays free on the disk that images are fetched to, in GiB.
    #[arg(long, env = "VELSTRA_IMAGE_RESERVE_GIB", default_value_t = 5)]
    image_reserve_gib: u64,

    /// The LVM volume group volumes are made in, for the lvm backend.
    #[arg(long, env = "VELSTRA_LVM_GROUP")]
    lvm_group: Option<String>,

    /// A thin pool inside that group, if there is one.
    ///
    /// It changes what a snapshot costs and how it fails: a thick snapshot
    /// reserves its own space up front and is dropped by the kernel when it
    /// fills, a thin one costs nothing until something is written. Said rather
    /// than detected, because using a thin pool that exists for something else
    /// is not this agent's decision to make.
    #[arg(long, env = "VELSTRA_LVM_THIN_POOL")]
    lvm_thin_pool: Option<String>,

    /// The RBD pool volumes and their snapshots live in, for the ceph backend.
    #[arg(long, env = "VELSTRA_CEPH_POOL", default_value = "velstra-volumes")]
    ceph_pool: String,

    /// The RBD pool images live in.
    ///
    /// Separate from `--ceph-pool` on purpose: an image is written once and read
    /// for years, a volume is written constantly, and the two want different
    /// replication, placement and quota. Clones across pools cost nothing.
    #[arg(
        long,
        env = "VELSTRA_CEPH_IMAGE_POOL",
        default_value = "velstra-images"
    )]
    ceph_image_pool: String,

    /// The Ceph client to act as. Its keyring has to be where `rbd` looks —
    /// this agent does not manage credentials, because a process that could
    /// write its own keyring could grant itself a cluster.
    #[arg(long, env = "VELSTRA_CEPH_USER", default_value = "client.admin")]
    ceph_user: String,

    /// `ceph.conf`, when it is not in the default place.
    #[arg(long, env = "VELSTRA_CEPH_CONF")]
    ceph_conf: Option<String>,

    /// Publish an image into the cluster and exit, instead of running the agent.
    ///
    /// The image service, such as it is. Takes the resource name and the file,
    /// verifies the file against the digest the image carries, and leaves a
    /// protected `@base` snapshot every volume can clone from.
    ///
    /// The digest comes from `--digest` when the name does not carry one, which
    /// is the ordinary case: an image the API minted is called
    /// `debian-13-cbf3e1f5` and a capture is `<label>-sha256-<hex>`.
    ///
    ///   --import-image projects/p1/images/debian-13-cbf3e1f5 \
    ///     --digest sha256:cbf3e1f5… --from ./noble.raw
    #[arg(long, requires = "import_from")]
    import_image: Option<String>,

    /// The file `--import-image` publishes.
    #[arg(long = "from")]
    import_from: Option<PathBuf>,

    /// The digest the file must hash to — `sha256:<hex>` or `sha512:<hex>`,
    /// the image's own `spec.digest`. Taken from the image's name when it is
    /// one, which most names are not.
    #[arg(long)]
    digest: Option<String>,

    /// Hold the images in this directory against the cell's records, say what
    /// was found, and exit. Changes nothing.
    ///
    /// The records come from `--api` or `--store`, as for the agent itself.
    /// Without one of them the formats are named and nothing is compared.
    #[arg(long, value_name = "DIR")]
    check_images: Option<PathBuf>,

    /// What the file is — the image's own `spec.format`. A file that turns out
    /// to be something else is refused.
    #[arg(long, value_enum, default_value_t = Format::Raw)]
    format: Format,

    /// The format of a backup that does not say, when the pool that made it is
    /// gone and cannot say either. Without it such a backup is not restored.
    #[arg(long, value_enum)]
    unrecorded_backups: Option<Format>,

    /// What the fake backend claims to hold. Ignored by every real one, which
    /// measures the filesystem instead.
    #[arg(long, default_value = "1000")]
    fake_capacity_gib: u64,

    /// Read the cell through the API instead of the store, and be handed only
    /// this pool's share.
    ///
    /// Without it, this agent lists every volume and every snapshot in the cell
    /// on every pass — so its load grows with the cell rather than with what it
    /// holds. With it, the API serves every agent from one watch per collection
    /// and hands each one its own objects.
    ///
    /// Writes still go straight to the store either way: a pool's writes are
    /// already proportional to its own work.
    #[arg(long, env = "VELSTRA_API_URL")]
    api: Option<String>,

    /// The Fabric controllers this machine is told of. This agent does not ask them, but
    /// no image comes from there.
    #[arg(long, env = "VELSTRA_FABRIC")]
    fabric: Option<String>,

    /// The same for where a Fabric agent on this machine has its configuration from.
    #[arg(long, env = "VELSTRA_FABRIC_CONTROL")]
    fabric_control: Option<String>,

    /// The bearer token for `--api`. A file rather than a flag, so it is not in
    /// anybody's process list.
    ///
    /// Defaults to where `velstra-cloud-node setup` writes it. A machine that
    /// has been set up should not have to say this again — and on the sealed
    /// appliance it must not have to, because the unit there is started bare
    /// and every answer comes from the seed.
    #[arg(
        long,
        env = "VELSTRA_POOL_TOKEN_FILE",
        default_value = "/etc/velstra/pool-token"
    )]
    api_token_file: PathBuf,

    /// Periodic reconciliation fallback; watched changes are handled immediately.
    #[arg(long, default_value = "30")]
    resync_secs: u64,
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

    if let Some(dir) = &args.check_images {
        return check_images(&args, dir).await;
    }

    // Publishing an image is a one-shot act, not a loop, so it happens here and
    // exits rather than being a mode the agent runs in.
    if let (Some(image), Some(file)) = (&args.import_image, &args.import_from) {
        std::fs::File::open(file)
            .map_err(|e| format!("--from {} cannot be read: {e}", file.display()))?;
        let ceph = CephPool::new(ceph_config(&args));
        // The name is a fallback, not the source: it is one only for an image
        // an image-source published.
        let digest = args.digest.clone().unwrap_or_else(|| image.clone());
        return match ceph
            .import_image(image, &digest, file, args.format.into())
            .await
        {
            Ok(true) => {
                tracing::info!(image, pool = %args.ceph_image_pool, "published");
                Ok(())
            }
            Ok(false) => {
                tracing::info!(image, "already in the cluster and clonable; nothing to do");
                Ok(())
            }
            Err(e) => Err(format!("{e}").into()),
        };
    }

    let storage: Arc<dyn Storage> = match args.backend {
        Backend::Directory => {
            // Said out loud and early: a pool agent that cannot write where it
            // was pointed should fail here rather than on the first volume
            // somebody creates.
            std::fs::create_dir_all(&args.dir)
                .map_err(|e| format!("cannot use {} as a pool: {e}", args.dir.display()))?;
            tracing::info!(dir = %args.dir.display(), images = %args.images.display(), "directory pool");
            Arc::new(DirectoryPool::new(args.dir.clone(), args.images.clone()))
        }
        Backend::Ceph => {
            tracing::info!(
                pool = %args.ceph_pool,
                images = %args.ceph_image_pool,
                user = %args.ceph_user,
                "ceph pool"
            );
            let ceph = CephPool::new(ceph_config(&args));
            ceph.remove_leftovers().await;
            Arc::new(ceph)
        }
        Backend::Lvm => {
            let Some(group) = args.lvm_group.clone() else {
                // Refused here rather than on the first volume: a pool agent
                // that does not know which volume group it is for cannot be
                // pointed at one later without a restart, and a machine usually
                // has more than one.
                return Err(
                    "--lvm-group names the volume group this pool makes its volumes in, \
                            and the lvm backend has no default for it: a machine may have several \
                            and guessing would put a tenant's bytes in whichever came first"
                        .into(),
                );
            };
            let mut config = LvmConfig::new(&group);
            config.thin_pool = args.lvm_thin_pool.clone();
            // The same directory the other two backends use, and the one the
            // node agent publishes into: a volume from an image reads the file
            // the node already fetched.
            config.images = Some(args.images.clone());
            tracing::info!(
                group = %group,
                thin = ?config.thin_pool,
                "lvm pool"
            );
            Arc::new(LvmPool::new(config))
        }
        Backend::Fake => {
            tracing::warn!(
                "using the fake pool: nothing is written to a disk and everything it \
                 holds dies with this process"
            );
            Arc::new(FakePool::new(args.fake_capacity_gib))
        }
    };

    let mut config = PoolConfig::new(&args.pool, &args.region, &args.cell);
    config.resync = Duration::from_secs(args.resync_secs);
    config.unrecorded_backups = args.unrecorded_backups.map(Into::into);
    config.fetching = Fetching::new(
        keeping::keeping_off_and_looking(
            Fetcher::new(velstra_cloud_fetch::internal_servers(&args.image_server)?),
            kept_off(&args)?,
        ),
        args.image_reserve_gib.saturating_mul(1 << 30),
    );
    let agent = match &args.api {
        Some(url) => {
            let token = api_token(&args)?;
            let cell = Arc::new(ApiCell::for_pool(url, &token, &args.pool)?);
            // No store at all. A pool on any machine but the control plane's has
            // no etcd to open, and opening one anyway is what this agent used to
            // do — it died with `invalid uri: empty string` on a machine whose
            // seed named an API and no store, which is exactly the machine the
            // setup wizard offers when somebody answers `pool` on a second box.
            //
            // The in-memory store is what the typed stores are built over so
            // that their *types* still exist; nothing is written to it, because
            // every write goes through the sink below. It is never read either:
            // reading is the `ApiCell`'s.
            let nowhere: Arc<dyn Store> = Arc::new(velstra_cloud_store::MemoryStore::new());
            PoolAgent::reading(nowhere, config, storage, cell.clone()).through(cell)
        }
        None => {
            let store: Arc<dyn Store> = velstra_cloud_store::open(&args.store).await?;
            PoolAgent::new(store, config, storage)
        }
    };
    match &args.api {
        Some(url) => {
            tracing::info!(api = %url, pool = %args.pool, "reading this pool's share through the API")
        }
        None => tracing::warn!(
            "reading the store directly: this agent lists every volume and snapshot in the cell \
             on every pass. Point it at the API with --api to be handed only its own."
        ),
    }

    use velstra_cloud_nodeagent::signals;
    let asked = signals::stop_within(signals::GRACE);
    tracing::info!(pool = agent.pool(), cell = args.cell, "pool agent running");
    agent
        .run(async {
            let signal = asked.await;
            tracing::info!(signal, "stopping");
        })
        .await;
    Ok(())
}

/// This pool's token for `--api`.
fn api_token(args: &Args) -> Result<String, String> {
    // Named in the error, because the default is a path nobody typed: "reading
    // /etc/velstra/pool-token: No such file" is an instruction, where "--api
    // needs --api-token-file" — what this said while the flag was optional —
    // sends somebody to look for a flag that the seed was supposed to make
    // unnecessary.
    let token = std::fs::read_to_string(&args.api_token_file).map_err(|e| {
        format!(
            "reading this pool's token from {}: {e} — the API refuses an unauthenticated \
             reader, and finding that out as an empty pool is the worst way to learn it",
            args.api_token_file.display()
        )
    })?;
    Ok(token.trim().to_string())
}

/// The images the cell has a record of, if this was told how to ask.
async fn recorded_images(args: &Args) -> Result<Vec<Recorded>, Box<dyn std::error::Error>> {
    let images = match &args.api {
        Some(url) => {
            PoolReader::images(&ApiCell::for_pool(url, &api_token(args)?, &args.pool)?).await?
        }
        None if args.store != "memory" => {
            let store = velstra_cloud_store::open(&args.store).await?;
            StorePool::new(store, &args.cell).images().await?
        }
        None => Default::default(),
    };
    if !images.is_whole() {
        println!(
            "{} cannot be read, so nothing is compared with it",
            velstra_cloud_model::unread::names(&images.unreadable)
        );
    }
    Ok(images
        .into_iter()
        .filter_map(|image| {
            Some(Recorded {
                stored: velstra_cloud_model::images::stored_name(&image.spec.digest)?,
                name: image.meta.name.to_string(),
                format: image.spec.format,
            })
        })
        .collect())
}

async fn check_images(args: &Args, dir: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let records = recorded_images(args).await?;
    if records.is_empty() {
        println!("no image records to compare with: give --api or --store as for the agent");
    }
    let found = check_cached(dir, &records)?;
    for image in &found {
        println!("{}", image.said);
    }
    println!(
        "Only this directory was read. Images already imported into Ceph are imported once more \
         when they are next used, and other machines have caches of their own."
    );
    match found.iter().filter(|image| !image.is_usable).count() {
        0 => Ok(()),
        n => Err(format!("{n} of the images in {} would be refused", dir.display()).into()),
    }
}

#[derive(Clone, Copy, Debug, clap::ValueEnum)]
enum Format {
    Raw,
    Qcow2,
}

impl From<Format> for velstra_cloud_model::resources::ImageFormat {
    fn from(format: Format) -> Self {
        match format {
            Format::Raw => Self::Raw,
            Format::Qcow2 => Self::Qcow2,
        }
    }
}

/// The cluster this agent was pointed at.
///
/// One place, because the import path and the agent path both need it and two
/// copies would be two chances to point them at different pools.
/// Where no image comes from: what this agent and its machine talk to themselves.
fn kept_off(args: &Args) -> Result<keeping::Told, String> {
    let others = [&args.api, &args.fabric, &args.fabric_control];
    let endpoints = std::iter::once(&args.store).chain(others.into_iter().flatten());
    let ceph = args.ceph_conf.as_ref().map(PathBuf::from);
    let ceph = ceph.unwrap_or_else(|| PathBuf::from("/etc/ceph/ceph.conf"));
    Ok(keeping::Told {
        endpoints: endpoints
            .flat_map(|urls| velstra_cloud_fetch::endpoints_of(urls))
            .collect(),
        resolv_confs: vec![PathBuf::from("/etc/resolv.conf")],
        ceph_confs: vec![ceph],
        reserved: velstra_cloud_model::network::reserved_networks(
            &args.reserved_network,
            &args.module_reserved_network,
        )?,
    })
}

fn ceph_config(args: &Args) -> CephConfig {
    let mut config = CephConfig::new(&args.ceph_pool, &args.ceph_image_pool);
    config.user = args.ceph_user.clone();
    config.conf = args.ceph_conf.clone();
    // The same directory the directory pool uses, and the same one the node
    // agent publishes into. It is what lets a volume-from-image work without
    // an operator having imported the image by hand first.
    config.images = Some(args.images.clone());
    config
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_image_comes_from_a_range_of_the_module_or_of_this_machine() {
        let ranges = [
            ["--reserved-network", "10.20.0.0/16"],
            ["--module-reserved-network", "fd00:20::/32"],
        ];
        let named = ["agent", "--pool", "a"].into_iter();
        let args = Args::parse_from(named.chain(ranges.into_iter().flatten()));
        let reserved = kept_off(&args).unwrap().reserved;
        let reserved: Vec<String> = reserved.iter().map(|range| range.to_string()).collect();
        assert_eq!(reserved, ["10.20.0.0/16", "fd00:20::/32"]);
    }

    #[test]
    fn no_image_comes_from_what_its_machine_is_told_of() {
        let named = [
            ("--pool", "a"),
            ("--store", "https://10.0.0.1:2379,https://10.0.0.2:2379"),
            ("--api", "https://api.example"),
            (
                "--fabric",
                "https://a.example:50052, https://b.example:50052",
            ),
            ("--fabric-control", "https://c.example:50051"),
        ];
        let named = named.into_iter().flat_map(|(name, value)| [name, value]);
        let args = Args::parse_from(["agent"].into_iter().chain(named));
        assert_eq!(
            kept_off(&args).unwrap().endpoints,
            [
                "10.0.0.1:2379",
                "10.0.0.2:2379",
                "api.example:443",
                "a.example:50052",
                "b.example:50052",
                "c.example:50051",
            ]
        );
    }
}
