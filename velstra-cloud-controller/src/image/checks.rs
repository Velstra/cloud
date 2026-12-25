//! The images whose bytes are being read, several at once.
//!
//! That takes as long as somebody else's server takes, so it goes on beside the
//! loop, which has every other image of the cell to look at.

use std::{
    collections::BTreeMap,
    panic::AssertUnwindSafe,
    sync::{Arc, Mutex, MutexGuard, Weak},
    time::Duration,
};

use futures::FutureExt;
use tokio::{sync::mpsc, task::AbortHandle, time::Instant};
use velstra_cloud_model::{images::Digest, resources::ImageFormat};

use super::Verify;

/// How many run at once for one project, and for the images of the cell. Whoever
/// names slow servers waits for them first.
pub(super) const OF_ONE_PROJECT: usize = 2;
/// And for all of them together: each is a connection, and its bytes are hashed here.
pub(super) const IN_THE_CELL: usize = 8;

/// How long an outcome is the answer, before the bytes are read again. Less than the
/// time between two looks at everything, so each of those tries a failed one again.
pub(super) const REMEMBERED: Duration = Duration::from_secs(240);

/// What an image says about its bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Asked {
    pub url: String,
    pub digest: Digest,
    pub size_bytes: u64,
    pub format: ImageFormat,
}

type Outcome = Result<u64, String>;

/// Where the check of an image stands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Standing {
    Waiting,
    Running,
    Ended(Outcome),
}

struct Job {
    asked: Asked,
    /// Nothing for an image of the cell.
    project: String,
    /// Counts up, so the end of one is not taken for that of its successor.
    nth: u64,
    state: State,
}

enum State {
    Waiting,
    Running(AbortHandle),
    Ended(Outcome, Instant),
}

impl Job {
    fn is_running(&self) -> bool {
        matches!(self.state, State::Running(_))
    }

    fn is_forgotten(&self, now: Instant) -> bool {
        matches!(self.state, State::Ended(_, at) if now >= at + REMEMBERED)
    }

    fn standing(&self) -> Standing {
        match &self.state {
            State::Waiting => Standing::Waiting,
            State::Running(_) => Standing::Running,
            State::Ended(outcome, _) => Standing::Ended(outcome.clone()),
        }
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        if let State::Running(task) = &self.state {
            task.abort();
        }
    }
}

#[derive(Default)]
struct Jobs {
    /// By the name of the image.
    of: BTreeMap<String, Job>,
    counted: u64,
}

impl Jobs {
    /// How many run, by project.
    fn running(&self) -> BTreeMap<&str, usize> {
        let mut running = BTreeMap::new();
        for job in self.of.values().filter(|job| job.is_running()) {
            *running.entry(job.project.as_str()).or_default() += 1;
        }
        running
    }

    /// Whose turn it is: of the project with the fewest that run, the one that has
    /// waited longest. Counted once for all of them, as there may be many.
    fn next(&self) -> Option<String> {
        let running = self.running();
        if running.values().sum::<usize>() >= IN_THE_CELL {
            return None;
        }
        let of = |project: &str| running.get(project).copied().unwrap_or(0);
        let waiting = self.of.iter();
        let waiting = waiting.filter(|(_, job)| matches!(job.state, State::Waiting));
        let (_, _, name) = waiting
            .map(|(name, job)| (of(&job.project), job.nth, name))
            .filter(|(running, _, _)| *running < OF_ONE_PROJECT)
            .min()?;
        Some(name.clone())
    }
}

pub(super) struct Checks<V> {
    verifier: Arc<V>,
    jobs: Mutex<Jobs>,
    /// The images whose check stands somewhere else than when they were asked about.
    moved: mpsc::UnboundedSender<String>,
    to_look_at: tokio::sync::Mutex<mpsc::UnboundedReceiver<String>>,
}

impl<V: Verify> Checks<V> {
    pub fn new(verifier: Arc<V>) -> Arc<Self> {
        let (moved, to_look_at) = mpsc::unbounded_channel();
        Arc::new(Self {
            verifier,
            jobs: Mutex::default(),
            moved,
            to_look_at: tokio::sync::Mutex::new(to_look_at),
        })
    }

    fn jobs(&self) -> MutexGuard<'_, Jobs> {
        self.jobs.lock().expect("never poisoned")
    }

    /// The next image to ask about again.
    pub async fn moved(&self) -> String {
        match self.to_look_at.lock().await.recv().await {
            Some(name) => name,
            // Not while `self` has the other end.
            None => std::future::pending().await,
        }
    }

    /// Have the bytes of this image read, unless that is under way or was just done.
    pub fn ask(self: &Arc<Self>, name: &str, project: &str, asked: Asked) -> Standing {
        let now = Instant::now();
        let mut jobs = self.jobs();
        jobs.of.retain(|_, job| !job.is_forgotten(now));
        if let Some(job) = jobs.of.get(name).filter(|job| job.asked == asked) {
            return job.standing();
        }
        jobs.counted += 1;
        let job = Job {
            asked,
            project: project.to_string(),
            nth: jobs.counted,
            state: State::Waiting,
        };
        jobs.of.insert(name.to_string(), job);
        self.start(&mut jobs);
        jobs.of[name].standing()
    }

    /// Nobody needs this one any more.
    pub fn forget(self: &Arc<Self>, name: &str) {
        let mut jobs = self.jobs();
        if jobs.of.remove(name).is_some() {
            self.start(&mut jobs);
        }
    }

    /// Nor any of them.
    pub fn forget_all(&self) {
        self.jobs().of.clear();
    }

    /// Give every place that is free to one that waits.
    fn start(self: &Arc<Self>, jobs: &mut Jobs) {
        while let Some(name) = jobs.next() {
            let job = jobs.of.get_mut(&name).expect("it was just found");
            let (checks, verifier) = (Arc::downgrade(self), self.verifier.clone());
            let task = tokio::spawn(run(
                checks,
                verifier,
                name.clone(),
                job.nth,
                job.asked.clone(),
            ));
            job.state = State::Running(task.abort_handle());
            let _ = self.moved.send(name);
        }
    }

    fn has_ended(self: &Arc<Self>, name: String, nth: u64, outcome: Outcome) {
        let mut jobs = self.jobs();
        let Some(job) = jobs.of.get_mut(&name).filter(|job| job.nth == nth) else {
            return;
        };
        job.state = State::Ended(outcome, Instant::now());
        self.start(&mut jobs);
        let _ = self.moved.send(name);
    }
}

async fn run<V: Verify>(
    checks: Weak<Checks<V>>,
    verifier: Arc<V>,
    name: String,
    nth: u64,
    asked: Asked,
) {
    let reading = verifier.verify(&asked.url, &asked.digest, asked.size_bytes, asked.format);
    // One that ends in no way at all would keep its place for good.
    let outcome = AssertUnwindSafe(reading).catch_unwind().await;
    let outcome = outcome.unwrap_or_else(|_| Err("reading the image was broken off".into()));
    if let Some(checks) = checks.upgrade() {
        checks.has_ended(name, nth, outcome);
    }
}

#[cfg(test)]
mod tests;
