//! What both hypervisor backends need from the machine underneath them.
//!
//! Cloud Hypervisor and QEMU differ in how a guest is described and how it is
//! spoken to, and in almost nothing else: both keep a directory per guest, both
//! boot from an image this node hashed itself, both put the guest in a
//! transient systemd unit so it outlives the agent, and both read their capacity
//! out of `/proc` and `/sys`. That shared half lives here so the two backends
//! are readable as what they actually are — two ways of talking to a VMM —
//! rather than two copies of a node.
//!
//! Nothing in this module remembers anything. Every function either changes the
//! machine or asks it a question; the answers to "what is running", "what is
//! listening" and "where" all come from systemd and the filesystem, which is
//! the same rule the rest of the crate follows and the reason a restarted agent
//! needs no catch-up.

use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsString,
    path::{Path, PathBuf},
};

use sha2::Sha256;
use tokio::io::AsyncReadExt;
use velstra_cloud_model::{meta::Timestamp, resources::ImageFormat};

use crate::{
    disk_image::{Disk, check_image, convert_image},
    disk_transfer::{DiskHere, is_set_aside},
    file_calls::on_file_within,
    host::{HostError, Result, VmRequest},
    image_fetch::{Arrived, arriving_as, forget_unfinished},
    progress, root_id,
};

/// Whose systemd runs the guests.
///
/// A production node runs them in the system manager, where a node's cgroup
/// limits and its slice live. A development node has no root and must still be
/// able to start something — and a platform whose data path can only be
/// exercised as root is a platform almost nobody exercises.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Scope {
    #[default]
    System,
    /// `systemd-run --user`, so a guest can be started by whoever is logged in.
    User,
}

impl Scope {
    /// The flag this scope adds to every systemd call, if any. One place, so
    /// the four call sites cannot drift into asking two different managers
    /// about one unit — which reads as "the guest vanished".
    fn flag(self) -> Option<&'static str> {
        match self {
            Scope::System => None,
            Scope::User => Some("--user"),
        }
    }
}

/// How a guest gets from powered-off to running its own code.
///
/// This used to be one `firmware: PathBuf` handed to both backends, and the two
/// of them read it differently in a way nobody could see until a guest was
/// actually started. Cloud Hypervisor's `--kernel` accepts either a Linux kernel
/// or a firmware blob; QEMU's `-kernel` accepts **only** a kernel, and a
/// firmware belongs on `-bios`. So the default — Cloud Hypervisor's
/// firmware — was being passed to QEMU as if it were a Linux kernel.
///
/// The observable result, on this machine, with a stock Alpine cloud image:
/// nothing at all. No boot, and — because a directly-booted kernel gets no
/// `console=` unless somebody supplies one — not one byte on the serial either.
/// The same image booted in seconds through its own bootloader.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Boot {
    /// The guest boots itself: its own bootloader runs off its disk, and it
    /// chooses its kernel, its root and its console. This is what every stock
    /// cloud image expects, so it is the sane default for a platform that runs
    /// images it did not build.
    ///
    /// `None` means the VMM's built-in firmware, which is the right answer for
    /// QEMU (SeaBIOS) and not an answer at all for Cloud Hypervisor, which has
    /// none and must be given one.
    Firmware(Option<PathBuf>),
    /// Direct kernel boot: the host supplies the kernel, and with it the command
    /// line, because a kernel started this way has no bootloader to write one.
    ///
    /// The `cmdline` is not optional in practice even though the type allows an
    /// empty one: without `root=` the kernel cannot mount anything, and without
    /// `console=` it cannot say so.
    Kernel {
        kernel: PathBuf,
        cmdline: String,
        initrd: Option<PathBuf>,
    },
}

/// Where a guest's things live and what it is called on this host.
///
/// Shared by both backends: `binary` and `firmware` mean "the VMM" and "what it
/// boots", and each backend reads them its own way.
#[derive(Clone, Debug)]
pub struct Layout {
    /// One directory per guest: `{run_dir}/{slug}/`.
    pub run_dir: PathBuf,
    /// Where the sockets of this machine's guests are made, when `run_dir` is
    /// more than this machine's. `None` keeps them beside the disk. See
    /// [`crate::guest_sockets`].
    pub sockets_dir: Option<PathBuf>,
    /// Verified images, named by their digest. Nothing else is ever in here.
    pub image_dir: PathBuf,
    /// Where an image arrives before it has been verified.
    pub incoming_dir: PathBuf,
    pub slice: String,
    pub binary: String,
    /// Which systemd starts the guests. See [`Scope`].
    pub scope: Scope,
    /// How a guest is started.
    ///
    /// Whatever paths this names must exist at the **same place on both
    /// machines** for a migration: the guest's saved configuration names them,
    /// and the destination resolves those names against its own filesystem.
    pub boot: Boot,
    /// What this node offers for guest disks. Not derivable from `std` without
    /// `statvfs`, so it is configured rather than guessed at.
    pub disk_gib: u64,
    /// The address other nodes reach this one at for a migration.
    ///
    /// `None` means this node only accepts a transfer over a unix socket — one
    /// machine, which is what an in-place VMM upgrade is. A node that should
    /// accept guests from elsewhere has to say where it can be reached, because
    /// nothing on the machine can tell which of its addresses its peers route
    /// to.
    pub migration_address: Option<String>,
    /// The ports a receiver may bind. One guest arriving needs one port, and a
    /// node that has run out says so rather than picking one at random and
    /// colliding with something.
    pub migration_ports: std::ops::Range<u16>,
    /// Where the certificates for an encrypted transfer live. TLS is only
    /// available over TCP — over a unix socket both VMMs refuse it — so this is
    /// ignored for a local move rather than silently downgrading it.
    pub migration_tls_dir: Option<PathBuf>,
    /// How this node reaches Ceph, for a guest whose disk is an RBD image.
    ///
    /// Here rather than on the VMM for the same reason [`Self::boot`] is: a
    /// migration's destination has to open the *same* volume, so this has to be
    /// part of what a node is rather than part of one call. Empty is the
    /// ordinary answer and means QEMU's own defaults, which is right on a
    /// machine where Ceph was installed the usual way.
    pub ceph: crate::ceph_access::CephAccess,
    /// For how long guests may be started here. See [`crate::lease`].
    pub lease: crate::lease::Lease,
    /// How long a VMM may say nothing before a guest that should run is taken
    /// out of it and started again. See [`crate::guest_units::Silences`].
    pub patience: std::time::Duration,
}

impl Default for Layout {
    fn default() -> Self {
        Self {
            run_dir: PathBuf::from("/var/lib/velstra/instances"),
            sockets_dir: None,
            image_dir: PathBuf::from("/var/lib/velstra/images"),
            incoming_dir: PathBuf::from("/var/lib/velstra/images/incoming"),
            slice: "velstra-vm.slice".to_string(),
            binary: "cloud-hypervisor".to_string(),
            scope: Scope::System,
            boot: Boot::Firmware(Some(PathBuf::from(
                velstra_cloud_wire::hypervisor::CLOUD_HYPERVISOR_FIRMWARE,
            ))),
            disk_gib: 0,
            migration_address: None,
            migration_ports: 4900..4951,
            migration_tls_dir: None,
            ceph: crate::ceph_access::CephAccess::default(),
            lease: crate::lease::Lease::default(),
            patience: std::time::Duration::from_secs(180),
        }
    }
}

const ROOT_DISK: &str = "root.raw";
const CONSOLE_LOG: &str = "console.log";

impl Layout {
    pub fn dir(&self, instance: &str) -> PathBuf {
        self.run_dir.join(slug(instance))
    }

    pub fn disk(&self, instance: &str) -> PathBuf {
        self.dir(instance).join(ROOT_DISK)
    }

    /// Where the root disk of a guest is, whether that is a volume or its own file.
    pub fn root_of(&self, request: &VmRequest) -> String {
        let own = || self.disk(&request.instance).display().to_string();
        request.boot_disk.clone().unwrap_or_else(own)
    }

    /// Where the guest's serial output is kept.
    ///
    /// Every guest gets one, always. Without it a guest that fails to boot says
    /// nothing at all to anybody — the first time this platform started a real
    /// image, the evidence that it had not booted was an empty file that did not
    /// exist. A console is also the only thing that answers "why is it not
    /// coming up" for an image the operator did not build.
    pub fn console(&self, instance: &str) -> PathBuf {
        self.dir(instance).join(CONSOLE_LOG)
    }

    /// The guest's serial line, as something that can be attached to.
    ///
    /// Beside the log rather than instead of it. The log is what a dead guest
    /// leaves behind and it must not depend on anybody having been attached;
    /// this is what somebody who wants to *type* needs, and there is nothing to
    /// type at in a file.
    pub fn console_socket(&self, instance: &str) -> PathBuf {
        self.socket(instance, crate::guest_sockets::CONSOLE)
    }

    /// Where the guest's display listens, as VNC's own protocol on a unix
    /// socket. Beside the serial socket, and served by the same console
    /// service: the two are different lines into one guest, not different
    /// machinery.
    pub fn vnc_socket(&self, instance: &str) -> PathBuf {
        self.socket(instance, crate::guest_sockets::VNC)
    }
}

/// How long a file may take to be looked at.
pub(crate) const LOOK_TAKES: std::time::Duration = std::time::Duration::from_secs(5);

/// How long a change to the files of a guest may take that is no copy.
const CHANGE_TAKES: std::time::Duration = std::time::Duration::from_secs(15);

/// Make the directory of a guest, if it has none.
pub(crate) async fn make_guest_dir(dir: &Path) -> Result<()> {
    on_file_within(dir, LOOK_TAKES, |dir| Ok(std::fs::create_dir_all(dir)?)).await
}

/// How large a guest's disk file is, in whole gibibytes, or `None` when there is
/// none. An error when its storage does not say.
///
/// The apparent size, not what it occupies: a sparse or backing-file disk
/// takes far less room than it presents, and what a guest sees is the number
/// its spec is about.
pub async fn root_disk_gib(path: &Path) -> Result<Option<u64>> {
    let name = path.file_name().unwrap_or_default().to_os_string();
    // By its directory, as [`look_at`] asks. One of them that hangs is enough.
    let dir = path.parent().unwrap_or(path);
    on_file_within(dir, LOOK_TAKES, move |dir| size_of_disk(&dir.join(name))).await
}

fn size_of_disk(path: &Path) -> Result<Option<u64>> {
    match std::fs::metadata(path) {
        Ok(found) => Ok(Some(found.len() / GIB)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(HostError::failed(format!("{}: {e}", path.display()))),
    }
}

/// What a guest's directory has of its root disk. See [`crate::disk_transfer`].
pub async fn disk_here(dir: &Path) -> Result<Option<DiskHere>> {
    on_file_within(dir, LOOK_TAKES, |dir| {
        let names = read_dir_names(dir)?;
        let mut here = DiskHere::among(ROOT_DISK, names.iter().map(String::as_str));
        if let Some(here) = &mut here {
            crate::disk_transfer::drop_outdated(here, dir, ROOT_DISK)?;
        }
        Ok(here)
    })
    .await
}

const GIB: u64 = 1024 * 1024 * 1024;

/// What the files of a guest say about it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Look {
    /// 0 without a disk here, and nothing if that is not known.
    pub disk_gib: Option<u64>,
    pub console_tail: String,
    pub console_bytes: u64,
    /// When something was last made in its directory, for a guest whose sockets
    /// are not kept anywhere else.
    pub made_at: Option<Timestamp>,
}

