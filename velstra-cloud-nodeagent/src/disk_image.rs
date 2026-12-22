//! Every conversion of a disk, and the format every disk is opened as.
//!
//! **One door.** An image, a snapshot, a backup and a restore all come through
//! here, and nothing else in this crate asks `qemu-img` to convert. A test
//! below reads the source of the crate and fails when that stops being true.
//!
//! What the door holds:
//!
//! * The format of the source is stated. It comes from the record of the image,
//!   backup or volume, and `qemu-img` is never left to work it out.
//! * A qcow2 source is self-contained, and an image is what its record says.
//!   See [`velstra_cloud_model::disk_image`].
//! * The conversion runs with little more than the two files: no network, one
//!   capability, no other part of the filesystem, and limits on memory, time and
//!   how much it writes. See [`confined`].

use std::{
    ffi::OsString,
    io::{Read, Seek, SeekFrom},
    os::unix::fs::{FileTypeExt, MetadataExt},
    path::{Path, PathBuf},
    time::Duration,
};

use velstra_cloud_model::{
    disk_image::{HEAD_BYTES, check},
    resources::ImageFormat,
};

use crate::host::{HostError, Result};

const GIB: u64 = 1 << 30;

/// The largest disk an image may claim to hold. By what its header says.
const LARGEST_IMAGE_BYTES: u64 = 4096 * GIB;

/// `qemu-img convert` works in a few buffers of 2 MiB.
const MEMORY_LIMIT: &str = "1G";

/// What a conversion may take: a start, and then the disk at a slow rate.
const TIME_BASE: Duration = Duration::from_secs(30 * 60);
const SLOWEST_BYTES_PER_SECOND: u64 = 4 << 20;

/// What a qcow2 needs beside the data itself, generously.
const METADATA_BYTES: u64 = 64 << 20;
const METADATA_SHARE: u64 = 100;

/// Where a program and its libraries are, on Debian and on NixOS.
const PROGRAM_PATHS: [&str; 7] = [
    "/usr",
    "/bin",
    "/lib",
    "/lib64",
    "/nix/store",
    "/etc/ld.so.cache",
    "/etc/alternatives",
];

/// A disk, and the format somebody recorded for it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Disk<'a> {
    pub path: &'a Path,
    pub format: ImageFormat,
}

impl<'a> Disk<'a> {
    pub fn raw(path: &'a Path) -> Self {
        Self {
            path,
            format: ImageFormat::Raw,
        }
    }

    pub fn qcow2(path: &'a Path) -> Self {
        Self {
            path,
            format: ImageFormat::Qcow2,
        }
    }
}

/// As `qemu-img`, QEMU and Cloud Hypervisor's command line spell it.
pub fn name(format: ImageFormat) -> &'static str {
    match format {
        ImageFormat::Raw => "raw",
        ImageFormat::Qcow2 => "qcow2",
    }
}

/// The format of a volume at the place its pool gave it.
///
/// Decided by the kind of storage, which the front of the place says and the
/// pool alone writes. An RBD image and a block device are raw, whatever they
/// are called. The only pool that hands out files is the directory pool, and it
/// writes qcow2.
pub fn volume_format(place: &str) -> ImageFormat {
    if place.starts_with("rbd:") || place.starts_with("/dev/") {
        ImageFormat::Raw
    } else {
        ImageFormat::Qcow2
    }
}

/// Convert an image: it has to be what its record says, and self-contained.
pub async fn convert_image(qemu_img: &str, from: Disk<'_>, to: Disk<'_>) -> Result<()> {
    check_image(from)?;
    convert(qemu_img, from, to).await
}

/// Whether an image is what its record says, and self-contained.
pub fn check_image(image: Disk<'_>) -> Result<()> {
    let bytes = judged_size(image)?;
    if bytes > LARGEST_IMAGE_BYTES {
        return Err(refused(
            image,
            &format!(
                "it claims to hold {} GiB, and {} GiB is the most this platform converts",
                bytes.div_ceil(GIB),
                LARGEST_IMAGE_BYTES / GIB
            ),
        ));
    }
    Ok(())
}

