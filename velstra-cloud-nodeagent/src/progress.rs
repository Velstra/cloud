//! Whether the pass that is under way gets any further.
//!
//! A node goes on being heard while a pass takes long, or its guests would be
//! ended for the copy of an image. So being heard does not say that anything is
//! done here, and that is what this is for. Every step of a pass counts, and
//! within a long one everything that is written. Passes that all give up at the
//! same place get no further either, however quickly each of them is over. Nothing
//! is broken off for it: see [`crate::Agent`] for what is said instead.

use std::{
    future::Future,
    path::Path,
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use crate::{clock::Moment, file_calls::on_file_within, hostfs::LOOK_TAKES};

/// How often a file that is being written is looked at.
const LOOKED_AT_EVERY: Duration = Duration::from_secs(5);

#[derive(Clone, Debug, Default)]
pub struct Progress(Arc<Mutex<State>>);

#[derive(Debug, Default)]
struct State {
    /// Of the pass that is under way.
    now: Option<Last>,
    /// What the passes give up at, since the first of them that did.
    gives_up: Option<Last>,
}

#[derive(Clone, Debug)]
struct Last {
    at: Moment,
    doing: String,
}

tokio::task_local! {
    static CURRENT: Progress;
}

impl Progress {
    /// Do `work`, whose steps are noted here.
    pub async fn during<T>(&self, work: impl Future<Output = T>) -> T {
        let _over = Over(self);
        self.note(Some("reading this machine"));
        CURRENT.scope(self.clone(), work).await
    }

    /// What the work has been doing for this long without getting further, or
    /// what every pass has given up at for as long.
    pub fn stuck_at(&self, longest: Duration) -> Option<String> {
        let state = self.lock();
        let mut both = [&state.gives_up, &state.now].into_iter().flatten();
        let quiet = |last: &Last| Duration::from_millis(Moment::now().since(last.at));
        let last = both.find(|last| quiet(last) >= longest)?;
        Some(last.doing.clone())
    }

    /// For tests, like the one of the agent.
    pub(crate) fn pretend_time_passed(&self, by: u64) {
        let mut state = self.lock();
        let State { now, gives_up } = &mut *state;
        for last in [now, gives_up].into_iter().flatten() {
            last.at = last.at.earlier_by(by);
        }
    }

    fn note(&self, doing: Option<&str>) {
        let last = &mut self.lock().now;
        let doing = doing
            .map(str::to_string)
            .or_else(|| last.take().map(|last| last.doing));
        *last = Some(Last {
            at: Moment::now(),
            doing: doing.unwrap_or_default(),
        });
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Also when the work is dropped half way.
struct Over<'a>(&'a Progress);

impl Drop for Over<'_> {
    fn drop(&mut self) {
        self.0.lock().now = None;
    }
}

/// The next step of the pass begins: `doing`, as somebody reads it who wonders
/// what it is stuck at.
pub fn step(doing: &str) {
    let _ = CURRENT.try_with(|current| current.note(Some(doing)));
}

/// This pass ends here, because of `why`. The next one begins from the start, and
/// may come no further.
pub fn gave_up(why: String) {
    let _ = CURRENT.try_with(|current| {
        let gives_up = &mut current.lock().gives_up;
        let at = gives_up.as_ref().map_or_else(Moment::now, |first| first.at);
        *gives_up = Some(Last { at, doing: why });
    });
}

/// This pass has come past everything that is given up at.
pub fn goes_on() {
    let _ = CURRENT.try_with(|current| current.lock().gives_up = None);
}

/// The step has got further.
pub fn made() {
    let _ = CURRENT.try_with(|current| current.note(None));
}

/// Do `work`, which writes to the file at `path` and does not say how far it is.
/// It gets further for as long as the file changes.
pub async fn while_written<T>(path: &Path, work: impl Future<Output = T>) -> T {
    looked_at_every(LOOKED_AT_EVERY, path, work).await
}

async fn looked_at_every<T>(every: Duration, path: &Path, work: impl Future<Output = T>) -> T {
    let mut work = std::pin::pin!(work);
    let mut before = None;
    loop {
        tokio::select! {
            done = &mut work => return done,
            _ = tokio::time::sleep(every) => {}
        }
        let now = tokio::select! {
            done = &mut work => return done,
            now = on_file_within(path, LOOK_TAKES, written) => now.ok(),
        };
        if now.is_some() && now != before {
            made();
            before = now;
        }
    }
}

/// How long it is, how much of it there is, and when it was last written to.
fn written(path: &Path) -> crate::host::Result<(u64, u64, i64, i64)> {
    use std::os::unix::fs::MetadataExt;
    let found = std::fs::metadata(path)?;
    let (at, ns) = (found.mtime(), found.mtime_nsec());
    Ok((found.len(), found.blocks(), at, ns))
}

#[cfg(test)]
mod tests {
    use super::*;

    const EVERY: Duration = Duration::from_millis(20);
    const LONGEST: Duration = Duration::from_millis(200);

    #[tokio::test]
    async fn work_is_stuck_at_the_step_that_does_not_end() {
        let progress = Progress::default();
        assert_eq!(progress.stuck_at(Duration::ZERO), None);
        progress
            .during(async {
                step("one");
                for _ in 0..6 {
                    tokio::time::sleep(LONGEST / 4).await;
                    made();
                }
                assert_eq!(progress.stuck_at(LONGEST), None);
                tokio::time::sleep(LONGEST).await;
                assert_eq!(progress.stuck_at(LONGEST).as_deref(), Some("one"));
                step("two");
                assert_eq!(progress.stuck_at(LONGEST), None);
            })
            .await;
        tokio::time::sleep(LONGEST).await;
        assert_eq!(progress.stuck_at(LONGEST), None, "nothing is under way");
    }

    /// Slow is not stuck, however long it takes.
    #[tokio::test]
    async fn a_file_that_grows_is_progress_and_one_that_does_not_is_none() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("copy");
        let progress = Progress::default();
        let noted = || progress.lock().now.clone().unwrap().at;
        progress
            .during(async {
                step("copying");
                let begun = noted();
                let work = async {
                    std::fs::write(&path, b"a").unwrap();
                    tokio::time::sleep(EVERY * 5).await;
                    let written = noted();
                    assert!(written > begun);
                    tokio::time::sleep(EVERY * 5).await;
                    assert_eq!(noted(), written);
                    std::fs::write(&path, b"ab").unwrap();
                    tokio::time::sleep(EVERY * 5).await;
                    assert!(noted() > written);
                };
                looked_at_every(EVERY, &path, work).await;
            })
            .await;
    }
}
