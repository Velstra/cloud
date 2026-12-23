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
//! * A block device that a new disk begins on is cleared where nothing is copied
//!   to. See [`clear`].
//! * The conversion runs with little more than the two files: no network, one
//!   capability, no other part of the filesystem, and limits on memory and on
//!   how much it writes. It ends with the agent, or when it gets no further.
//!   See [`confine`].

mod clear;
mod confine;

use std::{
    ffi::OsString,
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
};

pub(crate) use clear::clear;
pub(crate) use confine::as_written;
use confine::{Limits, find_program};
use velstra_cloud_model::{disk_image, resources::ImageFormat};

use crate::{
    file_calls::{on_file, on_file_within},
    host::{HostError, Result},
};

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
    check_image(from).await?;
    convert(qemu_img, from, to).await
}

/// Whether an image is what its record says, and self-contained.
pub async fn check_image(image: Disk<'_>) -> Result<()> {
    let format = image.format;
    on_file(image.path, move |path| judge(Disk { path, format })).await
}

fn judge(image: Disk<'_>) -> Result<()> {
    disk_image::check_image(&head_of(image)?, length_of(image.path)?, image.format)
        .map(|_| ())
        .map_err(|why| refused(image, &why))
}

/// An image as the cell knows it: the file a machine keeps it in, its name, and
/// the format its record says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Recorded {
    pub stored: String,
    pub name: String,
    pub format: ImageFormat,
}

/// One cached image, and what [`check_cached`] has to say about it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cached {
    pub is_usable: bool,
    pub said: String,
}

/// Hold the images a machine has cached against their records.
///
/// For the ones it fetched before the rule existed. Only reads. A file no record
/// names is described, so that somebody can compare it themselves.
pub fn check_cached(dir: &Path, records: &[Recorded]) -> Result<Vec<Cached>> {
    let mut files = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        if path.is_file() && path.extension().is_none_or(|e| e != "partial") {
            files.push(path);
        }
    }
    files.sort();
    Ok(files
        .iter()
        .flat_map(|path| {
            let file = path.file_name().unwrap_or_default().to_string_lossy();
            let named: Vec<_> = records.iter().filter(|r| r.stored == *file).collect();
            if named.is_empty() {
                return vec![unrecorded(path)];
            }
            named.into_iter().map(|r| against(path, r)).collect()
        })
        .collect())
}

fn against(path: &Path, record: &Recorded) -> Cached {
    let format = record.format;
    match judge(Disk { path, format }) {
        Ok(()) => Cached {
            is_usable: true,
            said: format!("{}: ok, {} as recorded", record.name, name(format)),
        },
        Err(why) => Cached {
            is_usable: false,
            said: format!("{}: {why}", record.name),
        },
    }
}

fn unrecorded(path: &Path) -> Cached {
    let found = if judge(Disk::raw(path)).is_ok() {
        Ok(ImageFormat::Raw)
    } else {
        judge(Disk::qcow2(path)).map(|()| ImageFormat::Qcow2)
    };
    Cached {
        is_usable: found.is_ok(),
        said: match found {
            Ok(format) => format!(
                "{}: ok if its record says {}; no record was found for it",
                path.display(),
                name(format)
            ),
            Err(why) => why.to_string(),
        },
    }
}

/// Convert a disk this platform wrote itself: a volume, a snapshot, a backup.
///
/// A raw one is not looked at. Its first sector belongs to a guest, so it says
/// nothing about the disk.
pub async fn convert(qemu_img: &str, from: Disk<'_>, to: Disk<'_>) -> Result<()> {
    let bytes = size_of(from).await?;
    convert_within(qemu_img, from, to, &Limits::for_disk(bytes, to.format)).await
}

