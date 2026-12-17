//! Writing a backend's snapshot stream to a file: bounded in time, and never
//! left behind half written.
//!
//! A snapshot is a long call by nature — the whole keyspace, streamed — so it
//! cannot live under the ten-second deadline every other store call has. It
//! got none at all instead, and a stream that stops sending without closing
//! (an HTTP/2 stream on a connection that is still alive, which the
//! connection's keep-alive cannot see) parked the caller for ever. The caller
//! was the API's housekeeping loop, so session sweeps and history compaction
//! stopped with it, and a store that is never compacted fills up.
//!
//! Two deadlines, because they catch different failures: `idle` is the longest
//! gap between two pieces of progress, which catches a stall within a minute
//! however large the store is, and `overall` caps the whole write, which
//! catches a stream that trickles forever.
//!
//! And one rule for the file: it is written as `etcd-<ms>.partial` and renamed
//! to `etcd-<ms>.snap` only when it is complete and synced. Every other way
//! out — an error, a deadline, the caller's task being cancelled — removes the
//! partial, so failed attempts cannot pile up beside the snapshots the API's
//! retention counts.

use std::{
    future::Future,
    path::{Path, PathBuf},
    time::Duration,
};

use async_trait::async_trait;

use crate::{Result, StoreError};

/// The suffix of a snapshot that is still being written, or never finished.
pub const PARTIAL_SUFFIX: &str = ".partial";

/// The suffix of a finished snapshot.
pub const SNAPSHOT_SUFFIX: &str = ".snap";

/// How long a snapshot may take, between two pieces of progress and in all.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Deadlines {
    /// The longest wait for the stream to open or for its next chunk.
    pub idle: Duration,
    /// The longest the whole snapshot may take, file sync and rename included.
    pub overall: Duration,
}

/// What [`crate::EtcdStore`] uses.
///
/// A minute without a single chunk is not a slow etcd, it is a stalled one. A
/// quarter of an hour in all is many gigabytes at disk speed, and well inside
/// the hour between two backups, so a stuck attempt is over long before the
/// next one is due.
pub const DEADLINES: Deadlines = Deadlines {
    idle: Duration::from_secs(60),
    overall: Duration::from_secs(15 * 60),
};

impl Default for Deadlines {
    fn default() -> Self {
        DEADLINES
    }
}

/// A snapshot as a backend streams it: chunks until `None`.
#[async_trait]
pub trait Chunks: Send {
    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>>;
}

/// Write the stream `open` yields into `dir` under the given deadlines, and
/// return the finished file.
///
/// `open` is awaited under the idle deadline, like every chunk. Dropping the
/// returned future at any point, or failing at any point, leaves no partial
/// file behind; only a complete, synced snapshot is ever renamed into place.
pub async fn write_snapshot<C, O>(dir: &Path, open: O, deadlines: Deadlines) -> Result<PathBuf>
where
    C: Chunks,
    O: Future<Output = Result<C>> + Send,
{
    match tokio::time::timeout(deadlines.overall, write_within(dir, open, deadlines.idle)).await {
        Ok(written) => written,
        Err(_) => Err(StoreError::Backend(format!(
            "the snapshot did not finish within {} s, so it was abandoned",
            deadlines.overall.as_secs()
        ))),
    }
}

async fn write_within<C, O>(dir: &Path, open: O, idle: Duration) -> Result<PathBuf>
where
    C: Chunks,
    O: Future<Output = Result<C>> + Send,
{
    use std::os::unix::fs::PermissionsExt;

    use tokio::io::AsyncWriteExt;

    tokio::fs::create_dir_all(dir)
        .await
        .map_err(|e| StoreError::Backend(format!("creating {}: {e}", dir.display())))?;
    tokio::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
        .await
        .map_err(|e| StoreError::Backend(e.to_string()))?;
    // Named by the moment, so a listing is a history and pruning is a sort.
    let at = velstra_cloud_model::meta::Timestamp::now().0;
    let final_path = dir.join(format!("etcd-{at:013}{SNAPSHOT_SUFFIX}"));
    let partial_path = dir.join(format!("etcd-{at:013}{PARTIAL_SUFFIX}"));

    let mut chunks = within(idle, "to start sending the snapshot", open).await?;
    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&partial_path)
        .await
        .map_err(|e| StoreError::Backend(format!("creating {}: {e}", partial_path.display())))?;
    // Armed only once the file is ours: `create_new` refused anything that was
    // already there, so the guard can never remove somebody else's file.
    let partial = Partial::new(partial_path);

    while let Some(chunk) = within(
        idle,
        "for the next part of the snapshot",
        chunks.next_chunk(),
    )
    .await?
    {
        file.write_all(&chunk)
            .await
            .map_err(|e| StoreError::Backend(format!("writing the snapshot: {e}")))?;
    }
    // Flushed before the rename: a snapshot that exists but is missing its
    // tail is worse than one that plainly never finished.
    file.sync_all()
        .await
        .map_err(|e| StoreError::Backend(format!("syncing the snapshot: {e}")))?;
    drop(file);
    tokio::fs::rename(partial.path(), &final_path)
        .await
        .map_err(|e| StoreError::Backend(format!("finishing the snapshot: {e}")))?;
    partial.keep();
    Ok(final_path)
}

