//! Asks Fabric's agent on this machine whether a port is filtered.
//!
//! The agent learns of a tap only once it exists. So a new tap is left down, and
//! is set up when the agent says that its rules are in force.
//! Its answers are described in Fabric's `docs/agent.md`.
//!
//! An agent of Fabric 0.6 cannot say that. Whoever starts the agent knows which one it
//! is, and leaves a file with the path of its socket only if it can. The file stays when
//! that agent stops and when the machine is started again, so one that is merely not
//! running is not taken for an old one.

use std::{
    io::ErrorKind,
    path::{Path, PathBuf},
    sync::Mutex,
    time::Duration,
};

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::UnixStream,
    time::{Instant, sleep, timeout},
};

use crate::host::{HostError, Result};

/// How long to wait for a port that was just made. Fabric needs about two
/// seconds; after that the passes ask again.
const FOR_A_NEW_PORT: Duration = Duration::from_secs(5);
const BETWEEN_QUESTIONS: Duration = Duration::from_millis(100);
const FOR_ONE_ANSWER: Duration = Duration::from_secs(1);
/// After an agent did not answer, or a new port was waited for in vain, no other port is
/// waited for during this time. A pass takes care of all guests of the node, one after
/// the other.
const WITHOUT_WAITING: Duration = Duration::from_secs(10);
/// An answer is one line. Whatever sends more is not the agent.
const LONGEST_ANSWER: u64 = 4096;

/// What has to be true before a port may be set up.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Wanted {
    /// Its rules are in force.
    Filtered,
    /// Its rules are in force, or nothing passes yet: enough for a guest that is
    /// still on its way here, whose port is on the node it comes from.
    FilteredOrClosed,
}

pub struct FabricAgent {
    named_in: PathBuf,
    /// Until when no port is waited for.
    impatient_until: Mutex<Option<Instant>>,
    /// Until when the agent is not asked, because it did not answer a moment ago, and
    /// what went wrong then.
    silent_until: Mutex<Option<(Instant, String)>>,
}

impl FabricAgent {
    /// The agent whose socket is named in `file`.
    pub fn named_in(file: PathBuf) -> Self {
        Self {
            named_in: file,
            impatient_until: Mutex::default(),
            silent_until: Mutex::default(),
        }
    }

    /// Where to ask, or `None` if this agent cannot say whether a port is filtered.
    /// Read anew each time: the agent may be replaced while this process runs.
    pub async fn socket(&self) -> Result<Option<PathBuf>> {
        match tokio::fs::read_to_string(&self.named_in).await {
            Ok(path) => Ok(Some(PathBuf::from(path.trim()))),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(HostError::failed(format!(
                "reading {}: {e}",
                self.named_in.display()
            ))),
        }
    }

    /// Return once `tap` may be set up, or say why it may not.
    ///
    /// One that was just made is waited for, unless that was in vain a moment ago. For
    /// any other the agent is asked once, so that a port which cannot be filtered does
    /// not hold up the rest.
    pub async fn vouches_for(&self, tap: &str, wanted: Wanted, is_new: bool) -> Result<()> {
        let started = Instant::now();
        let may_wait = is_new && !is_before(&self.impatient_until);
        loop {
            let Some(socket) = self.socket().await? else {
                return Ok(());
            };
            let (said, answers) = self.said_of(&socket, tap).await;
            if answers && may_go_up(&said, wanted) {
                return Ok(());
            }
            let said = match answers {
                true => format!("says `{said}`"),
                false => format!("does not answer at {}: {said}", socket.display()),
            };
            if !may_wait || started.elapsed() >= FOR_A_NEW_PORT {
                if may_wait {
                    set(&self.impatient_until, WITHOUT_WAITING);
                }
                return Err(HostError::Unfiltered {
                    tap: tap.to_string(),
                    why: format!(
                        "{tap} stays down until its rules are in force; Fabric's agent {said}"
                    ),
                });
            }
            sleep(BETWEEN_QUESTIONS).await;
        }
    }