/// How much of a console is kept, and above which size it is cut to that.
const CONSOLE_KEEPS: u64 = 4 << 20;
const CONSOLE_AT_MOST: u64 = 32 << 20;

/// Look at the files of all these guests, by the name of their directory.
///
/// All at once, so however many are on storage that does not answer, this takes
/// no longer than one of them. Each keeps a thread until its storage answers, and
/// is not looked at again before that. What it says about its guest is nothing,
/// and the others are not held up by it.
pub async fn look_at(
    layout: &Layout,
    dirs: &BTreeSet<String>,
    console: Console,
) -> BTreeMap<String, Look> {
    look_within(LOOK_TAKES, layout, dirs, console).await
}

/// Whether a hypervisor goes on at the end of its console when that is cut
/// short, or where it was.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Console {
    Appended,
    Written,
}

async fn look_within(
    patience: std::time::Duration,
    layout: &Layout,
    dirs: &BTreeSet<String>,
    console: Console,
) -> BTreeMap<String, Look> {
    let looks = dirs.iter().map(|name| async move {
        let dir = layout.run_dir.join(name);
        let found = on_file_within(&dir, patience, move |dir| Ok(look_into(dir, console))).await;
        let look = found.unwrap_or_else(|why| {
            tracing::warn!(guest = %unslug(name), "its files cannot be looked at: {why}");
            Look::default()
        });
        (name.clone(), look)
    });
    futures::future::join_all(looks).await.into_iter().collect()
}

fn look_into(dir: &Path, console: Console) -> Look {
    let log = dir.join(CONSOLE_LOG);
    // Before it is read: a guest that starts again and again writes to it for
    // ever, and it would fill the disk of a small host. A guest that has just
    // died still has its last words in it.
    if console == Console::Appended {
        trim_console(&log, CONSOLE_AT_MOST, CONSOLE_KEEPS);
    }
    let cap = velstra_cloud_model::resources::CONSOLE_TAIL_BYTES;
    let (console_tail, console_bytes) = console_tail(&log, cap);
    let disk = size_of_disk(&dir.join(ROOT_DISK));
    Look {
        disk_gib: disk.ok().map(|gib| gib.unwrap_or(0)),
        console_tail,
        console_bytes,
        made_at: started_at(dir),
    }
}

/// The last `cap` bytes a guest wrote to its console, and how much it wrote.
///
/// Seeks rather than reads: a guest that has been up for a month has a console
/// log measured in megabytes, and loading it to keep the last eight kibibytes
/// would make every observation pass proportional to guest uptime.
///
/// The cut lands on a byte boundary, not a character one, so the first line can
/// begin mid-UTF-8. `from_utf8_lossy` handles that — one replacement character
/// at the start of a tail is a better outcome than refusing to show a panic
/// because its first byte was inconvenient.
pub fn console_tail(path: &Path, cap: usize) -> (String, u64) {
    use std::io::{Read, Seek, SeekFrom};

    let Ok(mut file) = std::fs::File::open(path) else {
        return (String::new(), 0);
    };
    let Ok(total) = file.metadata().map(|m| m.len()) else {
        return (String::new(), 0);
    };
    let want = total.min(cap as u64);
    if file.seek(SeekFrom::End(-(want as i64))).is_err() {
        return (String::new(), total);
    }
    let mut buf = vec![0u8; want as usize];
    if file.read_exact(&mut buf).is_err() {
        return (String::new(), total);
    }
    (String::from_utf8_lossy(&buf).into_owned(), total)
}

/// Keep a guest's console log from becoming the thing that fills the host.
///
/// QEMU appends to the log for as long as the guest runs, and a guest stuck in
/// a boot loop — or simply chatty — writes for ever into a file nothing ever
/// read back whole. Above `cap`, the newest `keep` bytes are kept and the rest
/// is gone: the tail is what a console exists to show, and everything a person
/// was going to read is in it.
///
/// **Copy-truncate, not rename.** QEMU holds the file open; a renamed file is
/// one QEMU goes on writing into while a fresh one sits empty at the old name.
/// The chardev writes with `O_APPEND`, so writes that land during the shuffle
/// append after the kept tail rather than at a stale offset — the worst race
/// costs interleaving, never a hole the reader cannot see.
pub fn trim_console(path: &Path, cap: u64, keep: u64) {
    use std::io::{Read, Seek, SeekFrom, Write};

    let Ok(total) = std::fs::metadata(path).map(|m| m.len()) else {
        return;
    };
    if total <= cap {
        return;
    }
    let Ok(mut file) = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
    else {
        return;
    };
    let keep = keep.min(total);
    if file.seek(SeekFrom::End(-(keep as i64))).is_err() {
        return;
    }
    let mut tail = vec![0u8; keep as usize];
    if file.read_exact(&mut tail).is_err() {
        return;
    }
    // Start the kept tail on a line: a log whose first line is half a line
    // reads as corruption to whoever opens it.
    let from = tail
        .iter()
        .position(|b| *b == b'\n')
        .map(|i| i + 1)
        .unwrap_or(0);
    if file.set_len(0).is_err() || file.seek(SeekFrom::Start(0)).is_err() {
        return;
    }
    let _ = file.write_all(
        format!(
            "[... {} earlier bytes trimmed by the node agent ...]\n",
            total - (keep - from as u64)
        )
        .as_bytes(),
    );
    let _ = file.write_all(&tail[from..]);
    let _ = file.flush();
}

// ---- names ---------------------------------------------------------------

/// A resource name as one path segment, reversibly.
///
/// Reversible is the point: `observe` maps a directory back to the instance it
/// belongs to, so the mapping cannot be kept in a table somewhere. `~` is safe
/// because a `ResourceName` may only hold `a-z`, `0-9`, `-`, `.` and `/`.
pub fn slug(name: &str) -> String {
    name.replace('/', "~")
}

/// A resource name as a **systemd unit** name.
///
/// Not [`slug`], because systemd does not accept `~` in a unit name: it escapes
/// it to `\x7e` and hands back
/// `velstra-vm-projects\x7ep1\x7einstances\x7ei1.service`, which is what an
/// operator then has to type, quote and read in `systemctl` output while trying
/// to work out why a guest will not start. It works — systemd normalises both
/// spellings — but every one of those is a place to get it wrong by hand.
///
/// `_` is in systemd's own allowed set, so nothing is escaped and the name says
/// what it is. The path layout keeps `~`; only the unit changes, and the two
/// have no reason to match.
pub fn unit_slug(name: &str) -> String {
    name.replace('/', "_")
}

/// The resource name a unit was made for.
pub fn from_unit_slug(slug: &str) -> String {
    slug.replace('_', "/")
}

pub fn unslug(slug: &str) -> String {
    slug.replace('~', "/")
}

/// A resource name as a **QMP node-name**.
///
/// A third spelling, for the same reason there is a second one: QEMU's block
/// layer accepts only `[A-Za-z0-9\-._]` in a `node-name`, and [`slug`] produces
/// `~`. Hot-plugging a disk answered
///
/// ```text
/// Invalid node-name: 'projects~p1~volumes~data'
/// ```
///
/// and the attachment sat at `attached: false` with that sentence on it. Found
/// live, on the first attach that got far enough to be refused for a reason
/// other than a path nobody wrote.
///
/// `_` like the unit spelling, and for the identical reason: it is in the
/// allowed set, so nothing is escaped and the name still says what it is.
pub fn qmp_id(name: &str) -> String {
    name.replace(['/', '~', ':'], "_")
}

/// The resource name a QMP id was made for, if it is one of ours.
///
/// `None` for anything that is not shaped like a resource name — the root disk,
/// a CD, whatever else a guest has attached. Guessing there would have the node
/// report a volume the cell has never heard of as open.
///
/// Lossy in principle: `_` in the original name is indistinguishable from a
/// separator. Resource ids do not carry one — see `ResourceName`'s own rules —
/// so in practice the round trip holds, and a name that broke it would be
/// reported as a volume nobody named rather than as the wrong volume.
pub fn from_qmp_id(id: &str) -> Option<String> {
    let name = id.replace('_', "/");
    let parsed = velstra_cloud_model::meta::ResourceName::parse(&name).ok()?;
    (parsed.collection() == "volumes").then_some(name)
}

// ---- images --------------------------------------------------------------

/// The digest an image commits to — which function, and the hex — whatever
/// spelling it arrives in.
///
/// Read from the image's **spec**, not from its name. It used to be parsed out
/// of the name, which forced every image to be called `sha256-<64 hex>` — a
/// name no operator wants to see in a list where they are choosing an operating
/// system. The bytes are still addressed by their digest on disk; what changed
/// is that the object above them may be called `debian-13`.
///
/// The function travels with the hex because Debian publishes only
/// `SHA512SUMS`: hashing with sha256 what an image commits to in sha512 is a
/// comparison that can never succeed, and it would fail at fetch time on a node
/// nobody is watching.
pub fn digest_of(image: &str) -> Option<velstra_cloud_model::images::Digest> {
    velstra_cloud_model::images::Digest::parse(image)
}