/// Await `step`, failing if it makes no progress within `idle`.
async fn within<T>(idle: Duration, what: &str, step: impl Future<Output = Result<T>>) -> Result<T> {
    match tokio::time::timeout(idle, step).await {
        Ok(answer) => answer,
        Err(_) => Err(StoreError::Backend(format!(
            "the store sent nothing for {} s while waiting {what}, so the snapshot was abandoned",
            idle.as_secs()
        ))),
    }
}

/// A partial snapshot file, removed when dropped unless it was finished.
///
/// A drop guard rather than cleanup on each error path, because the path that
/// matters most has no error to hook: a deadline or a cancelled task drops
/// the writing future mid-await, and only `Drop` runs then.
struct Partial {
    path: Option<PathBuf>,
}

impl Partial {
    fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    fn path(&self) -> &Path {
        self.path
            .as_deref()
            .expect("a partial is only kept by consuming it")
    }

    /// The file was renamed into place; there is nothing left to remove.
    fn keep(mut self) {
        self.path = None;
    }
}

impl Drop for Partial {
    fn drop(&mut self) {
        let Some(path) = self.path.take() else {
            return;
        };
        // Synchronous on purpose: `Drop` cannot await, and an unlink is one
        // short syscall. On Linux it is also safe while a write to the file
        // is still in flight on a blocking thread — that write lands in an
        // inode nobody can reach and is freed with it.
        match std::fs::remove_file(&path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                tracing::warn!(partial = %path.display(), error = %e, "an unfinished snapshot would not go");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    use super::*;

    /// A stream that serves `chunks`, then does `then`.
    struct Fake {
        chunks: std::vec::IntoIter<Vec<u8>>,
        then: Then,
        served: Arc<AtomicUsize>,
    }

    #[derive(Clone, Copy)]
    enum Then {
        /// End cleanly: a whole snapshot.
        End,
        /// Fail, as a broken connection does.
        Fail,
        /// Never answer again, as a stream on a live but stuck connection does.
        Stall,
        /// Keep sending a byte, each well inside `idle`, for ever.
        Trickle,
    }

    impl Fake {
        fn new(chunks: Vec<Vec<u8>>, then: Then) -> (Self, Arc<AtomicUsize>) {
            let served = Arc::new(AtomicUsize::new(0));
            (
                Self {
                    chunks: chunks.into_iter(),
                    then,
                    served: served.clone(),
                },
                served,
            )
        }
    }

    #[async_trait]
    impl Chunks for Fake {
        async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>> {
            if let Some(chunk) = self.chunks.next() {
                self.served.fetch_add(1, Ordering::SeqCst);
                return Ok(Some(chunk));
            }
            match self.then {
                Then::End => Ok(None),
                Then::Fail => Err(StoreError::Backend("the connection broke".into())),
                Then::Stall => std::future::pending().await,
                Then::Trickle => {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    self.served.fetch_add(1, Ordering::SeqCst);
                    Ok(Some(vec![0]))
                }
            }
        }
    }

    const SHORT: Deadlines = Deadlines {
        idle: Duration::from_millis(200),
        overall: Duration::from_secs(5),
    };

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "velstra-snapshot-{name}-{}-{}",
            std::process::id(),
            velstra_cloud_model::meta::Timestamp::now().0
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    fn names_in(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .map(|entries| {
                entries
                    .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default();
        names.sort();
        names
    }

    #[tokio::test]
    async fn a_whole_stream_becomes_one_snapshot_and_no_partial() {
        let dir = scratch("whole");
        let (fake, _) = Fake::new(vec![b"abc".to_vec(), b"def".to_vec()], Then::End);
        let wrote = write_snapshot(&dir, async { Ok::<_, StoreError>(fake) }, SHORT)
            .await
            .expect("a whole stream is a snapshot");
        assert_eq!(std::fs::read(&wrote).unwrap(), b"abcdef");
        let names = names_in(&dir);
        assert_eq!(names.len(), 1, "{names:?}");
        assert!(names[0].ends_with(SNAPSHOT_SUFFIX), "{names:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The stall the issue is about: one chunk, then silence on a connection
    /// that is still open. The write fails within `idle`, not never.
    #[tokio::test]
    async fn a_stream_that_stalls_after_a_chunk_fails_within_the_idle_deadline() {
        let dir = scratch("stall");
        let (fake, served) = Fake::new(vec![vec![7; 4096]], Then::Stall);
        let started = std::time::Instant::now();
        let failed = tokio::time::timeout(
            Duration::from_secs(3),
            write_snapshot(&dir, async { Ok::<_, StoreError>(fake) }, SHORT),
        )
        .await
        .expect("a stalled snapshot was waited on past its idle deadline");
        let why = failed
            .expect_err("a stalled stream is not a snapshot")
            .to_string();
        assert!(why.contains("sent nothing"), "{why}");
        assert!(
            started.elapsed() < SHORT.overall,
            "the idle deadline did not fire"
        );
        assert_eq!(
            served.load(Ordering::SeqCst),
            1,
            "the first chunk was never read"
        );
        assert!(
            names_in(&dir).is_empty(),
            "left behind: {:?}",
            names_in(&dir)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A stream that never opens is bounded the same way.
    #[tokio::test]
    async fn a_stream_that_never_opens_fails_within_the_idle_deadline() {
        let dir = scratch("never");
        let failed = tokio::time::timeout(
            Duration::from_secs(3),
            write_snapshot(&dir, std::future::pending::<Result<Fake>>(), SHORT),
        )
        .await
        .expect("a snapshot that never started was waited on for ever");
        assert!(failed.is_err());
        assert!(
            names_in(&dir).is_empty(),
            "left behind: {:?}",
            names_in(&dir)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Progress that never ends is caught by the overall deadline, which the
    /// idle one alone would never fire for.
    #[tokio::test]
    async fn a_stream_that_trickles_for_ever_fails_at_the_overall_deadline() {
        let dir = scratch("trickle");
        let deadlines = Deadlines {
            idle: Duration::from_millis(500),
            overall: Duration::from_millis(400),
        };
        let (fake, served) = Fake::new(Vec::new(), Then::Trickle);
        let failed = tokio::time::timeout(
            Duration::from_secs(3),
            write_snapshot(&dir, async { Ok::<_, StoreError>(fake) }, deadlines),
        )
        .await
        .expect("a trickling snapshot outlived its overall deadline");
        let why = failed
            .expect_err("an endless stream is not a snapshot")
            .to_string();
        assert!(why.contains("did not finish"), "{why}");
        assert!(
            served.load(Ordering::SeqCst) > 1,
            "the stream never trickled"
        );
        assert!(
            names_in(&dir).is_empty(),
            "left behind: {:?}",
            names_in(&dir)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The accumulation #98 describes: a large first chunk is written, then
    /// the stream fails. Repeated past the API's retention count (24), not
    /// one partial may remain.
    #[tokio::test]
    async fn failed_snapshots_leave_no_partials_however_often_they_fail() {
        let dir = scratch("fail");
        for attempt in 0..30 {
            let (fake, served) = Fake::new(vec![vec![1; 1 << 20]], Then::Fail);
            let failed = write_snapshot(&dir, async { Ok::<_, StoreError>(fake) }, SHORT).await;
            assert!(failed.is_err(), "attempt {attempt} did not fail");
            assert_eq!(served.load(Ordering::SeqCst), 1, "attempt {attempt}");
        }
        assert!(
            names_in(&dir).is_empty(),
            "left behind: {:?}",
            names_in(&dir)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Cancellation is the path with no error to hook: the task writing the
    /// snapshot is aborted while the partial exists. The guard removes it.
    #[tokio::test]
    async fn a_cancelled_snapshot_leaves_no_partial() {
        let dir = scratch("cancel");
        let (fake, served) = Fake::new(vec![vec![2; 4096]], Then::Stall);
        let long = Deadlines {
            idle: Duration::from_secs(60),
            overall: Duration::from_secs(60),
        };
        let writer = {
            let dir = dir.clone();
            tokio::spawn(async move {
                write_snapshot(&dir, async { Ok::<_, StoreError>(fake) }, long).await
            })
        };
        // Wait until the partial exists and holds the first chunk.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while served.load(Ordering::SeqCst) == 0
            || !names_in(&dir).iter().any(|n| n.ends_with(PARTIAL_SUFFIX))
        {
            assert!(
                std::time::Instant::now() < deadline,
                "the writer never started"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        writer.abort();
        assert!(writer.await.unwrap_err().is_cancelled());
        assert!(
            names_in(&dir).is_empty(),
            "left behind: {:?}",
            names_in(&dir)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
