//! Clearing space in the background.
//!
//! A large volume on a disk without a fast way to do it takes hours, and a pool
//! has other volumes and a heartbeat in the meantime. So the pool begins it,
//! says how far it is, and goes on with the volume in a later pass.
//!
//! Nothing here outlives the agent, and nothing has to: what was being cleared
//! is still marked as unfinished in the group, and is begun again.

use std::{
    collections::BTreeMap,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicU8, Ordering},
    },
    time::Duration,
};

use tokio::{sync::Semaphore, task::JoinHandle, time::Instant};

use crate::host::{HostError, Result};

/// More of them at once take the disk away from the guests on it.
const AT_ONCE: usize = 4;
const LOOKS_EVERY: Duration = Duration::from_millis(50);

struct Job {
    /// Where in the volume it begins. What is copied into it has to reach here.
    from: u64,
    reached: Arc<AtomicU8>,
    task: JoinHandle<Result<()>>,
}

/// The volumes whose space is being cleared, or was and is not used yet.
pub(super) struct Clearing {
    jobs: Mutex<BTreeMap<String, Job>>,
    turns: Arc<Semaphore>,
}

#[derive(Debug)]
pub(super) enum State {
    /// Nobody has begun, or it is about a volume that needs none.
    Nothing,
    Running,
    /// And from which byte on.
    Ended(Result<u64>),
}

impl Default for Clearing {
    fn default() -> Self {
        Self {
            jobs: Mutex::default(),
            turns: Arc::new(Semaphore::new(AT_ONCE)),
        }
    }
}

impl Clearing {
    fn jobs(&self) -> MutexGuard<'_, BTreeMap<String, Job>> {
        self.jobs.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Begin `work` for `volume`. It tells the function it is given how far it
    /// is, in percent.
    pub fn begin<W>(
        &self,
        volume: &str,
        from: u64,
        work: impl FnOnce(Box<dyn Fn(u8) + Send + Sync>) -> W,
    ) where
        W: Future<Output = Result<()>> + Send + 'static,
    {
        let reached = Arc::new(AtomicU8::new(0));
        let told = reached.clone();
        let work = work(Box::new(move |percent| {
            told.store(percent, Ordering::Relaxed);
        }));
        let turns = self.turns.clone();
        let task = tokio::spawn(async move {
            let _turn = turns
                .acquire()
                .await
                .map_err(|e| HostError::failed(e.to_string()))?;
            work.await
        });
        let job = Job {
            from,
            reached,
            task,
        };
        if let Some(earlier) = self.jobs().insert(volume.to_string(), job) {
            earlier.task.abort();
        }
    }

    pub fn has(&self, volume: &str) -> bool {
        self.jobs().contains_key(volume)
    }

    /// How it stands, after waiting for its end for as long as `patience`.
    ///
    /// The end is told once. Whoever is told goes on with the volume.
    pub async fn state(&self, volume: &str, patience: Duration) -> State {
        let deadline = Instant::now() + patience;
        loop {
            match self.jobs().get(volume) {
                None => return State::Nothing,
                Some(job) if job.task.is_finished() => break,
                Some(_) => {}
            }
            if Instant::now() >= deadline {
                return State::Running;
            }
            tokio::time::sleep(LOOKS_EVERY).await;
        }
        let Some(job) = self.jobs().remove(volume) else {
            return State::Nothing;
        };
        State::Ended(match job.task.await {
            Ok(done) => done.map(|()| job.from),
            Err(e) => Err(HostError::failed(format!("clearing it ended early: {e}"))),
        })
    }

    /// How far each one is that has not ended.
    pub fn reached(&self) -> BTreeMap<String, u8> {
        self.jobs()
            .iter()
            .filter(|(_, job)| !job.task.is_finished())
            .map(|(volume, job)| (volume.clone(), job.reached.load(Ordering::Relaxed)))
            .collect()
    }

    /// End it, and forget what was reached.
    pub async fn stop(&self, volume: &str) {
        let job = self.jobs().remove(volume);
        if let Some(job) = job {
            job.task.abort();
            let _ = job.task.await;
        }
    }
}

#[cfg(test)]
mod tests {
    use tokio::sync::oneshot;

    use super::*;

    const DATA: &str = "projects/p1/volumes/data";
    const SHORT: Duration = Duration::from_millis(10);
    const LONG: Duration = Duration::from_secs(30);

    #[tokio::test]
    async fn it_goes_on_while_nobody_waits_and_its_end_is_told_once() {
        let clearing = Clearing::default();
        assert!(matches!(clearing.state(DATA, LONG).await, State::Nothing));
        let (end, ends) = oneshot::channel::<()>();
        clearing.begin(DATA, 7, |reached| async move {
            reached(40);
            let _ = ends.await;
            Ok(())
        });
        assert!(matches!(clearing.state(DATA, SHORT).await, State::Running));
        assert_eq!(clearing.reached()[DATA], 40);
        assert!(clearing.has(DATA));

        end.send(()).unwrap();
        assert!(matches!(
            clearing.state(DATA, LONG).await,
            State::Ended(Ok(7))
        ));
        assert!(clearing.reached().is_empty());
        assert!(matches!(clearing.state(DATA, SHORT).await, State::Nothing));
    }

    #[tokio::test]
    async fn one_that_fails_says_why() {
        let clearing = Clearing::default();
        clearing.begin(DATA, 0, |_| async {
            Err(HostError::failed("the disk is gone"))
        });
        let State::Ended(Err(why)) = clearing.state(DATA, LONG).await else {
            panic!("it did not end");
        };
        assert!(why.to_string().contains("the disk is gone"));
    }

    #[tokio::test]
    async fn one_that_is_stopped_is_over() {
        let clearing = Clearing::default();
        let (alive, is_over) = oneshot::channel::<()>();
        clearing.begin(DATA, 0, |_| async move {
            let _alive = alive;
            std::future::pending().await
        });
        assert!(matches!(clearing.state(DATA, SHORT).await, State::Running));
        clearing.stop(DATA).await;
        assert!(!clearing.has(DATA));
        is_over.await.expect_err("it still runs");
    }

    #[tokio::test]
    async fn only_a_few_run_at_once() {
        let clearing = Clearing::default();
        let begun = Arc::new(AtomicU8::new(0));
        for nth in 0..AT_ONCE + 2 {
            let begun = begun.clone();
            clearing.begin(&format!("{DATA}{nth}"), 0, |_| async move {
                begun.fetch_add(1, Ordering::Relaxed);
                std::future::pending().await
            });
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(usize::from(begun.load(Ordering::Relaxed)), AT_ONCE);
        clearing.stop(&format!("{DATA}0")).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(usize::from(begun.load(Ordering::Relaxed)), AT_ONCE + 1);
    }
}