/// Hash a file with the function the caller names.
pub async fn hash_file(
    path: &Path,
    algorithm: velstra_cloud_model::images::Algorithm,
) -> Result<String> {
    use sha2::Digest as _;
    let mut file = tokio::fs::File::open(path).await?;
    let mut buffer = vec![0u8; 1 << 20];
    // Two hashers rather than a boxed trait object: `sha2`'s types are not
    // object safe through `Digest`, and there are exactly two of them.
    let mut sha256 = Sha256::new();
    let mut sha512 = sha2::Sha512::new();
    loop {
        let read = file.read(&mut buffer).await?;
        if read == 0 {
            break;
        }
        progress::made();
        match algorithm {
            velstra_cloud_model::images::Algorithm::Sha256 => sha256.update(&buffer[..read]),
            velstra_cloud_model::images::Algorithm::Sha512 => sha512.update(&buffer[..read]),
        }
    }
    let bytes: Vec<u8> = match algorithm {
        velstra_cloud_model::images::Algorithm::Sha256 => sha256.finalize().to_vec(),
        velstra_cloud_model::images::Algorithm::Sha512 => sha512.finalize().to_vec(),
    };
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

/// The same, for the one function this platform picks itself: a backup's
/// digest and a captured image's are ours to name, and they are sha256.
pub async fn sha256_file(path: &Path) -> Result<String> {
    hash_file(path, velstra_cloud_model::images::Algorithm::Sha256).await
}

/// Where a verified image lives on this node, if it is here.
///
/// `None` means it has not been published, which the caller must treat as "not
/// yet" rather than "boot without it": a disk made from no image is a disk with
/// no operating system on it.
pub fn image_path(layout: &Layout, digest: &str) -> Option<PathBuf> {
    let path = layout.image_dir.join(stored_as(digest)?);
    path.exists().then_some(path)
}

/// What a verified image is called on disk: `<algorithm>-<hex>`, from its
/// digest.
///
/// The digest and not the name, so two objects carrying the same bytes — a
/// project's copy of a catalogue image, the same image published twice under
/// different names — are one file on every node that has it. Names are for
/// people and there can be several; the bytes have exactly one identity.
pub fn stored_as(digest: &str) -> Option<String> {
    digest_of(digest).map(|d| d.stored())
}

/// Verify bytes that arrived in `incoming` and publish them under their digest.
///
/// Fetching them is [`crate::image_fetch`]'s job; this one's is to refuse to boot
/// anything it has not hashed itself. Identical on both backends because it is
/// about bytes on a disk and not about a hypervisor.
/// Remove a published image from this node.
///
/// Nothing did this before: a hypervisor's cache grew with every distinct
/// image ever booted on it and never shrank, on the filesystem that also holds
/// every guest's root disk.
pub fn forget_image(layout: &Layout, stored_as: &str) -> Result<()> {
    let path = layout.image_dir.join(stored_as);
    match std::fs::remove_file(&path) {
        Ok(()) => {
            tracing::info!(image = stored_as, "removed a cached image");
            Ok(())
        }
        // Already gone is the answer, not a failure.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(HostError::failed(format!("{}: {e}", path.display()))),
    }
}

/// How long ago a cached image was last written, in seconds.
///
/// The publish time in practice: nothing touches the file afterwards, so this
/// is "how long since this node fetched it" rather than "how long since a
/// guest used it". Said plainly because the difference decides what the sweep
/// above means — a base image booted daily for a year still reads as a year
/// old, and is kept only because something references it.
pub fn image_age_seconds(layout: &Layout, stored_as: &str) -> Option<u64> {
    let at = std::fs::metadata(layout.image_dir.join(stored_as)).ok()?;
    at.modified().ok()?.elapsed().ok().map(|d| d.as_secs())
}

/// Verify and publish the copy of an image under its name in the incoming directory.
pub async fn publish_image(layout: &Layout, image: &str, digest: &str) -> Result<()> {
    let expected = readable(image, digest)?;
    let name = expected.stored();
    if layout.image_dir.join(&name).exists() {
        return Ok(());
    }
    let incoming = layout.incoming_dir.join(&name);
    if !incoming.exists() {
        return Err(HostError::failed(format!(
            "no copy of {image} has arrived on this node"
        )));
    }
    verify_and_publish(layout, &incoming, image, &expected).await
}

/// The same for one that arrived in a file nobody else knows.
pub async fn accept_image(
    layout: &Layout,
    arrived: &Arrived,
    image: &str,
    digest: &str,
) -> Result<()> {
    let expected = readable(image, digest)?;
    verify_and_publish(layout, arrived.path(), image, &expected).await
}

fn readable(image: &str, digest: &str) -> Result<velstra_cloud_model::images::Digest> {
    digest_of(digest).ok_or_else(|| {
        HostError::failed(format!(
            "{image} carries no digest this node can read — `sha256:<64 hex>` or \
             `sha512:<128 hex>` — so there is nothing to verify what it downloads against"
        ))
    })
}

async fn verify_and_publish(
    layout: &Layout,
    copy: &Path,
    image: &str,
    expected: &velstra_cloud_model::images::Digest,
) -> Result<()> {
    let name = expected.stored();
    // With the function the image names, never a fixed one: an image
    // committing to a sha512 and hashed as a sha256 never matches, and the
    // rejection reads as a bad mirror rather than as this node's mistake.
    let actual = hash_file(copy, expected.algorithm).await?;
    if actual != expected.hex {
        // Kept, but out of the way. Leaving it under the name it was fetched
        // as bricked that image on that node for good: the next pass found an
        // incoming copy, hashed the same wrong bytes, refused again, and the
        // only way out was somebody deleting a file by hand. Moved aside, the
        // evidence survives and the next fetch has somewhere to land.
        //
        // One rejected copy per image, overwritten: a node that kept every bad
        // download of a bad mirror would fill the disk the guests live on.
        let rejected = layout.incoming_dir.join(format!("{name}.rejected"));
        // And if it cannot be moved aside, it goes. Leaving it warned and
        // carried on while the sentence below still promised "the copy is
        // kept as …" — so the bad bytes stayed under the incoming name, every
        // later pass re-hashed and re-refused them, and the platform said a
        // file was somewhere it was not.
        let aside = match std::fs::rename(copy, &rejected) {
            Ok(()) => true,
            Err(e) => {
                tracing::warn!(error = %e, image, "could not set the bad copy aside; removing it");
                let _ = std::fs::remove_file(copy);
                false
            }
        };
        // For whoever runs this machine. The refusal is for the image's owner.
        tracing::warn!(image, actual, "a copy is not what the image says");
        return Err(HostError::failed(format!(
            "what arrived for {image} is not {expected}. {} and the next fetch starts again.",
            if aside {
                format!("The copy is kept as {}", rejected.display())
            } else {
                "The copy could not be set aside and was removed".to_string()
            }
        )));
    }
    std::fs::create_dir_all(&layout.image_dir)?;
    // On the disk before it has a trusted name. A machine that loses its power
    // would otherwise find that name on a file with holes in it.
    tokio::fs::File::open(copy).await?.sync_all().await?;
    // The rename is the commit: a reader either sees no image or sees a
    // verified one, never a half-written file under a trusted name.
    std::fs::rename(copy, layout.image_dir.join(&name))?;
    Ok(())
}

/// Grow a root disk that already exists to `gib`, and never shrink it.
///
/// A raw file, so growing it is making it longer: the bytes past the old end
/// read as zeroes and the filesystem inside grows into them when the guest
/// next looks. Sparse, so the space is not spent until it is written.
///
/// Silent when the disk is already that big or bigger — including when it is
/// *bigger*, which is what a shrink would be, and which this refuses to do
/// rather than destroying the filesystem living on it.
pub async fn grow_disk(layout: &Layout, instance: &str, gib: u64) -> Result<()> {
    let want = gib.saturating_mul(1024 * 1024 * 1024);
    let dir = layout.dir(instance);
    let grown_from = on_file_within(&dir, CHANGE_TAKES, move |dir| {
        let path = dir.join(ROOT_DISK);
        let file = std::fs::OpenOptions::new().write(true).open(path)?;
        let now = file.metadata()?.len();
        if now >= want {
            return Ok(None);
        }
        file.set_len(want)?;
        file.sync_all()?;
        Ok(Some(now))
    });
    if let Some(now) = grown_from.await? {
        tracing::info!(
            instance,
            from_gib = now / (1024 * 1024 * 1024),
            to_gib = gib,
            "grew a root disk"
        );
    }
    Ok(())
}

/// The root disk of a guest: a sparse file of the asked-for size, made once.
pub async fn create_disk(
    layout: &Layout,
    instance: &str,
    gib: u64,
    image: Option<&Path>,
    format: ImageFormat,
) -> Result<()> {
    let dir = layout.dir(instance);
    let path = layout.disk(instance);
    make_guest_dir(&dir).await?;
    if root_disk_gib(&path).await?.is_some() {
        return Ok(());
    }
    // Written under a temporary name and renamed, so an interrupted creation
    // cannot leave a short disk that looks finished — and, now that the image
    // is copied in, cannot leave a *half-copied* one that looks bootable.
    let partial = dir.join("root.raw.partial");
    match image {
        // The disk starts life as the image. Nothing between "created" and
        // "has an operating system on it": a guest started off an empty disk
        // fails in the least legible way there is, and before this the image
        // was pulled, verified, and then never used for anything.
        Some(image) => {
            // A qcow2 image is *converted*, never copied.
            //
            // This used to be `fs::copy` whatever the image was, while the disk
            // is handed to the VMM as `format=raw` — so a qcow2 image produced a
            // root disk whose first four bytes were `QFI\xfb` and whose boot
            // sector was a qcow2 header. The guest started, found no
            // bootloader, and sat with an empty console. Nothing failed: the
            // disk was made, the VMM ran, and the platform reported a guest
            // that could never boot. Practically every public cloud image is
            // qcow2, so this was the first thing a new operator hit.
            //
            // So the record decides, and the bytes have to agree with it: the
            // digest proves *which* bytes these are and says nothing about what
            // they are.
            let image = Disk {
                path: image,
                format,
            };
            let _ = tokio::fs::remove_file(&partial).await;
            match format {
                ImageFormat::Qcow2 => {
                    let work = convert_image("qemu-img", image, Disk::raw(&partial));
                    progress::while_written(&partial, work).await?;
                }
                // Copied and not converted, so a node needs no `qemu-img` for it.
                ImageFormat::Raw => {
                    check_image(image).await?;
                    let work = tokio::fs::copy(image.path, &partial);
                    progress::while_written(&partial, work).await?;
                }
            }
        }
        None => {
            tokio::fs::File::create(&partial).await?;
        }
    }
    let file = tokio::fs::OpenOptions::new()
        .write(true)
        .open(&partial)
        .await?;
    // Grow, never shrink: the image may already be larger than the size asked
    // for, and truncating it would cut the filesystem off at the knees.
    let wanted = gib.saturating_mul(1024 * 1024 * 1024);
    if file.metadata().await?.len() < wanted {
        file.set_len(wanted).await?;
    }
    file.sync_all().await?;
    on_file_within(&dir, CHANGE_TAKES, move |dir| {
        std::fs::rename(&partial, &path)?;
        // And its name as well: once it is said that the guest has a disk, none is made again.
        Ok(std::fs::File::open(dir)?.sync_all()?)
    })
    .await
}

// ---- the filesystem ------------------------------------------------------

/// The same, of a directory that may be on storage that does not answer.
pub async fn dir_names(dir: &Path) -> Result<BTreeSet<String>> {
    on_file_within(dir, LOOK_TAKES, read_dir_names).await
}

pub fn read_dir_names(dir: &Path) -> Result<BTreeSet<String>> {
    let mut names = BTreeSet::new();
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        // A node that has never run a guest has no directory, and that is not
        // an error — it is an empty machine.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(names),
        Err(e) => return Err(e.into()),
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        // `incoming` lives under the image directory and is not an image. What is
        // hidden is neither an image nor a guest, but the name of the directory.
        if name == "incoming" || name.ends_with(".partial") || name.starts_with('.') {
            continue;
        }
        names.insert(name);
    }
    Ok(names)
}

