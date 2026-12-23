//! Keeping the guests of this node away from the node itself, and from the
//! networks only the node is meant to be on. See [`crate::hostguard`].

use std::{
    net::SocketAddr,
    sync::Mutex,
    time::{Duration, Instant},
};

use super::Agent;
use crate::hostguard::{Around, HostGuard};

/// How long the list of the cell's machines is good for. It is asked for by every
/// node, and a cell gets a new machine rarely.
const PEERS_KEPT: Duration = Duration::from_secs(300);

/// What this node was told to keep its guests from, and how far that has come.
pub(super) struct Guarding {
    guard: HostGuard,
    seen: Mutex<Seen>,
}

#[derive(Clone)]
struct Seen {
    around: Around,
    /// Where the other machines of the cell answer, and when that was read.
    peers: Vec<String>,
    asked: Option<Instant>,
    /// Whether the table is in force, or why not.
    written: Result<(), String>,
}

impl Guarding {
    fn seen(&self) -> std::sync::MutexGuard<'_, Seen> {
        self.seen.lock().expect("never poisoned")
    }
}

impl Agent {
    /// Keep the guests of this node away from the node itself.
    pub fn guarding_its_host(mut self, guard: HostGuard) -> Self {
        self.guarding = Some(Guarding {
            guard,
            seen: Mutex::new(Seen {
                around: Around::default(),
                peers: Vec::new(),
                asked: None,
                written: Err("nothing has been written yet".to_string()),
            }),
        });
        self
    }

    /// Write that table. On every pass, because it is small, because the machine
    /// may have got another address, and because an operator's own rules may have
    /// been loaded over it. `nft` replaces it in one step.
    pub(super) async fn guard_host(&self) -> bool {
        let Some(guarding) = &self.guarding else {
            return true;
        };
        self.look_for_peers(guarding).await;
        let before = guarding.seen().clone();
        let written = match self.write_guard(&guarding.guard, &before).await {
            Ok(around) => {
                if around != before.around {
                    let (open, closed) = guarding.guard.said(&around);
                    tracing::info!(%open, %closed, "where the guests of this node are forwarded, apart from what lies beyond");
                }
                guarding.seen().around = around;
                Ok(())
            }
            Err(why) => {
                tracing::error!(%why, "could not keep this node's guests away from the node itself");
                Err(why)
            }
        };
        let fine = written.is_ok();
        guarding.seen().written = written;
        fine
    }

    async fn write_guard(&self, guard: &HostGuard, before: &Seen) -> Result<Around, String> {
        guard.check()?;
        let around = guard.look_around(&before.peers, &before.around).await?;
        let ruleset = guard.ruleset(&around, &self.listening_on());
        crate::localnet::load(&ruleset)
            .await
            .map_err(|e| e.to_string())?;
        Ok(around)
    }

    /// Ask who else is in the cell, unless that was asked a moment ago. A read
    /// that fails leaves what was known and is made again with the next pass.
    async fn look_for_peers(&self, guarding: &Guarding) {
        let asked = guarding.seen().asked;
        if asked.is_some_and(|at| at.elapsed() < PEERS_KEPT) {
            return;
        }
        let nodes = match self.cell.nodes().await {
            Ok(nodes) => nodes,
            Err(error) => {
                tracing::warn!(%error, "could not read the nodes of the cell; guests are kept from the ones known before");
                return;
            }
        };
        let answering = nodes
            .items
            .iter()
            .map(|node| node.status.console_endpoint.clone())
            .filter(|endpoint| !endpoint.is_empty());
        let mut peers: Vec<String> = answering.collect();
        let mut seen = guarding.seen();
        // One that cannot be read is still a machine of the cell.
        if !nodes.unreadable.is_empty() {
            peers.extend(seen.peers.iter().cloned());
        }
        peers.sort();
        peers.dedup();
        seen.peers = peers;
        seen.asked = Some(Instant::now());
    }

    /// The addresses and ports the balancer of this node listens on.
    pub(super) fn listening_on(&self) -> Vec<SocketAddr> {
        let held = self.balancing.lock().expect("the map is never poisoned");
        held.keys().copied().collect()
    }

    /// Whether that table is in force, or why no guest may start.
    pub(super) fn host_is_guarded(&self) -> Result<(), String> {
        let Some(guarding) = &self.guarding else {
            return Ok(());
        };
        let written = guarding.seen().written.clone();
        written.map_err(|why| format!("this node is not guarded against its guests: {why}"))
    }
}
