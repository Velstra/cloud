//! The file an image arrives in, before it is one.
//!
//! It has a name of its own that says so, and is locked by whoever writes it. The
//! node and the pool agent of a machine share the directory, and either may be ended
//! at any moment: what is not locked has no writer any more.

use std::{
    fs::File,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

use tokio::io::AsyncWriteExt;

use crate::host::{HostError, Result};

const PARTIAL: &str = ".partial";

/// How much is written before the disk is looked at again. Others write there too.
const LOOKED_AT_EVERY: u64 = 64 << 20;

/// Between making a file and locking it, it looks like one that was left.
const JUST_MADE: Duration = Duration::from_secs(30);

/// A file that is on its way here. It is gone again unless it arrives.
pub(super) struct Landing {
    arriving: Arrived,
    file: tokio::fs::File,
    /// How many bytes it may still have.
    left: u64,
    reserve: u64,
    unlooked: u64,
}

/// A file that nobody else writes to and nobody knows yet. Removed with this, unless
/// it was given another name.
pub struct Arrived {
    path: PathBuf,
    /// Holds the lock.
    _file: File,
}

impl Arrived {
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for Arrived {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

impl Landing {
    /// For the bytes that are to be filed under `name`.
    pub async fn open(dir: &Path, name: &str, size_bytes: u64, reserve: u64) -> Result<Self> {
        static MADE: AtomicU64 = AtomicU64::new(0);

        forget_unfinished(dir);
        has_room(dir, size_bytes, reserve)?;
        let nth = MADE.fetch_add(1, Ordering::Relaxed);
        let path = dir.join(format!("{name}.{}-{nth}{PARTIAL}", std::process::id()));
        let failed = |e: std::io::Error| HostError::failed(format!("{}: {e}", path.display()));
        let file = File::create_new(&path).map_err(failed)?;
        // Where there are no locks nobody finds one free either, and nothing is
        // removed that may still be written.
        if let Err(error) = lock(&file) {
            tracing::warn!(path = %path.display(), %error, "cannot lock an image that arrives");
        }
        let written = file.try_clone().map_err(failed)?;
        Ok(Self {
            arriving: Arrived { path, _file: file },
            file: tokio::fs::File::from_std(written),
            left: size_bytes,
            reserve,
            unlooked: 0,
        })
    }

    pub async fn write(&mut self, piece: &[u8]) -> Result<()> {
        let size = piece.len() as u64;
        self.left = self.left.checked_sub(size).ok_or_else(|| {
            HostError::failed("the image is larger than it was when it was verified")
        })?;
        self.unlooked += size;
        if self.unlooked >= LOOKED_AT_EVERY {
            let path = &self.arriving.path;
            has_room(path.parent().unwrap_or(path), self.left, self.reserve)?;
            self.unlooked = 0;
        }
        let written = self.file.write_all(piece).await;
        written.map_err(|e| self.not_written(e))
    }

    /// All of it was written.
    pub async fn arrived(mut self) -> Result<Arrived> {
        if self.left > 0 {
            return Err(HostError::failed(
                "the image is smaller than it was when it was verified",
            ));
        }
        let flushed = self.file.flush().await;
        flushed.map_err(|e| self.not_written(e))?;
        Ok(self.arriving)
    }

    fn not_written(&self, error: std::io::Error) -> HostError {
        HostError::failed(format!("writing {}: {error}", self.arriving.path.display()))
    }
}

/// What a file under `incoming` is on its way to be, if it is on its way.
pub fn arriving_as(file: &str) -> Option<&str> {
    let of = file.strip_suffix(PARTIAL)?;
    Some(of.split_once('.').map_or(of, |(name, _)| name))
}

/// Remove what an agent has left that ended half way, and say how many there were.
pub fn forget_unfinished(dir: &Path) -> usize {
    let entries = std::fs::read_dir(dir).into_iter().flatten().flatten();
    entries
        .filter(|entry| arriving_as(&entry.file_name().to_string_lossy()).is_some())
        .map(|entry| entry.path())
        .filter(|path| was_left(path).unwrap_or(false))
        .filter(|path| match std::fs::remove_file(path) {
            Ok(()) => true,
            Err(error) => {
                tracing::warn!(%error, file = %path.display(), "could not reclaim");
                false
            }
        })
        .count()
}

/// For as long as the file is open somewhere, and only one at a time.
fn lock(file: &File) -> rustix::io::Result<()> {
    rustix::fs::flock(file, rustix::fs::FlockOperation::NonBlockingLockExclusive)
}

fn was_left(path: &Path) -> std::io::Result<bool> {
    // To write, though nothing is written: on NFS only such a file can be locked.
    let file = File::options().read(true).write(true).open(path)?;
    let age = file.metadata()?.modified()?.elapsed().unwrap_or_default();
    Ok(age >= JUST_MADE && lock(&file).is_ok())
}

/// Whether `more` bytes fit into `dir` and leave `reserve` free.
fn has_room(dir: &Path, more: u64, reserve: u64) -> Result<()> {
    let disk = rustix::fs::statvfs(dir)
        .map_err(|e| HostError::failed(format!("{}: {e}", dir.display())))?;
    let free = disk.f_bavail.saturating_mul(disk.f_frsize);
    if free >= more.saturating_add(reserve) {
        return Ok(());
    }
    let gib = |bytes: u64| bytes.div_ceil(1 << 30);
    tracing::warn!(dir = %dir.display(), free, more, reserve, "no room for an image");
    Err(HostError::failed(format!(
        "there is no room for the image here: it needs {} GiB, and {} GiB stay free for the guests",
        gib(more),
        gib(reserve)
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    const NAME: &str = "sha256-ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

    fn files(dir: &Path) -> Vec<String> {
        let found = std::fs::read_dir(dir).unwrap();
        found
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect()
    }

    /// Others write there too, so it is looked at again on the way.
    #[tokio::test]
    async fn a_disk_that_fills_up_meanwhile_ends_it() {
        let dir = tempfile::tempdir().unwrap();
        let mut landing = Landing::open(dir.path(), NAME, LOOKED_AT_EVERY + 2, 0)
            .await
            .unwrap();
        landing.reserve = u64::MAX;
        landing.write(b"a").await.unwrap();
        landing.unlooked = LOOKED_AT_EVERY - 1;
        let why = landing.write(b"b").await.unwrap_err().to_string();
        assert!(why.contains("no room"), "{why}");
        drop(landing);
        assert!(files(dir.path()).is_empty());
    }

    #[tokio::test]
    async fn half_a_file_has_not_arrived() {
        let dir = tempfile::tempdir().unwrap();
        let mut landing = Landing::open(dir.path(), NAME, 3, 0).await.unwrap();
        landing.write(b"ab").await.unwrap();
        let Err(why) = landing.arrived().await else {
            panic!("it is not whole");
        };
        assert!(why.to_string().contains("smaller"), "{why}");
        assert!(files(dir.path()).is_empty());
    }

    /// Nodes that share the directory sweep it as well. What another one is fetching is
    /// left, however old the sweep is meant to be for and however long it takes.
    #[tokio::test]
    async fn a_sweep_leaves_what_another_node_is_fetching() {
        let dir = tempfile::tempdir().unwrap();
        let mut theirs = Landing::open(dir.path(), NAME, 2, 0).await.unwrap();
        theirs.write(b"a").await.unwrap();
        let old = std::time::SystemTime::now() - 2 * JUST_MADE;
        let file = File::options().write(true).open(&theirs.arriving.path);
        file.unwrap().set_modified(old).unwrap();

        assert_eq!(crate::hostfs::forget_stale_arrivals(dir.path(), 0), 0);
        let arriving = crate::hostfs::arriving(dir.path()).await;
        assert_eq!(arriving.into_iter().collect::<Vec<_>>(), [NAME]);
        theirs.write(b"b").await.unwrap();
        let whole = theirs.arrived().await.unwrap();
        assert_eq!(std::fs::read(whole.path()).unwrap(), b"ab");
    }

    /// Two agents of one machine may fetch the same image at the same time.
    #[tokio::test]
    async fn each_writer_has_a_file_of_its_own_and_leaves_the_others() {
        let dir = tempfile::tempdir().unwrap();
        let mut one = Landing::open(dir.path(), NAME, 1, 0).await.unwrap();
        let old = std::time::SystemTime::now() - 2 * JUST_MADE;
        let age = |path: &Path| {
            let file = File::options().write(true).open(path).unwrap();
            file.set_modified(old).unwrap();
        };
        age(&one.arriving.path);
        // An earlier version wrote this one, and nobody writes it any more.
        let left = dir.path().join(format!("{NAME}{PARTIAL}"));
        let just_made = dir.path().join(format!("{NAME}.7-0{PARTIAL}"));
        for path in [&left, &just_made] {
            std::fs::write(path, b"half").unwrap();
        }
        age(&left);
        for name in files(dir.path()) {
            assert_eq!(arriving_as(&name), Some(NAME), "{name}");
        }

        let two = Landing::open(dir.path(), NAME, 1, 0).await.unwrap();
        assert_ne!(one.arriving.path, two.arriving.path);
        assert!(!left.exists() && just_made.exists());
        one.write(b"a").await.unwrap();
        let one = one.arrived().await.unwrap();
        assert_eq!(std::fs::read(one.path()).unwrap(), b"a");
        assert_eq!(std::fs::read(&two.arriving.path).unwrap(), b"");
    }
}