/// **What is actually arriving**, out of everything under `incoming`.
///
/// One door, because there were two — the same block written twice in two
/// VMM backends, already a suffix behind `read_dir_names`' own skip list. A
/// `.rejected` copy is not a fetch in progress, and it was reported as one for
/// as long as the file existed, which was for ever: nothing deleted anything
/// under `incoming`. The node said it was fetching an image it had refused.
///
/// A name is kept only when it is a digest. `host.fetching` is a set of
/// digests; a name that is not one is not a fetch, whatever it is — which is a
/// rule rather than a list of suffixes that will be one short again.
pub async fn arriving(incoming_dir: &Path) -> BTreeSet<String> {
    let names = on_file_within(incoming_dir, LOOK_TAKES, |dir| {
        let entries = std::fs::read_dir(dir).into_iter().flatten().flatten();
        let names = entries.filter_map(|entry| entry.file_name().into_string().ok());
        Ok(names.collect::<Vec<_>>())
    });
    let names = names.await.unwrap_or_default().into_iter();
    names
        .map(|name| arriving_as(&name).unwrap_or(&name).to_string())
        .filter(|name| stored_is_a_digest(name))
        .collect()
}

/// Whether a stored name is one `Digest` can read — `sha256-<64 hex>`.
fn stored_is_a_digest(stored: &str) -> bool {
    let Some((algorithm, hex)) = stored.split_once('-') else {
        return false;
    };
    velstra_cloud_model::images::Digest::parse(&format!("{algorithm}:{hex}")).is_some()
}

/// Bytes under `incoming` that nobody is coming back for.
///
/// Three kinds, and the age comes off the filesystem rather than off any
/// bookkeeping — a node that restarted has no memory of what it was fetching.
///
/// * `*.rejected` — evidence of a bad mirror, kept so somebody can look, and
///   kept only as long as this node keeps any bytes nobody needs.
/// * `*.partial` — a download with no writer, see [`crate::image_fetch`].
/// * a bare incoming copy of the same age — a fetch that died between
///   finishing and verifying.
///
/// Returns how many were removed. Run from the sweep that already exists, and
/// never from the fetch path: a rejection has to survive the pass that made it
/// or the evidence is gone before anybody can read it.
pub fn forget_stale_arrivals(incoming_dir: &Path, older_than_seconds: u64) -> usize {
    let Ok(entries) = std::fs::read_dir(incoming_dir) else {
        return 0;
    };
    let now = std::time::SystemTime::now();
    let mut gone = forget_unfinished(incoming_dir);
    for entry in entries.flatten() {
        let path = entry.path();
        if arriving_as(&entry.file_name().to_string_lossy()).is_some() {
            continue;
        }
        let Ok(modified) = entry.metadata().and_then(|m| m.modified()) else {
            continue;
        };
        let age = now.duration_since(modified).unwrap_or_default();
        if age.as_secs() < older_than_seconds {
            continue;
        }
        match std::fs::remove_file(&path) {
            Ok(()) => gone += 1,
            Err(e) => tracing::warn!(error = %e, file = %path.display(), "could not reclaim"),
        }
    }
    gone
}

/// When the guest's directory was created — the closest thing to a start time
/// that is a property of the machine rather than of this process's memory.
pub fn started_at(dir: &Path) -> Option<Timestamp> {
    let created = std::fs::metadata(dir).ok()?.modified().ok()?;
    let since = created.duration_since(std::time::UNIX_EPOCH).ok()?;
    Some(Timestamp(since.as_millis() as u64))
}

// ---- systemd -------------------------------------------------------------

