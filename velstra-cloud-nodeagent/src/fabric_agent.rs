//! Asks Fabric's agent on this machine whether a port is filtered.
//!
//! The agent learns of a tap only once it exists. So a new tap is left down, and
//! is set up when the agent says that its rules are in force.
//! Its answers are described in Fabric's `docs/agent.md`.
//!
//! An agent of Fabric 0.6 cannot say that. Whoever starts the agent knows which one it
//! is, and leaves a file with the path of its socket only if it can. An agent that is
//! merely not running is not taken for an old one.

use std::{
    io::ErrorKind,
    path::{Path, PathBuf},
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
}

impl FabricAgent {
    /// The agent whose socket is named in `file`.
    pub fn named_in(file: PathBuf) -> Self {
        Self { named_in: file }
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
    /// One that was just made is waited for. For any other the agent is asked
    /// once, so that a port which cannot be filtered does not hold up the rest.
    pub async fn vouches_for(&self, tap: &str, wanted: Wanted, is_new: bool) -> Result<()> {
        let started = Instant::now();
        loop {
            let Some(socket) = self.socket().await? else {
                return Ok(());
            };
            let said = match ask(&socket, tap).await {
                Ok(said) if may_go_up(&said, wanted) => return Ok(()),
                Ok(said) => format!("says `{said}`"),
                Err(e) => format!("does not answer at {}: {e}", socket.display()),
            };
            if !is_new || started.elapsed() >= FOR_A_NEW_PORT {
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
}