/// How large the disk is that a guest would see. A conversion writes that much
/// of its target, also where the disk is empty, and nothing behind it.
pub(crate) async fn size_of(disk: Disk<'_>) -> Result<u64> {
    let format = disk.format;
    on_file(disk.path, move |path| match format {
        ImageFormat::Qcow2 => judged_size(Disk::qcow2(path)),
        ImageFormat::Raw => length_of(path),
    })
    .await
}

/// End a conversion to `target` that an earlier life of this agent left behind.
///
/// Every conversion does this for its own target. It is here for whoever wants
/// to remove what such a one was writing.
pub async fn stop_conversion_to(target: &Path) -> Result<()> {
    confine::stop(target).await
}

async fn convert_within(
    qemu_img: &str,
    from: Disk<'_>,
    to: Disk<'_>,
    limits: &Limits,
) -> Result<()> {
    confine::stop(to.path).await?;
    // Resolved, because a link into a profile leads out of what the unit sees.
    let program = resolved(&find_program(qemu_img)?)?;
    let source = on_file(from.path, resolved).await?;
    // There before the conversion starts, so it can be the one thing that is
    // writable for it. A block device already is.
    let (target, is_new) = on_file(to.path, prepared).await?;
    let conversion = [
        OsString::from("convert"),
        "-p".into(),
        "-f".into(),
        name(from.format).into(),
        "-O".into(),
        name(to.format).into(),
        source.clone().into(),
        target.clone().into(),
    ];
    let mut done = confine::run(&program, &conversion, (&source, &target, to.path), limits).await;
    if done.is_ok() {
        // `qemu-img` leaves it in the page cache, and what comes next says that
        // the disk is there.
        done = on_file_within(&target, limits.stall, written).await;
    }
    done.map_err(|why| {
        if is_new {
            let _ = std::fs::remove_file(&target);
        }
        HostError::failed(format!(
            "{} could not be converted to {}: {why}",
            from.path.display(),
            name(to.format),
        ))
    })
}

fn judged_size(image: Disk<'_>) -> Result<u64> {
    match disk_image::check(&head_of(image)?, image.format).map_err(|why| refused(image, &why))? {
        Some(bytes) => Ok(bytes),
        None => length_of(image.path),
    }
}