/// Start something in its own transient unit inside this node's slice.
///
/// **Untested:** needs `systemd-run`.
///
/// Everything a node starts goes through here, and the reason is the same every
/// time: the unit's parent is systemd, so restarting or upgrading the agent
/// cannot take a tenant's workload — or a transfer half way through — with it.
///
/// A unit that fails stays known, with the reason: see [`crate::guest_failures`].
/// One of the same name that has failed before is forgotten here.
///
/// Nothing is started once this node's time is over. What led here may have been
/// held up for as long as that by the storage, and the guest be another node's.
pub async fn systemd_run(
    layout: &Layout,
    unit: &str,
    dir: &Path,
    program: &str,
    args: &[OsString],
) -> Result<()> {
    if layout.lease.is_over(crate::clock::Moment::now()) {
        return Err(HostError::failed(format!(
            "{unit} is not started: this node has not been heard from for its fencing deadline"
        )));
    }
    forget_failure(layout.scope, unit).await;
    let mut command = tokio::process::Command::new("systemd-run");
    if let Some(flag) = layout.scope.flag() {
        command.arg(flag);
    }
    command
        .arg(format!("--unit={unit}"))
        .arg(format!("--slice={}", layout.slice))
        // The unit gets its own cgroup subtree, which is where a node's limits
        // for guests go — separate from the agent's own, so a busy node
        // throttles guests rather than the thing that manages them.
        .arg("--property=Delegate=yes")
        .arg(format!("--property=WorkingDirectory={}", dir.display()))
        .arg("--")
        .arg(program)
        .args(args.iter().map(crate::disk_image::as_written));

    let output = command.output().await?;
    if !output.status.success() {
        return Err(HostError::failed(format!(
            "systemd-run refused {unit}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(())
}

/// Whether a unit is running right now.
///
/// **Untested:** needs systemd. This is how "is a receiver listening" is
/// answered, and it must be a question rather than a memory: a receiver whose
/// process died has to stop being ready on the very next pass.
pub async fn unit_is_active(scope: Scope, unit: &str) -> bool {
    let mut command = tokio::process::Command::new("systemctl");
    if let Some(flag) = scope.flag() {
        command.arg(flag);
    }
    let Ok(output) = command
        .arg("is-active")
        .arg(format!("{unit}.service"))
        .output()
        .await
    else {
        return false;
    };
    String::from_utf8_lossy(&output.stdout).trim() == "active"
}

/// One property of a unit, as systemd prints it.
///
/// **Untested:** needs systemd.
pub async fn unit_property(scope: Scope, unit: &str, property: &str) -> Option<String> {
    let mut command = tokio::process::Command::new("systemctl");
    if let Some(flag) = scope.flag() {
        command.arg(flag);
    }
    let output = command
        .arg("show")
        .arg(format!("--property={property}"))
        .arg("--value")
        .arg(format!("{unit}.service"))
        .output()
        .await
        .ok()?;
    let value = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (!value.is_empty()).then_some(value)
}

/// Several properties of a unit, by name. `None` when systemd was not asked.
///
/// **Untested:** needs systemd.
pub async fn unit_properties(
    scope: Scope,
    unit: &str,
    properties: &[&str],
) -> Option<BTreeMap<String, String>> {
    let mut command = tokio::process::Command::new("systemctl");
    if let Some(flag) = scope.flag() {
        command.arg(flag);
    }
    let output = command
        .args(["show", "--timestamp=us+utc"])
        .arg(format!("--property={}", properties.join(",")))
        .arg(format!("{unit}.service"))
        .output()
        .await
        .ok()?;
    let shown = String::from_utf8_lossy(&output.stdout);
    let of = shown.lines().filter_map(|line| line.split_once('='));
    Some(of.map(|(k, v)| (k.to_string(), v.to_string())).collect())
}

/// The last lines a unit's own processes wrote since `start`, which is one of its
/// timestamps. Neither what systemd says about the unit is among them, nor what
/// an earlier run said.
///
/// Not by the run's invocation ID: the journal does not know it for a process
/// that ends within milliseconds.
///
/// **Untested here:** needs systemd.
pub async fn unit_output(scope: Scope, unit: &str, start: &str) -> String {
    let mut command = tokio::process::Command::new("journalctl");
    let field = match scope.flag() {
        Some(flag) => {
            command.arg(flag);
            "_SYSTEMD_USER_UNIT"
        }
        None => "_SYSTEMD_UNIT",
    };
    let output = command
        .args(["-n", "20", "--no-pager", "-o", "cat", "--since", start])
        .arg(format!("{field}={unit}.service"))
        .output()
        .await;
    output.map_or_else(
        |_| String::new(),
        |output| String::from_utf8_lossy(&output.stdout).into_owned(),
    )
}

/// Ask systemd for the process, rather than remembering it.
///
/// **Untested:** needs a systemd unit.
pub async fn main_pid(scope: Scope, unit: &str) -> Option<u32> {
    let pid: u32 = unit_property(scope, unit, "MainPID").await?.parse().ok()?;
    (pid != 0).then_some(pid)
}

/// The command line a unit is running, which is where a node reads back what it
/// asked for the last time it started something.
///
/// **Untested:** needs systemd. What it is *for* is tested: see [`url_in`].
pub async fn unit_command(scope: Scope, unit: &str) -> Option<String> {
    unit_property(scope, unit, "ExecStart").await
}

/// Every guest unit this machine's systemd knows, in whatever state. `None`
/// when it could not be asked, which is not the same as none.
///
/// **Untested:** needs systemd.
pub async fn known_units(scope: Scope, prefixes: &[&str]) -> Option<BTreeSet<String>> {
    let mut command = tokio::process::Command::new("systemctl");
    if let Some(flag) = scope.flag() {
        command.arg(flag);
    }
    let output = command
        .args(["list-units", "--all", "--plain", "--no-legend"])
        .args(prefixes.iter().map(|prefix| format!("{prefix}*.service")))
        .output()
        .await
        .ok()?;
    output.status.success().then(|| {
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(|line| line.split_whitespace().next())
            .filter_map(|unit| unit.strip_suffix(".service"))
            .map(str::to_string)
            .collect()
    })
}

/// **Untested:** needs systemd. The `velstra-vm-*` units that are actually
/// running, by unit name (without `.service`).
///
/// The guests systemd holds, asked of systemd — not of this agent's run
/// directory. The two can disagree: a delete that removed the directory while
/// the agent was down leaves a VMM running with no bookkeeping around it, and
/// an observation built from the directory alone reports a machine that is
/// running a guest as running nothing. Found live as a QEMU two days older
/// than the deletion of its instance.
pub async fn vm_units(scope: Scope, prefix: &str) -> Vec<String> {
    let mut command = tokio::process::Command::new("systemctl");
    if let Some(flag) = scope.flag() {
        command.arg(flag);
    }
    let result = command
        .args(["list-units", "--plain", "--no-legend", "--state=running"])
        .arg(format!("{prefix}*.service"))
        .output()
        .await;
    let Ok(output) = result else {
        return Vec::new();
    };
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|l| l.split_whitespace().next())
        .filter_map(|u| u.strip_suffix(".service"))
        .map(str::to_string)
        .collect()
}

/// What one process does on a TCP port.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PortUse {
    pub listening: bool,
    pub connected: bool,
}

/// Read from `/proc`, for a hypervisor that answers no questions while it
/// waits for a guest or takes one in.
///
/// Of this process only. A port is given out again once its guest has arrived,
/// and the next receiver's socket says nothing about that guest.
pub fn port_use(pid: u32, port: u16) -> PortUse {
    let mut own = BTreeSet::new();
    for entry in std::fs::read_dir(format!("/proc/{pid}/fd"))
        .into_iter()
        .flatten()
        .flatten()
    {
        if let Ok(target) = std::fs::read_link(entry.path())
            && let Some(inode) = target
                .to_str()
                .and_then(|t| t.strip_prefix("socket:["))
                .and_then(|t| t.strip_suffix(']'))
        {
            own.insert(inode.to_string());
        }
    }
    let mut found = PortUse::default();
    for table in ["tcp", "tcp6"] {
        let table = std::fs::read_to_string(format!("/proc/{pid}/net/{table}")).unwrap_or_default();
        let one = port_use_in(&table, port, &own);
        found.listening |= one.listening;
        found.connected |= one.connected;
    }
    found
}

fn port_use_in(table: &str, port: u16, own: &BTreeSet<String>) -> PortUse {
    // The kernel's numbers: include/net/tcp_states.h.
    const ESTABLISHED: &str = "01";
    const CLOSE_WAIT: &str = "08";
    const LISTEN: &str = "0A";
    let mut found = PortUse::default();
    for line in table.lines().skip(1) {
        let columns: Vec<&str> = line.split_whitespace().collect();
        let (Some(local), Some(state), Some(inode)) =
            (columns.get(1), columns.get(3), columns.get(9))
        else {
            continue;
        };
        let here = local
            .rsplit(':')
            .next()
            .and_then(|hex| u16::from_str_radix(hex, 16).ok());
        if here != Some(port) || !own.contains(*inode) {
            continue;
        }
        found.listening |= *state == LISTEN;
        // Also when the source has closed its end: what it sent last is still
        // to be read.
        found.connected |= matches!(*state, ESTABLISHED | CLOSE_WAIT);
    }
    found
}

/// Have systemd forget that a unit failed. It does nothing to one that runs.
///
/// **Untested:** needs systemd.
pub async fn forget_failure(scope: Scope, unit: &str) {
    let mut command = tokio::process::Command::new("systemctl");
    if let Some(flag) = scope.flag() {
        command.arg(flag);
    }
    // It says no when there is no such unit, and that is what was wanted.
    let _ = command
        .arg("reset-failed")
        .arg(format!("{unit}.service"))
        .output()
        .await;
}

/// End a unit's processes without asking them.
///
/// **Untested:** needs systemd.
pub async fn kill_unit(scope: Scope, unit: &str) {
    let mut command = tokio::process::Command::new("systemctl");
    if let Some(flag) = scope.flag() {
        command.arg(flag);
    }
    // Whether it is over is asked afterwards.
    let _ = command
        .args(["kill", "--signal=KILL"])
        .arg(format!("{unit}.service"))
        .output()
        .await;
}

/// Stop a unit, and forget how it ended.
///
/// **Untested:** needs systemd. A unit that is already gone is the state that
/// was wanted, so this reports nothing rather than failing.
pub async fn stop_unit(scope: Scope, unit: &str) {
    let mut command = tokio::process::Command::new("systemctl");
    if let Some(flag) = scope.flag() {
        command.arg(flag);
    }
    let result = command
        .arg("stop")
        .arg(format!("{unit}.service"))
        .output()
        .await;
    if let Ok(output) = result {
        if !output.status.success() {
            tracing::debug!(
                unit,
                stderr = %String::from_utf8_lossy(&output.stderr).trim(),
                "systemctl stop said no"
            );
        }
    }
    forget_failure(scope, unit).await;
}

/// The migration URL inside a unit's command line.
///
/// A receiver publishes its URL by *being started with it*, and this reads it
/// back out. That is the difference between an agent that knows where its own
/// receiver is listening and one that remembers where it once put one: after a
/// restart, an upgrade, or a takeover by a different binary, the command line
/// is still there and the memory is not.
pub fn url_in(command: &str) -> Option<String> {
    let mut tokens = command.split(|c: char| c.is_whitespace() || c == '"' || c == ';');
    while let Some(token) = tokens.next() {
        let value = if let Some(value) = token.strip_prefix("receiver_url=") {
            Some(value)
        } else if matches!(token, "-incoming" | "receive-migration") {
            tokens
                .next()
                .map(|v| v.strip_prefix("receiver_url=").unwrap_or(v))
        } else {
            None
        };
        if let Some(value) = value
            && (value.starts_with("tcp:") || value.starts_with("unix:"))
        {
            // Cloud Hypervisor takes its settings joined by commas, so what
            // follows the first one is the next setting and not the port.
            let value = value.split(',').next().unwrap_or(value);
            return Some(value.trim_end_matches('}').to_string());
        }
    }
    None
}

/// A port in this node's migration range that nothing is already using.
///
/// `taken` is what the machine says is in use right now, not a list this
/// process has been keeping. Handing out a port twice would mean two receivers
/// racing for one bind, and the loser would be a guest that never arrives.
pub fn free_port(layout: &Layout, taken: &BTreeSet<u16>) -> Result<u16> {
    layout
        .migration_ports
        .clone()
        .find(|port| !taken.contains(port))
        .ok_or_else(|| {
            HostError::failed(format!(
                "every migration port between {} and {} on this node is in use",
                layout.migration_ports.start,
                layout.migration_ports.end.saturating_sub(1)
            ))
        })
}

/// Where a receiver on this node listens, and what its peers are told.
///
/// One function for both, because the two being different is how a receiver
/// ended up bound to every network while only one address was published. An
/// IPv6 address is bracketed: both VMMs split host from port at the last colon.
pub fn migration_url(address: &str, port: u16) -> String {
    if address.contains(':') && !address.starts_with('[') {
        format!("tcp:[{address}]:{port}")
    } else {
        format!("tcp:{address}:{port}")
    }
}

/// [`migration_url`] for a receiver about to start, or why it must not.
///
/// Debian gives a machine's own name the address 127.0.1.1 in `/etc/hosts`. A
/// receiver told to listen on that name does so on loopback, without a word, and
/// its peers are told a name that is right for them: the transfer is refused by
/// a machine that says it is waiting for it. Refused for any address the name
/// has, because the VMM takes the first one it can bind.
pub async fn receiver_url(address: &str, port: u16) -> Result<String> {
    let bare = address.trim_matches(['[', ']']);
    // An address is what it says, loopback included.
    if bare.parse::<std::net::IpAddr>().is_err() {
        let mut resolved = tokio::net::lookup_host((bare, port)).await.map_err(|e| {
            HostError::failed(format!(
                "the migration address {address} does not resolve: {e}"
            ))
        })?;
        if let Some(own) = resolved.find(|found| found.ip().is_loopback()) {
            return Err(HostError::failed(format!(
                "the migration address {address} is {} on this node, where no other node \
                 reaches it: set VELSTRA_MIGRATION_ADDRESS to an IP address, or correct the \
                 name in /etc/hosts",
                own.ip()
            )));
        }
    }
    Ok(migration_url(address, port))
}

/// The certificates a transfer over the network needs, or the reason there is
/// no such transfer.
///
/// Asked by both backends and on both ends. What crosses the wire is a guest's
/// whole memory, and an unauthenticated receiver starts whatever it is sent.
pub fn migration_tls_dir(layout: &Layout) -> Result<&Path> {
    layout.migration_tls_dir.as_deref().ok_or_else(|| {
        HostError::failed("network migration requires a configured X.509 certificate directory")
    })
}

/// The port out of a `tcp:host:port` URL, for counting what is in use.
pub fn port_of(url: &str) -> Option<u16> {
    url.strip_prefix("tcp:")?.rsplit(':').next()?.parse().ok()
}

// ---- what this machine is ------------------------------------------------

pub fn mem_total_mib(meminfo: &str) -> u64 {
    meminfo
        .lines()
        .find_map(|line| line.strip_prefix("MemTotal:"))
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|kib| kib.parse::<u64>().ok())
        .map(|kib| kib / 1024)
        .unwrap_or(0)
}

/// Memory a guest could actually get on each NUMA node, so placement can refuse
/// a host that has the total but not on one node.
///
/// **Not `MemFree`**, and that distinction is the difference between a node that
/// keeps working and one that stops accepting guests after a day.
///
/// `MemFree` is memory the kernel is holding *nothing* in, and on a healthy
/// Linux that number trends to almost zero: everything else is page cache,
/// which the kernel gives back the moment somebody asks. Reading it as capacity
/// was measured on a real node with 15 GiB of memory and one 2 GiB guest —
/// which reported **245 MiB** free, and the scheduler refused every placement
/// with "no single NUMA node holds 1024 MiB". Nothing was wrong with the
/// machine; it had simply been up long enough to read some files.
///
/// So: free, plus what the kernel would reclaim without hesitating — the file
/// pages and the reclaimable slab. That is the same reasoning `MemAvailable`
/// uses in `/proc/meminfo`, which has no per-node equivalent, so it is computed
/// here from the fields a node's own `meminfo` does carry.
pub fn numa_free_mib() -> Vec<u64> {
    let Ok(entries) = std::fs::read_dir("/sys/devices/system/node") else {
        return Vec::new();
    };
    let mut nodes: BTreeMap<u32, u64> = BTreeMap::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        let Some(index) = name
            .strip_prefix("node")
            .and_then(|n| n.parse::<u32>().ok())
        else {
            continue;
        };
        let info = std::fs::read_to_string(entry.path().join("meminfo")).unwrap_or_default();
        nodes.insert(index, available_mib(&info));
    }
    nodes.into_values().collect()
}

/// What a guest could get on one node, from that node's own `meminfo`.
///
/// Free plus the two things the kernel hands back without being asked twice:
/// file-backed pages and the reclaimable slab. Pure, so the arithmetic is
/// testable against a real file rather than against a machine.
pub fn available_mib(meminfo: &str) -> u64 {
    let field = |name: &str| -> u64 {
        meminfo
            .lines()
            .find(|line| line.contains(name))
            .and_then(|line| {
                let mut fields = line.split_whitespace().rev();
                fields.next(); // "kB"
                fields.next()?.parse::<u64>().ok()
            })
            .unwrap_or(0)
    };
    // `FilePages` is the whole file cache on a node; the active/inactive pair
    // is what a node's meminfo carries on kernels that do not publish it, and
    // taking the larger of the two readings is how this stays right on both
    // rather than silently reading zero on one.
    let file = field("FilePages:").max(field("Active(file):") + field("Inactive(file):"));
    let kib = field("MemFree:") + file + field("SReclaimable:");
    kib / 1024
}

/// What this machine offers, read off it.
pub fn capacity(layout: &Layout) -> velstra_cloud_model::resources::Capacity {
    let meminfo = std::fs::read_to_string("/proc/meminfo").unwrap_or_default();
    velstra_cloud_model::resources::Capacity {
        vcpus: std::thread::available_parallelism()
            .map(|n| n.get() as u32)
            .unwrap_or(0),
        memory_mib: mem_total_mib(&meminfo),
        disk_gib: layout.disk_gib,
        numa_free_mib: numa_free_mib(),
        hugepages_1gi: 0,
    }
}