    /// Its answer, or why there is none, and which of the two it is. One that takes the
    /// question and says nothing costs a whole second, so the next ports of a pass do not
    /// ask it again.
    async fn said_of(&self, socket: &Path, tap: &str) -> (String, bool) {
        let silent = self.silent_until.lock().expect("never poisoned").clone();
        if let Some((until, why)) = silent {
            // The same words, or the condition of a port would change from pass to pass.
            if Instant::now() < until {
                return (why, false);
            }
        }
        match ask(socket, tap).await {
            Ok(said) => (said, true),
            Err(e) => {
                let why = e.to_string();
                if e.kind() == ErrorKind::TimedOut {
                    let until = Instant::now() + FOR_ONE_ANSWER;
                    *self.silent_until.lock().expect("never poisoned") = Some((until, why.clone()));
                }
                (why, false)
            }
        }
    }
}

fn is_before(until: &Mutex<Option<Instant>>) -> bool {
    let until = until.lock().expect("never poisoned");
    until.is_some_and(|until| Instant::now() < until)
}

fn set(until: &Mutex<Option<Instant>>, from_now: Duration) {
    *until.lock().expect("never poisoned") = Some(Instant::now() + from_now);
}

async fn ask(socket: &Path, tap: &str) -> std::io::Result<String> {
    let question = async {
        let mut stream = UnixStream::connect(socket).await?;
        stream.write_all(format!("port {tap}\n").as_bytes()).await?;
        let mut said = String::new();
        stream
            .take(LONGEST_ANSWER)
            .read_to_string(&mut said)
            .await?;
        Ok(said.trim().to_string())
    };
    timeout(FOR_ONE_ANSWER, question).await?
}

/// Only the word before the first colon is for programs. One that is not known
/// here is not a yes.
fn may_go_up(said: &str, wanted: Wanted) -> bool {
    match said.split(':').next().unwrap_or_default().trim() {
        "filtered" => true,
        "closed" => wanted == Wanted::FilteredOrClosed,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_port_that_is_filtered_may_go_up() {
        assert!(may_go_up("filtered", Wanted::Filtered));
        assert!(may_go_up("filtered: both hooks", Wanted::Filtered));
        for said in [
            "closed",
            "waiting",
            "waiting: filtered soon",
            "down",
            "missing",
            "error: unknown request",
            "filtered-in",
            "",
        ] {
            assert!(!may_go_up(said, Wanted::Filtered), "{said:?}");
        }
    }

    #[test]
    fn a_receiver_may_also_have_a_port_through_which_nothing_passes() {
        assert!(may_go_up("closed", Wanted::FilteredOrClosed));
        assert!(may_go_up("filtered", Wanted::FilteredOrClosed));
        assert!(!may_go_up("waiting: hooks", Wanted::FilteredOrClosed));
    }

    #[tokio::test]
    async fn an_agent_that_is_not_there_vouches_for_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("socket");
        let agent = FabricAgent::named_in(file.clone());
        // One that cannot say it is not asked.
        let wanted = Wanted::Filtered;
        agent.vouches_for("vt1", wanted, true).await.unwrap();

        std::fs::write(&file, "/nowhere/query.sock\n").unwrap();
        let why = agent
            .vouches_for("vt1", Wanted::FilteredOrClosed, false)
            .await
            .unwrap_err()
            .to_string();
        assert!(why.contains("vt1 stays down"), "{why}");
        assert!(why.contains("/nowhere/query.sock"), "{why}");
    }

    /// Twenty new ports beside an agent that takes each question and says nothing: the
    /// other guests of the node are in the same pass.
    #[tokio::test]
    async fn an_agent_that_says_nothing_is_waited_for_once() {
        let dir = tempfile::tempdir().unwrap();
        let (file, socket) = (dir.path().join("socket"), dir.path().join("query.sock"));
        std::fs::write(&file, socket.to_str().unwrap()).unwrap();
        let _silent = tokio::net::UnixListener::bind(&socket).unwrap();
        let agent = FabricAgent::named_in(file);
        let began = Instant::now();
        let mut said = std::collections::BTreeSet::new();
        for port in 0..20 {
            let tap = format!("vt{port}-");
            let wanted = Wanted::Filtered;
            let refused = agent.vouches_for(&tap, wanted, true).await.unwrap_err();
            said.insert(refused.to_string().replace(&tap, "it "));
        }
        assert_eq!(said.len(), 1, "{said:?}");
        let took = began.elapsed();
        assert!(took >= FOR_A_NEW_PORT, "{took:?}");
        assert!(took < FOR_A_NEW_PORT + 3 * FOR_ONE_ANSWER, "{took:?}");
    }
}
