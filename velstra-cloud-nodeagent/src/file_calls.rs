//! Calls on files that may be on storage somebody else runs.
//!
//! A read on an NFS share whose server went away does not fail, it waits. On a
//! worker thread it takes the agent's other work with it, so these go to the
//! blocking pool and are given up on after a while.

use std::{
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use crate::host::{HostError, Result};

/// How long opening a file, reading its start or asking for its size may take.
pub const ANSWERS_WITHIN: Duration = Duration::from_secs(60);

/// The calls that were given up on and have not come back.
///
/// Each holds a thread of the blocking pool, which nothing can take back. So a
/// file with one is not asked again, or a pass every thirty seconds would use
/// the pool up.
static WAITING: Mutex<Vec<(PathBuf, Arc<AtomicBool>)>> = Mutex::new(Vec::new());

/// Run `call` on `path`, off the worker threads and not for ever.
pub async fn on_file<T, F>(path: &Path, call: F) -> Result<T>
where
    T: Send + 'static,
    F: FnOnce(&Path) -> Result<T> + Send + 'static,
{
    on_file_within(path, ANSWERS_WITHIN, call).await
}

/// The same with its own patience, for a call that writes.
pub async fn on_file_within<T, F>(path: &Path, patience: Duration, call: F) -> Result<T>
where
    T: Send + 'static,
    F: FnOnce(&Path) -> Result<T> + Send + 'static,
{
    if still_waiting(path) {
        return Err(HostError::NoAnswer(format!(
            "{} has not answered an earlier call; the storage it is on may be hanging",
            path.display()
        )));
    }
    let back = Arc::new(AtomicBool::new(false));
    let task = tokio::task::spawn_blocking({
        let (path, back) = (path.to_path_buf(), back.clone());
        move || {
            let answer = call(&path);
            back.store(true, Ordering::Release);
            answer
        }
    });
    match tokio::time::timeout(patience, task).await {
        Ok(answer) => answer.map_err(|e| HostError::failed(format!("{}: {e}", path.display())))?,
        Err(_) => {
            waiting().push((path.to_path_buf(), back));
            Err(HostError::NoAnswer(format!(
                "{} did not answer within {} s; the storage it is on may be hanging",
                path.display(),
                patience.as_secs()
            )))
        }
    }
}

fn waiting() -> std::sync::MutexGuard<'static, Vec<(PathBuf, Arc<AtomicBool>)>> {
    WAITING.lock().unwrap_or_else(PoisonError::into_inner)
}

fn still_waiting(path: &Path) -> bool {
    let mut waiting = waiting();
    waiting.retain(|(_, back)| !back.load(Ordering::Acquire));
    waiting.iter().any(|(theirs, _)| theirs == path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_file_that_does_not_answer_is_given_up_on_and_not_asked_again() {
        let path = Path::new("/nowhere/hanging");
        let (answer, wait) = std::sync::mpsc::channel::<()>();
        let why = on_file_within(path, Duration::from_millis(50), move |_| {
            let _ = wait.recv();
            Ok(())
        })
        .await
        .unwrap_err()
        .to_string();
        assert!(why.contains("did not answer"), "{why}");

        let why = on_file(path, |_| Ok(())).await.unwrap_err().to_string();
        assert!(why.contains("an earlier call"), "{why}");
        // Another file is another matter.
        on_file(Path::new("/nowhere/else"), |_| Ok(()))
            .await
            .unwrap();

        // And once it comes back it is a file like any other.
        answer.send(()).unwrap();
        for _ in 0..100 {
            if on_file(path, |_| Ok(())).await.is_ok() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the file is never asked again");
    }
}