/// Delete the directory of a guest. Done if there is none, and an error if that cannot be
/// told. A disk that was set aside is not the guest's, and stays there.
///
/// The root disk goes first: what says whose it is stays beside it until it is gone, so
/// that a delete that ends halfway finds its disk again.
///
/// A large file can take a while on some filesystems. What takes longer goes on by itself,
/// and until it has ended this agent does nothing else in this directory: see
/// [`on_file_within`]. Another node with the same directory may, so what comes late removes
/// nothing if another disk is there by then.
pub async fn delete_guest_dir(dir: &Path) -> Result<()> {
    let id = root_id::read(dir).await?;
    on_file_within(dir, CHANGE_TAKES, move |dir| remove_if_still(dir, id)).await
}

/// Remove it if the disk in it is still the one with this id.
fn remove_if_still(dir: &Path, id: Option<String>) -> Result<()> {
    if root_id::read_here(dir)? != id {
        return Err(HostError::failed(format!(
            "another root disk has come to {} in the meantime, so nothing is deleted there",
            dir.display()
        )));
    }
    Ok(remove_guest_dir(dir)?)
}

fn remove_guest_dir(dir: &Path) -> std::io::Result<()> {
    let unless_gone = |done: std::io::Result<()>| match done {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        done => done,
    };
    unless_gone(std::fs::remove_file(dir.join(ROOT_DISK)))?;
    let files = match std::fs::read_dir(dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        files => files?.collect::<std::io::Result<Vec<_>>>()?,
    };
    let is_kept = |file: &std::fs::DirEntry| is_set_aside(&file.file_name().to_string_lossy());
    if !files.iter().any(is_kept) {
        return unless_gone(std::fs::remove_dir_all(dir));
    }
    for file in files.iter().filter(|file| !is_kept(file)) {
        unless_gone(match file.file_type()?.is_dir() {
            true => std::fs::remove_dir_all(file.path()),
            false => std::fs::remove_file(file.path()),
        })?;
    }
    Ok(())
}

/// The disks in the directories of all guests that a copy did not replace, each with the
/// guest whose directory it is in. Also of guests that are not here any more.
pub(crate) async fn set_aside(run_dir: &Path) -> Result<Vec<String>> {
    on_file_within(run_dir, LOOK_TAKES, |run_dir| {
        let mut found = Vec::new();
        for guest in read_dir_names(run_dir)? {
            let dir = run_dir.join(&guest);
            if !dir.is_dir() {
                continue;
            }
            let files = read_dir_names(&dir)?.into_iter();
            let disks = files.filter(|file| is_set_aside(file) && file.ends_with(".raw"));
            found.extend(disks.map(|file| format!("{} ({file})", unslug(&guest))));
        }
        Ok(found)
    })
    .await
}

