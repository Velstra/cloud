//! The images that are on their way here.
//!
//! A pass asks for an image and goes on. The download runs beside it, for as long as
//! the server takes and the image may, and the pass that asks after its end finds the
//! image or hears why there is none.

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};

use tokio::{sync::Notify, task::JoinHandle, time::Instant};
use velstra_cloud_model::meta::ResourceName;

use super::Download;
use crate::host::{HostError, Result};

/// How many run at once for one project, and for the images of the cell. Whoever
/// names slow servers waits for them, and nobody else does.
const AT_ONCE: usize = 2;

/// After how long an image that nobody asks for any more makes room for another.
const UNASKED: Duration = Duration::from_secs(600);

/// How long an attempt that failed is left alone, doubled with each until the last.
pub(super) const FIRST_PAUSE: Duration = Duration::from_secs(30);
const LONGEST_PAUSE: Duration = Duration::from_secs(300);

/// How long a failure is remembered that nobody asks about.
const REMEMBERED: Duration = Duration::from_secs(3600);

/// The bytes, where they come from and how many they are. Two images may have the same
/// bytes from two servers, and the one that answers serves both.
type Key = (String, String, u64);

#[derive(Debug, Default)]
pub(super) struct Downloads {
    jobs: Mutex<BTreeMap<Key, Job>>,
    ended: Notify,
}

#[derive(Debug)]
struct Job {
    /// The project whose image it is, or nothing for one of the cell.
    project: String,
    asked: Instant,
    /// How many attempts have failed, one after the other.
    failed: u32,
    state: State,
}

#[derive(Debug)]
enum State {
    Running(JoinHandle<()>),
    /// Without the name of the image: another record of these bytes may ask.
    Failed {
        why: String,
        until: Instant,
    },
}

impl Job {
    fn is_running(&self) -> bool {
        matches!(self.state, State::Running(_))
    }

    fn stop(&self) {
        if let State::Running(task) = &self.state {
            task.abort();
        }
    }
}

impl Drop for Downloads {
    fn drop(&mut self) {
        self.jobs().values().for_each(Job::stop);
    }
}

impl Downloads {
    fn jobs(&self) -> MutexGuard<'_, BTreeMap<Key, Job>> {
        self.jobs.lock().expect("never poisoned")
    }

    pub async fn ended(&self) {
        self.ended.notified().await;
    }

    /// Have this image fetched. What comes back is where that stands.
    pub fn ask(self: &Arc<Self>, download: Download) -> Result<()> {
        let now = Instant::now();
        let key = (
            download.name.clone(),
            download.url.clone(),
            download.size_bytes,
        );
        let mut jobs = self.jobs();
        jobs.retain(|_, job| job.is_running() || now < job.asked + REMEMBERED);

        let mut failed = 0;
        if let Some(job) = jobs.get_mut(&key) {
            job.asked = now;
            match &job.state {
                // It takes itself out of the list, unless it was ended from outside.
                State::Running(task) if !task.is_finished() => {
                    return Err(on_its_way(&download.image));
                }
                State::Failed { why, until } if now < *until => {
                    return Err(HostError::failed(format!("{}: {why}", download.image)));
                }
                _ => failed = job.failed,
            }
        }
        let project = project_of(&download.image);
        if !has_a_place(&mut jobs, &project, now) {
            return Err(HostError::Waiting(format!(
                "{} is fetched to this machine after others of the same project",
                download.image
            )));
        }
        let waits = on_its_way(&download.image);
        let task = tokio::spawn(run(Arc::downgrade(self), key.clone(), download));
        let job = Job {
            project,
            asked: now,
            failed,
            state: State::Running(task),
        };
        jobs.insert(key, job);
        Err(waits)
    }

    fn has_ended(&self, key: &Key, done: Result<()>) {
        let mut jobs = self.jobs();
        match done {
            Ok(()) => {
                jobs.remove(key);
            }
            Err(error) => {
                if let Some(job) = jobs.get_mut(key) {
                    let pause = pause_after(job.failed);
                    job.failed += 1;
                    job.state = State::Failed {
                        why: error.to_string(),
                        until: Instant::now() + pause,
                    };
                }
            }
        }
        drop(jobs);
        self.ended.notify_one();
    }
}

async fn run(downloads: std::sync::Weak<Downloads>, key: Key, download: Download) {
    let done = download.run().await;
    if let Err(why) = &done {
        tracing::warn!(image = download.image, %why, "an image did not arrive");
    }
    if let Some(downloads) = downloads.upgrade() {
        downloads.has_ended(&key, done);
    }
}

fn on_its_way(image: &str) -> HostError {
    HostError::Waiting(format!("{image} is being fetched to this machine"))
}

fn project_of(image: &str) -> String {
    let name = ResourceName::parse(image);
    let project = name.ok().and_then(|name| name.parent());
    project.map_or_else(String::new, |project| project.to_string())
}

/// Whether one more may run for this project. One that nobody waits for any more
/// gives its place up.
fn has_a_place(jobs: &mut BTreeMap<Key, Job>, project: &str, now: Instant) -> bool {
    let running = |job: &Job| job.is_running() && job.project == project;
    if jobs.values().filter(|job| running(job)).count() < AT_ONCE {
        return true;
    }
    let mut unasked = jobs.iter().filter(|(_, job)| running(job));
    let unasked = unasked.find(|(_, job)| now >= job.asked + UNASKED);
    let Some(key) = unasked.map(|(key, _)| key.clone()) else {
        return false;
    };
    if let Some(job) = jobs.remove(&key) {
        job.stop();
    }
    true
}

fn pause_after(failed: u32) -> Duration {
    let doubled = FIRST_PAUSE.saturating_mul(1 << failed.min(8));
    doubled.min(LONGEST_PAUSE)
}