fn head_of(image: Disk<'_>) -> Result<Vec<u8>> {
    let mut head = Vec::with_capacity(disk_image::HEAD_BYTES);
    std::fs::File::open(image.path)
        .and_then(|file| {
            file.take(disk_image::HEAD_BYTES as u64)
                .read_to_end(&mut head)
        })
        .map_err(|e| refused(image, &e.to_string()))?;
    Ok(head)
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

fn resolved(path: &Path) -> Result<PathBuf> {
    std::fs::canonicalize(path).map_err(|e| HostError::failed(format!("{}: {e}", path.display())))
}

/// The file to write, and whether it was made for this.
fn prepared(path: &Path) -> Result<(PathBuf, bool)> {
    let is_new = !path.exists();
    if is_new {
        std::fs::File::create_new(path)
            .map_err(|e| HostError::failed(format!("creating {}: {e}", path.display())))?;
    }
    Ok((resolved(path)?, is_new))
}

fn written(path: &Path) -> Result<()> {
    std::fs::File::open(path)
        .and_then(|file| file.sync_all())
        .map_err(|e| HostError::failed(format!("writing {}: {e}", path.display())))
}

#[cfg(test)]
mod tests {
    use std::{os::unix::fs::PermissionsExt, time::Duration};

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
        let refused: Vec<_> = check_cached(dir.path(), &[])
            .unwrap()
            .into_iter()
            .filter(|image| !image.is_usable)
            .collect();
        assert_eq!(refused.len(), 1, "{refused:?}");
        assert!(refused[0].said.contains("overlay.qcow2"), "{refused:?}");
    }

    /// The likeliest thing to be wrong after an upgrade: a sound qcow2 whose
    /// record says raw, because that is the default and nothing minded.
    #[test]
    fn a_cached_image_is_held_against_its_record() {
        if !have_qemu_img() {
            eprintln!("skipped: no qemu-img on this machine");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        disks(dir.path());
        std::fs::write(dir.path().join("half.partial"), b"QFI\xfb").unwrap();
        let record = |stored: &str, name: &str, format| Recorded {
            stored: stored.into(),
            name: name.into(),
            format,
        };
        let said = check_cached(
            dir.path(),
            &[
                record("disk.qcow2", "images/right", ImageFormat::Qcow2),
                record("disk.qcow2", "images/wrong", ImageFormat::Raw),
                record("elsewhere", "images/not-here", ImageFormat::Raw),
            ],
        )
        .unwrap();
        let usable: Vec<bool> = said.iter().map(|image| image.is_usable).collect();
        assert_eq!(usable, [true, false, true], "{said:?}");
        assert!(said[0].said.contains("images/right: ok, qcow2"));
        assert!(said[1].said.contains("images/wrong") && said[1].said.contains("recorded as raw"));
        assert!(said[2].said.contains("disk.raw") && said[2].said.contains("no record"));
    }

    /// Which is no question on real storage, where the pages are given back.
    #[tokio::test]
    async fn a_disk_kept_in_memory_may_be_larger_than_the_limit() {
        if !confine::can_confine() || !have_qemu_img() {
            eprintln!("skipped: needs root, systemd and qemu-img");
            return;
        }
        assert!(!confine::is_in_memory(Path::new("/var/tmp")).unwrap());
        let on_disk = tempfile::tempdir_in("/var/tmp").unwrap();
        let in_memory = tempfile::tempdir_in("/dev/shm").unwrap();
        let (from, to) = (on_disk.path().join("from"), in_memory.path().join("to"));
        std::fs::write(&from, vec![0x55; 48 << 20]).unwrap();
        let limits = Limits {
            memory_bytes: 40 << 20,
            ..Limits::for_disk(48 << 20, ImageFormat::Raw)
        };
        convert_within("qemu-img", Disk::raw(&from), Disk::raw(&to), &limits)
            .await
            .unwrap();
        assert_eq!(std::fs::metadata(&to).unwrap().len(), 48 << 20);
    }

    /// Only where there is a system manager to ask, which is every node and no
    /// ordinary build machine.
    #[tokio::test]
    async fn a_confined_conversion_stops_at_its_output_limit() {
        if !have_qemu_img() || !confine::can_confine() {
            eprintln!("skipped: needs qemu-img, root and systemd");
            return;
        }
        let base = tempfile::tempdir().unwrap();
        // What a bind option would trip over if the path were not quoted.
        let dir = base.path().join("a b:c $HOME ${HOME} %n");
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
            stall: Duration::from_secs(60),
            output_bytes: 1 << 20,
            ..Limits::for_disk(4 << 20, ImageFormat::Raw)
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
        let why = judge(Disk::qcow2(&huge)).unwrap_err().to_string();
        assert!(why.contains("5120 GiB"), "{why}");
    }

    #[test]
    fn the_kind_of_storage_decides_the_format_and_a_name_does_not() {
        assert_eq!(volume_format("/srv/pool/a.qcow2"), ImageFormat::Qcow2);
        assert_eq!(volume_format("/dev/vg0/velstra-a"), ImageFormat::Raw);
        assert_eq!(volume_format("/dev/vg0/velstra-a.b"), ImageFormat::Raw);
        assert_eq!(volume_format("rbd:volumes/a"), ImageFormat::Raw);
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
            // `rbd` has subcommands of the same names, and no formats.
            let is_ceph = file.starts_with("ceph_");
            for call in ["\"info\",", "\"resize\","] {
                for (at, _) in source.match_indices(call).filter(|_| !is_ceph) {
                    let options: String = source[at..].chars().take(120).collect();
                    assert!(
                        options.contains("\"-f\""),
                        "{file} calls `qemu-img` without the format: {options}"
                    );
                }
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