#[cfg(test)]
mod tests {
    /// What says whose disk it is must not be gone while the disk is still there.
    #[test]
    fn the_directory_of_a_guest_goes_with_its_disk_first() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("guest");
        super::remove_guest_dir(&dir).expect("nothing is there");
        // A directory in its place is a root disk that cannot be unlinked.
        std::fs::create_dir_all(dir.join("root.raw")).unwrap();
        std::fs::write(dir.join("root.id"), "an id").unwrap();
        assert!(super::remove_guest_dir(&dir).is_err());
        assert!(dir.join("root.id").exists());
        std::fs::remove_dir(dir.join("root.raw")).unwrap();
        std::fs::write(dir.join("root.raw"), "a disk").unwrap();
        super::remove_guest_dir(&dir).unwrap();
        assert!(!dir.exists());
        // What was set aside stays, and nothing else.
        std::fs::create_dir_all(dir.join("more")).unwrap();
        for file in [
            "root.raw",
            "root.id",
            "set-aside.m.0.raw",
            "set-aside.m.0.id",
        ] {
            std::fs::write(dir.join(file), "").unwrap();
        }
        super::remove_guest_dir(&dir).unwrap();
        let left = super::read_dir_names(&dir).unwrap();
        assert_eq!(
            Vec::from_iter(left),
            ["set-aside.m.0.id", "set-aside.m.0.raw"]
        );
        // What cannot be looked at is not gone.
        let file = root.path().join("file");
        std::fs::write(&file, "").unwrap();
        assert!(super::remove_guest_dir(&file.join("guest")).is_err());
    }

    /// A delete can come late, when another guest has the directory.
    #[test]
    fn a_late_delete_leaves_the_disk_of_another() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("guest");
        let id = |id: &str| Some(id.to_string());
        for (then, now, goes) in [
            (id("one.node-a"), "two.node-b", false),
            (None, "two.node-b", false),
            (id("one.node-a"), "one.node-a", true),
        ] {
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("root.raw"), "a disk").unwrap();
            std::fs::write(dir.join("root.id"), now).unwrap();
            let done = super::remove_if_still(&dir, then.clone());
            assert_eq!(done.is_ok(), goes, "{then:?}, {now}: {done:?}");
            assert_eq!(dir.join("root.raw").exists(), !goes, "{then:?}, {now}");
            assert_eq!(dir.join("root.id").exists(), !goes, "{then:?}, {now}");
        }
        super::remove_if_still(&dir, None).expect("nothing is there");
    }

    /// A copy that never came to its end is somebody's data as much as a whole disk.
    #[tokio::test]
    async fn a_directory_says_what_it_has_of_a_disk() {
        let root = tempfile::tempdir().unwrap();
        for (at, (files, whole, copies)) in [
            (&["root.raw"][..], Some(true), &[][..]),
            (&["root.0190-ab.incoming"], Some(false), &["0190-ab"]),
            (
                &["root.raw", "root.0190-ab.copied"],
                Some(true),
                &["0190-ab"],
            ),
            (&["root.0190-ab.leaving", "console.log"], None, &[]),
        ]
        .into_iter()
        .enumerate()
        {
            let dir = root.path().join(at.to_string());
            assert_eq!(super::disk_here(&dir).await.unwrap(), None);
            std::fs::create_dir(&dir).unwrap();
            for file in files {
                std::fs::write(dir.join(file), "x").unwrap();
            }
            let here = super::disk_here(&dir).await.unwrap();
            assert_eq!(here.as_ref().map(|here| here.is_whole), whole, "{files:?}");
            let is_copy = |uid: &str| here.as_ref().is_some_and(|here| here.is_copy_of(uid));
            assert_eq!(is_copy("0190-ab"), !copies.is_empty(), "{files:?}");
            assert_eq!(is_copy("another"), whole == Some(false), "{files:?}");
        }
    }

    /// What the guest wrote after the copy was made is nowhere else.
    #[tokio::test]
    async fn a_disk_that_was_written_to_since_is_not_one_that_was_sent() {
        let dir = tempfile::tempdir().unwrap();
        let at = |name: &str, seconds: u64| {
            let file = std::fs::File::create(dir.path().join(name)).unwrap();
            let when = std::time::UNIX_EPOCH + std::time::Duration::from_secs(seconds);
            file.set_modified(when).unwrap();
        };
        at("root.0190-ab.sent", 20);
        at("root.0190-cd.sent", 40);
        for (written, by) in [
            (10, &["0190-ab", "0190-cd"][..]),
            (30, &["0190-cd"]),
            (50, &[]),
        ] {
            at("root.raw", written);
            let here = super::disk_here(dir.path()).await.unwrap().unwrap();
            assert!(here.sent_by.iter().eq(by), "{written}: {here:?}");
            assert!(here.copied_by.is_empty());
        }
    }

    /// The address peers are told is the one that is bound, in a spelling both
    /// VMMs split correctly — and the port comes back out of either.
    /// `localhost` stands in for the machine's own name, which `/etc/hosts`
    /// points at loopback on Debian.
    #[tokio::test]
    async fn a_receiver_is_not_started_on_a_name_that_is_loopback_here() {
        let refused = receiver_url("localhost", 49152).await.unwrap_err();
        assert!(refused.to_string().contains("127.0.0.1") || refused.to_string().contains("::1"));
        assert!(
            refused.to_string().contains("VELSTRA_MIGRATION_ADDRESS"),
            "{refused}"
        );
        // Said outright, it is a choice: two agents on one machine.
        for (address, url) in [
            ("127.0.0.1", "tcp:127.0.0.1:49152"),
            ("10.0.20.11", "tcp:10.0.20.11:49152"),
            ("fd00::1", "tcp:[fd00::1]:49152"),
        ] {
            assert_eq!(receiver_url(address, 49152).await.unwrap(), url);
        }
    }

    #[test]
    fn a_receiver_listens_where_its_peers_are_sent() {
        for (address, url) in [
            ("10.0.0.2", "tcp:10.0.0.2:4900"),
            ("hv1.storage", "tcp:hv1.storage:4900"),
            ("fd00::2", "tcp:[fd00::2]:4900"),
            ("[fd00::2]", "tcp:[fd00::2]:4900"),
        ] {
            assert_eq!(super::migration_url(address, 4900), url);
            assert_eq!(super::port_of(url), Some(4900));
        }
    }

    /// An image that commits to a sha512 is verified as a sha512.
    ///
    /// Debian publishes only `SHA512SUMS` for its cloud images, so this is the
    /// ordinary path for the distribution most cells start from. Hashing those
    /// bytes with sha256 produces a value that can never equal the commitment,
    /// and the node would reject every copy and blame the mirror — on a machine
    /// nobody is watching.
    #[tokio::test]
    async fn an_image_is_verified_with_the_function_it_names() {
        use velstra_cloud_model::images::Algorithm;

        let dir = std::env::temp_dir().join(format!("velstra-sha512-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let layout = super::Layout {
            image_dir: dir.join("images"),
            incoming_dir: dir.join("incoming"),
            ..Default::default()
        };
        std::fs::create_dir_all(&layout.incoming_dir).unwrap();

        let bytes = b"not really an operating system";
        let hex = {
            use sha2::Digest as _;
            sha2::Sha512::digest(bytes)
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>()
        };
        let digest = format!("sha512:{hex}");
        std::fs::write(layout.incoming_dir.join(format!("sha512-{hex}")), bytes).unwrap();

        super::publish_image(&layout, "images/debian-13", &digest)
            .await
            .expect("a copy that matches its sha512 is published");
        assert!(
            layout.image_dir.join(format!("sha512-{hex}")).exists(),
            "it was not filed under the digest it commits to"
        );

        // And the mismatch still lands: the same bytes under a sha512 that is
        // not theirs are refused, and the copy is set aside rather than
        // bricking the image on this node.
        let wrong = format!("sha512:{}", "a".repeat(128));
        std::fs::write(
            layout
                .incoming_dir
                .join(format!("sha512-{}", "a".repeat(128))),
            bytes,
        )
        .unwrap();
        let err = super::publish_image(&layout, "images/wrong", &wrong)
            .await
            .expect_err("bytes that are not the digest are refused");
        assert!(format!("{err}").contains("sha512:"), "{err}");

        // The hasher itself, both ways, so the two never quietly become one.
        let file = layout.image_dir.join(format!("sha512-{hex}"));
        assert_eq!(
            super::hash_file(&file, Algorithm::Sha512).await.unwrap(),
            hex
        );
        assert_eq!(
            super::hash_file(&file, Algorithm::Sha256)
                .await
                .unwrap()
                .len(),
            64
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The tail is the *last* bytes, and the total is the whole file.
    ///
    /// Both halves matter: a reader that saw eight kibibytes with no total
    /// would take it for everything the guest ever said, and go looking for a
    /// panic that scrolled off an hour ago.
    #[test]
    fn a_console_tail_is_the_end_of_the_log_and_says_how_big_the_log_is() {
        let dir = std::env::temp_dir().join(format!("velstra-console-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("console.log");

        // Shorter than the cap: the whole thing, and the total agrees.
        std::fs::write(&path, b"boot\nok\n").unwrap();
        let (tail, total) = console_tail(&path, 8192);
        assert_eq!(tail, "boot\nok\n");
        assert_eq!(total, 8);

        // Longer than the cap: the end, not the beginning.
        let long: String = (0..500).map(|i| format!("line {i}\n")).collect();
        std::fs::write(&path, long.as_bytes()).unwrap();
        let (tail, total) = console_tail(&path, 64);
        assert_eq!(total, long.len() as u64);
        assert_eq!(tail.len(), 64);
        assert!(tail.ends_with("line 499\n"), "{tail:?}");
        assert!(!tail.contains("line 0\n"), "the tail carried the start");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A cut that lands mid-character shows the tail anyway.
    ///
    /// The alternative is refusing to show a panic because its first byte was
    /// inconvenient, which is the wrong trade at exactly the moment somebody
    /// needs to read it.
    #[test]
    fn a_tail_that_starts_mid_character_is_still_shown() {
        let dir = std::env::temp_dir().join(format!("velstra-console-utf8-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("console.log");

        // A three-byte character, then plain ASCII. A four-byte tail cuts it.
        std::fs::write(&path, "€abcd".as_bytes()).unwrap();
        let (tail, _) = console_tail(&path, 4);
        assert!(tail.ends_with("abcd"), "{tail:?}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A guest with no log yet says nothing, rather than failing.
    ///
    /// Every guest is in this state for the first moments of its life, and an
    /// observation pass that errored on it would take the whole node down for
    /// a file that is about to exist.
    #[test]
    fn a_missing_console_log_reads_as_silence() {
        let (tail, total) = console_tail(Path::new("/nonexistent/console.log"), 8192);
        assert!(tail.is_empty());
        assert_eq!(total, 0);
    }

    /// A unit name systemd takes as written.
    ///
    /// Asserted against systemd's own allowed set rather than against `_`,
    /// because the point is not the character — it is that nothing gets
    /// escaped. With `~` the name came back as
    /// `velstra-vm-projects\x7ep1\x7einstances\x7ei1.service`, which is what an
    /// operator then has to read and quote while working out why a guest will
    /// not start.
    #[test]
    fn a_unit_name_needs_no_escaping_and_survives_the_round_trip() {
        let name = "projects/p1/instances/i1";
        let unit = unit_slug(name);
        assert_eq!(from_unit_slug(&unit), name);
        assert!(
            unit.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':' | '@')),
            "systemd would escape {unit}"
        );
        // The path layout is a different question and keeps its own separator:
        // nothing requires the two to agree, and `~` reads better in a path.
        assert!(slug(name).contains('~'));
    }
    use super::*;

    #[test]
    fn a_ports_sockets_are_read_out_of_the_kernels_table() {
        let row = |n: u8, local: &str, state: &str, inode: &str| {
            format!(
                "   {n}: 0100007F:{local} 0200007F:D431 {state} 00000000:00000000 \
                 00:00000000 00000000     0        0 {inode} 1 0000 100 0 0 10 0\n"
            )
        };
        let table = [
            "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt uid timeout inode\n".to_string(),
            row(0, "1324", "0A", "11"),
            row(1, "1324", "01", "12"),
            row(2, "1325", "0A", "13"),
            row(3, "1326", "0A", "99"),
        ]
        .concat();
        let own = ["11", "12", "13"].map(String::from).into();
        let on = |port| {
            let found = port_use_in(&table, port, &own);
            (found.listening, found.connected)
        };
        assert_eq!(on(4900), (true, true));
        assert_eq!(on(4901), (true, false));
        assert_eq!(on(4902), (false, false), "another process listens there");
        assert_eq!(on(4903), (false, false));
    }

    #[test]
    fn a_process_is_found_listening_and_connected() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let me = std::process::id();
        let waiting = port_use(me, port);
        assert!(waiting.listening && !waiting.connected, "{waiting:?}");

        let _caller = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        let (_accepted, _) = listener.accept().unwrap();
        drop(listener);
        let receiving = port_use(me, port);
        assert!(!receiving.listening && receiving.connected, "{receiving:?}");
    }

    #[test]
    fn a_name_survives_the_trip_through_the_filesystem() {
        // `observe` maps a directory back to the object it belongs to. If this
        // is not reversible, a restarted agent cannot say which guest it found.
        let name = "projects/p1/instances/i1";
        assert_eq!(unslug(&slug(name)), name);
        assert!(!slug(name).contains('/'));
    }

    #[test]
    fn capacity_is_read_off_the_machine() {
        assert_eq!(
            mem_total_mib("MemTotal:       16316200 kB\nMemFree: 100 kB\n"),
            15933
        );
        assert_eq!(mem_total_mib("nothing useful"), 0);
    }

    /// A node stops accepting guests once it has read some files.
    ///
    /// `MemFree` on a healthy Linux trends to almost nothing: the rest is page
    /// cache, which the kernel hands back the moment somebody asks for it.
    /// Reading it as capacity was measured on a real machine with 15 GiB and
    /// one 2 GiB guest — it reported 245 MiB, and the scheduler refused every
    /// placement with "no single NUMA node holds 1024 MiB". Nothing was wrong
    /// with the machine.
    #[test]
    fn what_a_guest_could_get_is_not_what_is_untouched() {
        // A node that has been up a while: almost nothing free, almost
        // everything cache.
        let busy = "Node 0 MemTotal:       16316200 kB\n                    Node 0 MemFree:          251000 kB\n                    Node 0 FilePages:      11000000 kB\n                    Node 0 SReclaimable:     400000 kB\n";
        let available = available_mib(busy);
        assert!(
            available > 10_000,
            "a node with 11 GiB of reclaimable cache reported {available} MiB"
        );

        // A node that is genuinely full says so, or this would have turned the
        // check into a rubber stamp.
        let full = "Node 0 MemTotal:       16316200 kB\n                    Node 0 MemFree:          120000 kB\n                    Node 0 FilePages:         30000 kB\n                    Node 0 SReclaimable:      10000 kB\n";
        assert!(available_mib(full) < 200, "{}", available_mib(full));

        // A kernel that publishes the active/inactive pair instead of the total
        // is read just as well.
        let split = "Node 0 MemFree:          251000 kB\n                     Node 0 Active(file):    6000000 kB\n                     Node 0 Inactive(file):  5000000 kB\n                     Node 0 SReclaimable:     400000 kB\n";
        assert!(available_mib(split) > 10_000, "{}", available_mib(split));

        // And a file with none of it is zero rather than a panic.
        assert_eq!(available_mib(""), 0);
    }

    #[test]
    fn a_receivers_url_is_read_back_out_of_the_unit_that_is_listening() {
        // This is how a node answers "where is my own receiver listening" after
        // the process that started it is gone. systemd prints ExecStart as a
        // record with the argv in it; the URL is the one token that can only be
        // a URL.
        let exec_start = "{ path=/usr/bin/ch-remote ; argv[]=/usr/bin/ch-remote \
                          --api-socket /var/lib/velstra/instances/p~i1/api.sock \
                          receive-migration receiver_url=tcp:10.0.0.2:4901 ; ignore_errors=no }";
        assert_eq!(url_in(exec_start).as_deref(), Some("tcp:10.0.0.2:4901"));

        let local = "{ path=/usr/bin/ch-remote ; argv[]=/usr/bin/ch-remote receive-migration \
                     unix:/var/lib/velstra/instances/p~i1/migrate.sock }";
        assert_eq!(
            url_in(local).as_deref(),
            Some("unix:/var/lib/velstra/instances/p~i1/migrate.sock")
        );

        // QEMU says where it is listening in the same place, in its own words.
        let qemu = "{ path=/usr/bin/qemu-system-x86_64 ; argv[]=-m 2048 -incoming tcp:0:4900 }";
        assert_eq!(url_in(qemu).as_deref(), Some("tcp:0:4900"));
        // A setting after the URL is not part of its port.
        let encrypted = "argv[]=ch-remote receive-migration \
                         receiver_url=tcp:10.0.0.2:4901,tls_dir=/etc/velstra/migration ;";
        assert_eq!(url_in(encrypted).as_deref(), Some("tcp:10.0.0.2:4901"));
        assert_eq!(port_of("tcp:0:4900"), Some(4900));
        let actual = "{ path=/usr/bin/qemu-system-x86_64 ; argv[]=qemu -qmp unix:/run/incoming-qmp.sock,server=on,wait=off -vnc unix:/run/vnc.sock -incoming tcp:0:4903 ; }";
        assert_eq!(url_in(actual).as_deref(), Some("tcp:0:4903"));
        assert_eq!(
            url_in("qemu -qmp unix:/run/qmp.sock,server=on,wait=off"),
            None
        );

        // A unit that is not a receiver says nothing, rather than something
        // that would be sent to.
        assert_eq!(
            url_in("{ path=/usr/bin/qemu-system-x86_64 ; argv[]=-m 2048 }"),
            None
        );
    }

    #[test]
    fn a_port_is_only_handed_out_if_the_machine_is_not_already_using_it() {
        let layout = Layout {
            migration_ports: 4900..4903,
            ..Default::default()
        };
        assert_eq!(free_port(&layout, &BTreeSet::new()).unwrap(), 4900);
        assert_eq!(
            free_port(&layout, &BTreeSet::from([4900, 4901])).unwrap(),
            4902
        );
        // Out of ports is a sentence an operator can act on, not a collision
        // that shows up as a guest that never arrives.
        let err = free_port(&layout, &BTreeSet::from([4900, 4901, 4902])).unwrap_err();
        assert!(err.to_string().contains("between 4900 and 4902"), "{err}");
    }

    #[test]
    fn a_url_gives_up_its_port() {
        assert_eq!(port_of("tcp:10.0.0.2:4901"), Some(4901));
        assert_eq!(port_of("unix:/tmp/sock"), None);
    }

    /// The step before this one can have waited for the storage for minutes.
    #[tokio::test]
    async fn nothing_is_started_once_this_nodes_time_is_over() {
        let long_ago = crate::clock::Moment::now().earlier_by(31_000);
        let layout = Layout {
            scope: Scope::User,
            lease: crate::lease::Lease::new(long_ago, 30),
            ..Default::default()
        };
        let unit = "velstra-vm-never";
        let refused = systemd_run(&layout, unit, Path::new("/"), "true", &[]).await;
        let why = refused.unwrap_err().to_string();
        assert!(why.contains("fencing deadline"), "{why}");
    }

    /// The console of a guest whose storage hangs: a pipe nobody writes to takes
    /// for ever to open. Until this is dropped, because a thread that waits keeps
    /// the test from ending.
    struct Hanging(PathBuf);

    impl Hanging {
        fn guest(layout: &Layout, name: &str) -> Self {
            let console = layout.console(name);
            std::fs::create_dir_all(console.parent().unwrap()).unwrap();
            let made = std::process::Command::new("mkfifo").arg(&console).status();
            assert!(made.unwrap().success());
            Self(console)
        }
    }

    impl Drop for Hanging {
        fn drop(&mut self) {
            let mut both = std::fs::OpenOptions::new();
            drop(both.read(true).write(true).open(&self.0));
        }
    }

    #[tokio::test]
    async fn guests_whose_storage_hangs_cost_one_wait_together_and_no_second_one() {
        let root = tempfile::tempdir().unwrap();
        let layout = Layout {
            run_dir: root.path().to_path_buf(),
            ..Default::default()
        };
        let _hanging: Vec<Hanging> = (0..40)
            .map(|n| Hanging::guest(&layout, &format!("h{n}")))
            .collect();
        let disk = layout.disk("well");
        std::fs::create_dir_all(disk.parent().unwrap()).unwrap();
        std::fs::File::create(&disk)
            .unwrap()
            .set_len(3 * GIB)
            .unwrap();
        std::fs::write(layout.console("well"), "login:").unwrap();
        let here = dir_names(&layout.run_dir).await.unwrap();
        assert_eq!(here.len(), 41);

        let patience = std::time::Duration::from_millis(500);
        for round in ["the first", "the second"] {
            let began = std::time::Instant::now();
            let looks = look_within(patience, &layout, &here, Console::Appended).await;
            let took = began.elapsed();
            assert!(took < patience * 4, "{round}: {took:?}");
            if round == "the second" {
                assert!(took < patience, "{round}: {took:?}");
            }
            assert_eq!(looks["well"].disk_gib, Some(3));
            assert_eq!(looks["well"].console_tail, "login:");
            assert_eq!(looks["h7"], Look::default());
        }
        let why = root_disk_gib(&layout.disk("h7")).await.unwrap_err();
        assert!(matches!(why, HostError::NoAnswer(_)), "{why}");
    }

    #[tokio::test]
    async fn a_disk_that_is_not_there_is_not_an_error_and_one_nobody_can_look_at_is() {
        let dir = tempfile::tempdir().unwrap();
        let disk = dir.path().join("root.raw");
        assert_eq!(root_disk_gib(&disk).await.unwrap(), None);
        std::fs::File::create(&disk)
            .unwrap()
            .set_len(3 * GIB)
            .unwrap();
        assert_eq!(root_disk_gib(&disk).await.unwrap(), Some(3));
        // Below a file, where nothing can be.
        assert!(root_disk_gib(&disk.join("root.raw")).await.is_err());
    }
}

#[cfg(test)]
mod names_a_hypervisor_will_take {
    use super::*;

    #[test]
    fn a_qmp_node_name_carries_nothing_qemu_refuses() {
        // QEMU's block layer takes `[A-Za-z0-9\-._]` and nothing else. Handed a
        // slug it answered `Invalid node-name: 'projects~p1~volumes~data'`, and
        // the attachment carried that sentence instead of a disk.
        let id = qmp_id("projects/p1/volumes/data");
        assert_eq!(id, "projects_p1_volumes_data");
        assert!(
            id.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_')),
            "{id} carries something QEMU will refuse"
        );
    }

    #[test]
    fn a_slug_that_has_been_through_the_path_layout_is_taken_too() {
        assert_eq!(
            qmp_id("projects~p1~volumes~data"),
            "projects_p1_volumes_data"
        );
    }

    #[test]
    fn the_round_trip_holds_for_the_names_this_platform_makes() {
        // It has to: the node learns which volumes a guest has open by reading
        // these back off `query-block`. A round trip that did not hold would
        // leave `attached` false for ever, which is how the platform ended up
        // asking QEMU to plug in a disk it already had — `Duplicate nodes with
        // node-name='…'`, once a pass, while the guest ran perfectly.
        for name in [
            "projects/p1/volumes/data",
            "projects/kunde-3/volumes/db-1",
            "projects/p1/volumes/volume-e0fc2ec6",
        ] {
            assert_eq!(from_qmp_id(&qmp_id(name)).as_deref(), Some(name));
        }
    }

    #[test]
    fn a_device_that_is_not_ours_is_not_claimed_as_a_volume() {
        // A guest has a root disk and may have a CD. Reading either back as a
        // volume would have the node report one the cell never made.
        for id in ["root", "virtio-disk0", "ide0-cd0", ""] {
            assert_eq!(from_qmp_id(id), None, "{id} was read as a volume");
        }
    }
}

#[cfg(test)]
mod trimming_the_console {
    use std::io::Write;

    use super::*;

    fn scratch(name: &str, bytes: &[u8]) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!("velstra-trim-{name}-{}", std::process::id()));
        std::fs::File::create(&path)
            .unwrap()
            .write_all(bytes)
            .unwrap();
        path
    }

    #[test]
    fn a_log_under_the_cap_is_left_exactly_alone() {
        let path = scratch("small", b"boot line one\nboot line two\n");
        trim_console(&path, 1024, 512);
        assert_eq!(
            std::fs::read(&path).unwrap(),
            b"boot line one\nboot line two\n"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_log_over_the_cap_keeps_its_tail_and_says_what_went() {
        // A boot loop's worth of lines, far over the cap.
        let mut big = Vec::new();
        for i in 0..5000 {
            big.extend_from_slice(format!("console line {i}\n").as_bytes());
        }
        let path = scratch("big", &big);
        trim_console(&path, 16 * 1024, 4 * 1024);

        let after = std::fs::read_to_string(&path).unwrap();
        assert!(after.len() < 8 * 1024, "still {} bytes", after.len());
        // The newest line survived; the note says bytes were trimmed; and the
        // kept tail starts on a whole line, not the middle of one.
        assert!(
            after.ends_with("console line 4999\n"),
            "the tail is not the newest output"
        );
        assert!(after.starts_with("[... "), "{}", &after[..60]);
        let second_line = after.lines().nth(1).unwrap();
        assert!(
            second_line.starts_with("console line "),
            "half a line survived: {second_line:?}"
        );
        let _ = std::fs::remove_file(&path);
    }
}

// ---- what a guest is using -------------------------------------------------

/// One reading of a host process, from `/proc`.
///
/// Two numbers, and both are what the *host* sees: CPU time the kernel has
/// charged to the VMM process, and how much memory it is actually holding.
/// Neither is what the guest believes about itself, and that is deliberate —
/// the guest's own belief needs an agent inside it, and the host's view is the
/// one that decides whether a node is full.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ProcessSample {
    /// User + system time, in milliseconds.
    pub cpu_ms: u64,
    /// Resident set size, in mebibytes.
    pub memory_mib: u64,
}

/// Read one process's CPU time and resident memory.
///
/// `None` when the process is gone or `/proc` is not readable — a machine
/// where this cannot be answered reports nothing rather than zero, because a
/// zero reads as "idle" and idle is a decision somebody makes on.
pub fn sample_process(pid: u32) -> Option<ProcessSample> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The comm field can hold spaces and brackets, so the fields after it are
    // found from the *last* `)` rather than by splitting the whole line — the
    // classic way to misparse this file.
    let rest = stat.rsplit_once(')')?.1;
    let fields: Vec<&str> = rest.split_whitespace().collect();
    // After the `)` the first field is `state`, so utime is index 11 and stime
    // 12 counting from there (fields 14 and 15 of the file, one-based).
    let utime: u64 = fields.get(11)?.parse().ok()?;
    let stime: u64 = fields.get(12)?.parse().ok()?;
    Some(ProcessSample {
        // Ticks are hundredths of a second, so a tick is ten milliseconds.
        cpu_ms: (utime + stime).saturating_mul(1000 / USER_HZ),
        // From `status` rather than from `stat`'s page count: `VmRSS` is
        // already in kibibytes, which spares this a page-size lookup and the
        // one unsafe call it would need.
        memory_mib: resident_kib(pid)? / 1024,
    })
}

/// Ticks per second, as `/proc` reports CPU time.
///
/// A constant of the Linux userspace ABI rather than of the kernel's own
/// timer: `/proc` has reported in hundredths of a second since it existed, and
/// changing `CONFIG_HZ` does not change it. Reading it at runtime would mean
/// an unsafe call for a number that cannot vary.
const USER_HZ: u64 = 100;

/// Resident memory in kibibytes, from `/proc/<pid>/status`.
fn resident_kib(pid: u32) -> Option<u64> {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            return rest.split_whitespace().next()?.parse().ok();
        }
    }
    None
}

/// Bytes and packets across one link, from `sysfs`.
///
/// Counted at the **host** end of the tap, so "received" here is what the
/// guest sent. Named from the guest's side anyway, because that is whose
/// traffic a person is asking about — see [`link_counters`]'s caller.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LinkCounters {
    pub rx_bytes: u64,
    pub tx_bytes: u64,
    pub rx_packets: u64,
    pub tx_packets: u64,
}

/// Read one network device's counters. `None` when the device is not there.
pub fn link_counters(device: &str) -> Option<LinkCounters> {
    // A device name comes from this node's own datapath, never from a request
    // — but it becomes a path, so a name that could climb out of the
    // directory is refused rather than trusted.
    if device.is_empty() || device.contains('/') || device.contains("..") {
        return None;
    }
    let read = |what: &str| -> Option<u64> {
        std::fs::read_to_string(format!("/sys/class/net/{device}/statistics/{what}"))
            .ok()?
            .trim()
            .parse()
            .ok()
    };
    Some(LinkCounters {
        rx_bytes: read("rx_bytes")?,
        tx_bytes: read("tx_bytes")?,
        rx_packets: read("rx_packets")?,
        tx_packets: read("tx_packets")?,
    })
}

#[cfg(test)]
mod usage_tests {
    use super::*;

    /// This process is one `/proc` certainly has, so the parse is exercised
    /// against a real file rather than a fixture that agrees with the parser.
    #[test]
    fn a_running_process_reads_back_with_memory() {
        let me = sample_process(std::process::id()).expect("this process is in /proc");
        assert!(
            me.memory_mib > 0,
            "a running test binary holds no resident memory: {me:?}"
        );
    }

    /// And one that is not there answers nothing rather than zero.
    #[test]
    fn a_process_that_is_gone_reads_as_nothing() {
        // A pid above the kernel's maximum cannot exist.
        assert_eq!(sample_process(u32::MAX), None);
    }

    /// The loopback device exists on every machine this runs on.
    #[test]
    fn a_real_link_reads_back() {
        assert!(link_counters("lo").is_some(), "no counters for lo");
        assert_eq!(link_counters("no-such-device-here"), None);
    }

    /// A name that could climb out of `/sys/class/net` is refused before it
    /// becomes a path.
    #[test]
    fn a_device_name_cannot_escape_its_directory() {
        assert_eq!(link_counters("../../etc"), None);
        assert_eq!(link_counters(""), None);
    }
}
