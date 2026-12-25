//! Whether a guest's VMM has ended, and when one that says nothing may be ended.
//!
//! A disk has one VMM at a time, so before a guest is started again, and before
//! its disk goes, the units it may run in have to be over. "Not active" is not
//! that: a unit that is still stopping is not active either, and neither is one
//! that systemd could not be asked about.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Mutex,
    time::{Duration, Instant},
};

use crate::{
    host::{HostError, Result},
    hostfs::{self, Scope},
};

/// Whether nothing runs in `unit`. An error when systemd does not say.
pub async fn is_over(scope: Scope, unit: &str) -> Result<bool> {
    match hostfs::unit_property(scope, unit, "ActiveState").await {
        Some(state) => Ok(is_over_in(&state)),
        None => Err(HostError::failed(format!(
            "systemd does not say whether {unit} is still running"
        ))),
    }
}

/// Whether nothing runs in any of these units. Not when systemd does not say.
pub async fn are_over(scope: Scope, units: &[String]) -> bool {
    for unit in units {
        if !is_over(scope, unit).await.unwrap_or(false) {
            return false;
        }
    }
    true
}

/// A unit nobody has heard of is `inactive`.
fn is_over_in(state: &str) -> bool {
    matches!(state, "inactive" | "failed")
}

/// Stop these units, and see that they are over.
pub async fn end(scope: Scope, units: &[String]) -> Result<()> {
    for unit in units {
        hostfs::stop_unit(scope, unit).await;
        if !is_over(scope, unit).await? {
            return Err(HostError::failed(format!("{unit} did not stop")));
        }
    }
    Ok(())
}

/// Questions that have to stay unanswered, however long they took. One that is
/// asked twice in an hour was not silent for an hour.
const UNANSWERED: u32 = 4;

/// The VMMs that did not show their guest when they were last asked, by socket.
///
/// A VMM that is busy, or on a machine that is, answers late. The guest in it
/// may be well, so it is ended only after it has said nothing for a while. Kept
/// in memory: an agent that starts anew waits anew.
#[derive(Default)]
pub struct Silences(Mutex<BTreeMap<PathBuf, Silence>>);

#[derive(Clone, Copy)]
struct Silence {
    since: Instant,
    last: Instant,
    unanswered: u32,
}

impl Silences {
    /// It showed its guest, or it has ended: the next one there waits anew.
    pub fn heard(&self, socket: &Path) {
        self.0.lock().unwrap().remove(socket);
    }

    /// It did not, once more. An error until that has been so for `patience`.
    pub fn missed(&self, socket: &Path, patience: Duration) -> Result<()> {
        self.missed_at(socket, patience, Instant::now())
    }

    fn missed_at(&self, socket: &Path, patience: Duration, now: Instant) -> Result<()> {
        let mut silences = self.0.lock().unwrap();
        let silence = silences
            .get(socket)
            // Long ago, and nobody asked since: that may have been another VMM.
            .filter(|silence| now - silence.last <= patience)
            .map_or(
                Silence {
                    since: now,
                    last: now,
                    unanswered: 1,
                },
                |silence| Silence {
                    last: now,
                    unanswered: silence.unanswered + 1,
                    ..*silence
                },
            );
        silences.insert(socket.to_path_buf(), silence);
        let lasted = now - silence.since;
        if lasted >= patience && silence.unanswered >= UNANSWERED {
            return Ok(());
        }
        Err(HostError::failed(format!(
            "the hypervisor runs and has shown no guest for {} s; it is ended and the guest \
             started again when that lasts for {} s",
            lasted.as_secs(),
            patience.as_secs()
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PATIENCE: Duration = Duration::from_secs(180);

    /// Asked at these seconds: whether the last one says it may be ended.
    fn is_enough(silences: &Silences, seconds: &[u64]) -> bool {
        let start = Instant::now();
        let mut last = false;
        for at in seconds {
            let now = start + Duration::from_secs(*at);
            last = silences
                .missed_at(Path::new("api.sock"), PATIENCE, now)
                .is_ok();
        }
        last
    }

    #[test]
    fn a_vmm_is_given_up_after_a_long_silence_and_several_questions() {
        for (seconds, enough) in [
            (&[0][..], false),
            (&[0, 1, 2, 3, 4, 5, 6, 7], false),
            (&[0, 60, 120, 179], false),
            (&[0, 60, 120, 180], true),
            // Too few questions, and a gap in which nobody asked.
            (&[0, 100, 200], false),
            (&[0, 1, 2, 3, 400], false),
        ] {
            assert_eq!(
                is_enough(&Silences::default(), seconds),
                enough,
                "{seconds:?}"
            );
        }
    }

    #[test]
    fn an_answer_starts_the_wait_anew() {
        let silences = Silences::default();
        assert!(is_enough(&silences, &[0, 60, 120, 180]));
        silences.heard(Path::new("api.sock"));
        assert!(!is_enough(&silences, &[0]));
    }

    #[test]
    fn the_reason_says_how_long() {
        let silences = Silences::default();
        let start = Instant::now();
        let ask = |at| {
            let now = start + Duration::from_secs(at);
            silences.missed_at(Path::new("api.sock"), PATIENCE, now)
        };
        ask(0).unwrap_err();
        let why = ask(60).unwrap_err().to_string();
        assert!(why.contains("60 s") && why.contains("180 s"), "{why}");
    }

    #[test]
    fn only_a_unit_that_has_ended_is_over() {
        for state in ["inactive", "failed"] {
            assert!(is_over_in(state), "{state}");
        }
        for state in ["active", "activating", "deactivating", "reloading", ""] {
            assert!(!is_over_in(state), "{state:?}");
        }
    }
}