/// The qcow2 images in a directory that a conversion would refuse, and why.
///
/// For the images a machine cached before the rule existed. Only reads. A file
/// without a qcow2 header is a raw image, about which there is nothing to say.
pub fn refused_images(dir: &Path) -> Result<Vec<(PathBuf, String)>> {
    let mut refused = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        if !path.is_file() || check_image(Disk::raw(&path)).is_ok() {
            continue;
        }
        if let Err(why) = check_image(Disk::qcow2(&path)) {
            refused.push((path, why.to_string()));
        }
    }
    refused.sort();
    Ok(refused)
}

/// Convert a disk this platform wrote itself: a volume, a snapshot, a backup.
///
/// A raw one is not looked at. Its first sector belongs to a guest, so it says
/// nothing about the disk.
pub async fn convert(qemu_img: &str, from: Disk<'_>, to: Disk<'_>) -> Result<()> {
    let bytes = match from.format {
        ImageFormat::Qcow2 => judged_size(from)?,
        ImageFormat::Raw => length_of(from.path)?,
    };
    convert_within(qemu_img, from, to, &Limits::for_disk(bytes, to.format)).await
}

async fn convert_within(
    qemu_img: &str,
    from: Disk<'_>,
    to: Disk<'_>,
    limits: &Limits,
) -> Result<()> {
    // Resolved, because a link into a profile leads out of what the unit sees.
    let program = resolved(&find_program(qemu_img)?)?;
    let source = resolved(from.path)?;
    // There before the conversion starts, so it can be the one thing that is
    // writable for it. A block device already is.
    let target = prepared(to.path)?;
    let conversion = [
        OsString::from("convert"),
        "-f".into(),
        name(from.format).into(),
        "-O".into(),
        name(to.format).into(),
        source.clone().into(),
        target.clone().into(),
    ];
    let mut command = if can_confine() {
        let mut command = tokio::process::Command::new("systemd-run");
        command
            .args(confined(&source, &target, limits))
            .arg("--")
            .arg(&program);
        command
    } else {
        tokio::process::Command::new(&program)
    };
    command.args(&conversion).kill_on_drop(true);
    // The unit has its own limit. This one is for the agent without systemd,
    // and a little later so that the unit's own answer wins.
    let patience = limits.time + Duration::from_secs(30);
    let done = tokio::time::timeout(patience, command.output())
        .await
        .map_err(|_| HostError::failed(format!("converting {} took too long", source.display())))?
        .map_err(|e| HostError::failed(format!("running {qemu_img} convert: {e}")))?;
    if done.status.success() {
        return Ok(());
    }
    Err(HostError::failed(format!(
        "{} could not be converted to {}: {}",
        from.path.display(),
        name(to.format),
        what_went_wrong(&done)
    )))
}

fn what_went_wrong(done: &std::process::Output) -> String {
    let said = String::from_utf8_lossy(&done.stderr);
    match said.trim() {
        "" => format!(
            "it stopped with {}, over a limit on its time, memory or output",
            done.status
        ),
        said => said.to_string(),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Limits {
    time: Duration,
    output_bytes: u64,
}

impl Limits {
    fn for_disk(bytes: u64, to: ImageFormat) -> Self {
        let metadata = match to {
            ImageFormat::Raw => 0,
            ImageFormat::Qcow2 => METADATA_BYTES + bytes / METADATA_SHARE,
        };
        Self {
            time: TIME_BASE + Duration::from_secs(bytes / SLOWEST_BYTES_PER_SECOND),
            output_bytes: bytes.next_multiple_of(4096) + metadata,
        }
    }
}

/// The options that leave a conversion with its two files and nothing else.
///
/// The user stays root, because an unprivileged one could not open a pool's
/// files without changing who owns them. Of root's capabilities it keeps the one
/// to read an image somebody else owns; what else that would reach is not
/// mounted.
fn confined(source: &Path, target: &Path, limits: &Limits) -> Vec<OsString> {
    let mut args: Vec<OsString> = ["--quiet", "--wait", "--collect", "--pipe"]
        .map(OsString::from)
        .to_vec();
    let mut set = |property: String| args.push(format!("--property={property}").into());
    for fixed in [
        "TemporaryFileSystem=/",
        "PrivateNetwork=yes",
        "RestrictAddressFamilies=AF_UNIX",
        "CapabilityBoundingSet=CAP_DAC_OVERRIDE",
        "NoNewPrivileges=yes",
        "RestrictNamespaces=yes",
        "RestrictSUIDSGID=yes",
        "SystemCallFilter=@system-service",
        "SystemCallArchitectures=native",
        "DevicePolicy=closed",
        "TasksMax=256",
        "MemorySwapMax=0",
    ] {
        set(fixed.into());
    }
    set(format!("MemoryMax={MEMORY_LIMIT}"));
    set(format!("RuntimeMaxSec={}", limits.time.as_secs()));
    set(format!("LimitFSIZE={}", limits.output_bytes));
    for path in PROGRAM_PATHS {
        set(format!("BindReadOnlyPaths=-{path}"));
    }
    set(format!("BindReadOnlyPaths={}", unit_path(source)));
    set(format!("BindPaths={}", unit_path(target)));
    for (disk, access) in [(source, "r"), (target, "rw")] {
        if is_block_device(disk) {
            set(format!("DeviceAllow={} {access}", disk.display()));
        }
    }
    args
}

/// A path as `systemd-run` reads it in a bind option: quoted, because a space or
/// a colon would end it.
fn unit_path(path: &Path) -> String {
    let path = path.display().to_string();
    format!("\"{}\"", path.replace('\\', "\\\\").replace('"', "\\\""))
}

/// Whether this process may ask the system's manager for a unit.
///
/// A development agent runs without root and a test without systemd. Both only
/// ever convert what the same person put there.
fn can_confine() -> bool {
    Path::new("/run/systemd/system").is_dir()
        && std::fs::metadata("/proc/self").is_ok_and(|me| me.uid() == 0)
}

fn judged_size(image: Disk<'_>) -> Result<u64> {
    let mut head = Vec::with_capacity(HEAD_BYTES);
    std::fs::File::open(image.path)
        .and_then(|file| file.take(HEAD_BYTES as u64).read_to_end(&mut head))
        .map_err(|e| refused(image, &e.to_string()))?;
    match check(&head, image.format).map_err(|why| refused(image, &why))? {
        Some(bytes) => Ok(bytes),
        None => length_of(image.path),
    }
}

fn refused(image: Disk<'_>, why: &str) -> HostError {
    HostError::failed(format!("{} is refused: {why}", image.path.display()))
}

/// By seeking and not by asking for the size, which is zero for a device.
fn length_of(path: &Path) -> Result<u64> {
    std::fs::File::open(path)
        .and_then(|mut file| file.seek(SeekFrom::End(0)))
        .map_err(|e| HostError::failed(format!("{}: {e}", path.display())))
}

fn is_block_device(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|m| m.file_type().is_block_device())
}

fn resolved(path: &Path) -> Result<PathBuf> {
    std::fs::canonicalize(path).map_err(|e| HostError::failed(format!("{}: {e}", path.display())))
}

fn prepared(path: &Path) -> Result<PathBuf> {
    if !path.exists() {
        std::fs::File::create_new(path)
            .map_err(|e| HostError::failed(format!("creating {}: {e}", path.display())))?;
    }
    resolved(path)
}

/// A transient unit does not inherit this process's `PATH`.
fn find_program(name: &str) -> Result<PathBuf> {
    if name.contains('/') {
        return Ok(name.into());
    }
    std::env::var_os("PATH")
        .and_then(|paths| {
            std::env::split_paths(&paths)
                .map(|dir| dir.join(name))
                .find(|candidate| candidate.is_file())
        })
        .ok_or_else(|| HostError::failed(format!("{name} is not installed on this machine")))
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    fn have_qemu_img() -> bool {
        find_program("qemu-img").is_ok()
    }

    fn qemu_img(args: &[&str]) {
        let done = std::process::Command::new("qemu-img")
            .args(args)
            .output()
            .unwrap();
        assert!(
            done.status.success(),
            "{}",
            String::from_utf8_lossy(&done.stderr)
        );
    }

    /// A raw disk of 1 MiB with something on it, and the same one as qcow2.
    fn disks(dir: &Path) -> (PathBuf, PathBuf) {
        let (raw, qcow2) = (dir.join("disk.raw"), dir.join("disk.qcow2"));
        let mut bytes = vec![0u8; 1 << 20];
        bytes[512..519].copy_from_slice(b"VELSTRA");
        std::fs::write(&raw, bytes).unwrap();
        qemu_img(&[
            "convert",
            "-f",
            "raw",
            "-O",
            "qcow2",
            raw.to_str().unwrap(),
            qcow2.to_str().unwrap(),
        ]);
        (raw, qcow2)
    }

    #[tokio::test]
    async fn a_valid_image_of_either_format_becomes_the_disk_inside_it() {
        if !have_qemu_img() {
            eprintln!("skipped: no qemu-img on this machine");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let (raw, qcow2) = disks(dir.path());
        let expected = std::fs::read(&raw).unwrap();
        for (nth, image) in [Disk::raw(&raw), Disk::qcow2(&qcow2)]
            .into_iter()
            .enumerate()
        {
            let there = dir.path().join(format!("{nth}.qcow2"));
            convert_image("qemu-img", image, Disk::qcow2(&there))
                .await
                .unwrap();
            let back = dir.path().join(format!("{nth}.raw"));
            convert("qemu-img", Disk::qcow2(&there), Disk::raw(&back))
                .await
                .unwrap();
            assert_eq!(std::fs::read(&back).unwrap(), expected, "{image:?}");
        }
    }

    #[tokio::test]
    async fn an_image_that_does_not_match_its_record_is_refused() {
        if !have_qemu_img() {
            eprintln!("skipped: no qemu-img on this machine");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let (raw, qcow2) = disks(dir.path());
        let out = dir.path().join("out");
        for wrong in [Disk::raw(&qcow2), Disk::qcow2(&raw)] {
            let why = convert_image("qemu-img", wrong, Disk::raw(&out))
                .await
                .unwrap_err()
                .to_string();
            assert!(why.contains("is recorded as"), "{why}");
            assert!(!out.exists(), "something was written for a refused image");
        }
    }

    #[tokio::test]
    async fn an_image_that_is_not_self_contained_is_refused() {
        if !have_qemu_img() {
            eprintln!("skipped: no qemu-img on this machine");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let (raw, _) = disks(dir.path());
        let overlay = dir.path().join("overlay.qcow2");
        qemu_img(&[
            "create",
            "-f",
            "qcow2",
            "-F",
            "raw",
            "-b",
            raw.to_str().unwrap(),
            overlay.to_str().unwrap(),
        ]);
        let out = dir.path().join("out");
        for refused in [
            convert_image("qemu-img", Disk::qcow2(&overlay), Disk::raw(&out)).await,
            convert("qemu-img", Disk::qcow2(&overlay), Disk::raw(&out)).await,
        ] {
            let why = refused.unwrap_err().to_string();
            assert!(why.contains("self-contained"), "{why}");
        }
        assert!(!out.exists());

        // And an operator can find it among the ones that are fine.
        let refused = refused_images(dir.path()).unwrap();
        assert_eq!(refused.len(), 1, "{refused:?}");
        assert_eq!(refused[0].0, overlay);
    }

    /// Only where there is a system manager to ask, which is every node and no
    /// ordinary build machine.
    #[tokio::test]
    async fn a_confined_conversion_stops_at_its_output_limit() {
        if !have_qemu_img() || !can_confine() {
            eprintln!("skipped: needs qemu-img, root and systemd");
            return;
        }
        let base = tempfile::tempdir().unwrap();
        // What a bind option would trip over if the path were not quoted.
        let dir = base.path().join("a b:c");
        std::fs::create_dir(&dir).unwrap();
        let (from, to) = (dir.join("from"), dir.join("to"));
        let bytes: Vec<u8> = (0..4u32 << 20).map(|n| (n % 251) as u8).collect();
        std::fs::write(&from, &bytes).unwrap();
        // Copied here by an operator, and readable by nobody else.
        std::os::unix::fs::chown(&from, Some(1000), Some(1000)).unwrap();
        std::fs::set_permissions(&from, std::fs::Permissions::from_mode(0o600)).unwrap();

        convert("qemu-img", Disk::raw(&from), Disk::raw(&to))
            .await
            .unwrap();
        assert_eq!(std::fs::read(&to).unwrap(), bytes);

        let tight = Limits {
            time: Duration::from_secs(60),
            output_bytes: 1 << 20,
        };
        convert_within("qemu-img", Disk::raw(&from), Disk::raw(&to), &tight)
            .await
            .expect_err("it wrote more than it was allowed to");
        assert!(std::fs::metadata(&to).unwrap().len() <= tight.output_bytes);
    }

    /// A volume's bytes are its guest's, and are copied as they are.
    #[tokio::test]
    async fn a_raw_volume_is_copied_whatever_is_on_it() {
        if !have_qemu_img() {
            eprintln!("skipped: no qemu-img on this machine");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let (_, content) = disks(dir.path());
        let (there, back) = (dir.path().join("there"), dir.path().join("back"));
        convert("qemu-img", Disk::raw(&content), Disk::qcow2(&there))
            .await
            .unwrap();
        convert("qemu-img", Disk::qcow2(&there), Disk::raw(&back))
            .await
            .unwrap();
        let expected = std::fs::read(&content).unwrap();
        let copied = std::fs::read(&back).unwrap();
        assert_eq!(copied[..expected.len()], expected[..]);
    }

    #[test]
    fn an_image_that_claims_an_absurd_size_is_refused() {
        if !have_qemu_img() {
            eprintln!("skipped: no qemu-img on this machine");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let huge = dir.path().join("huge.qcow2");
        qemu_img(&["create", "-f", "qcow2", huge.to_str().unwrap(), "5T"]);
        let why = check_image(Disk::qcow2(&huge)).unwrap_err().to_string();
        assert!(why.contains("5120 GiB"), "{why}");
    }

    #[test]
    fn the_kind_of_storage_decides_the_format_and_a_name_does_not() {
        assert_eq!(volume_format("/srv/pool/a.qcow2"), ImageFormat::Qcow2);
        assert_eq!(volume_format("/dev/vg0/velstra-a"), ImageFormat::Raw);
        assert_eq!(volume_format("/dev/vg0/velstra-a.b"), ImageFormat::Raw);
        assert_eq!(volume_format("rbd:volumes/a"), ImageFormat::Raw);
    }

    #[test]
    fn a_confined_conversion_has_its_two_files_and_its_limits() {
        let limits = Limits::for_disk(10 * GIB, ImageFormat::Raw);
        assert_eq!(limits.output_bytes, 10 * GIB);
        assert_eq!(limits.time, Duration::from_secs(30 * 60 + 2560));
        let args: Vec<String> = confined(Path::new("/srv/in: 1"), Path::new("/srv/out"), &limits)
            .into_iter()
            .map(|a| a.into_string().unwrap())
            .collect();
        for wanted in [
            "--wait",
            "--property=TemporaryFileSystem=/",
            "--property=PrivateNetwork=yes",
            "--property=CapabilityBoundingSet=CAP_DAC_OVERRIDE",
            "--property=NoNewPrivileges=yes",
            "--property=MemoryMax=1G",
            "--property=RuntimeMaxSec=4360",
            "--property=LimitFSIZE=10737418240",
            "--property=BindReadOnlyPaths=\"/srv/in: 1\"",
            "--property=BindPaths=\"/srv/out\"",
        ] {
            assert!(args.iter().any(|a| a == wanted), "{wanted} not in {args:?}");
        }
        let qcow2 = Limits::for_disk(10 * GIB, ImageFormat::Qcow2);
        assert!(qcow2.output_bytes > limits.output_bytes);
    }

    /// The door stays the only one.
    ///
    /// Reads this crate's own source: `convert` is said here and nowhere else,
    /// and the other files that call `qemu-img` at all are the ones below,
    /// whose calls were read and name their format.
    #[test]
    fn nothing_else_in_this_crate_converts_a_disk() {
        const MAY_CALL_IT: [&str; 6] = [
            "disk_image.rs",
            "hostfs.rs",
            "directory_pool.rs",
            "lvm_pool.rs",
            "ceph_pool.rs",
            "ceph_access.rs",
        ];
        fn files(dir: &Path, found: &mut Vec<PathBuf>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    files(&path, found);
                } else if path.extension().is_some_and(|e| e == "rs") {
                    found.push(path);
                }
            }
        }
        let mut found = Vec::new();
        files(
            &Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
            &mut found,
        );
        assert!(found.len() > 20, "the source was not found");
        for path in found {
            let file = path.file_name().unwrap().to_str().unwrap().to_string();
            let source = std::fs::read_to_string(&path).unwrap();
            if file != "disk_image.rs" {
                assert!(
                    !source.contains("\"convert\""),
                    "{file} converts a disk itself; call disk_image::convert"
                );
            }
            if !MAY_CALL_IT.contains(&file.as_str()) {
                assert!(
                    !source.contains("\"qemu-img\""),
                    "{file} calls qemu-img; go through disk_image, or state the format and \
                     add it to the list here"
                );
            }
        }
    }
}
