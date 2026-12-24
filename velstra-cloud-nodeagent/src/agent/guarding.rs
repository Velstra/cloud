//! Keeping the guests of this node away from the node itself, and from the
//! networks only the node is meant to be on. See [`crate::hostguard`].

use std::{
    collections::BTreeMap,
    net::SocketAddr,
    sync::{Mutex, atomic::Ordering},
    time::{Duration, Instant},
};

use velstra_cloud_model::{
    filtering::{
        GUESTS_FILTERED, MODULE_MISSING, NOT_GUARDED, NOT_WRITTEN, PORTS_SHUT, SEGMENTS_HELD,
    },
    meta::{Condition, ConditionStatus, set_condition},
    resources::Node,
};

use super::Agent;
use crate::{
    hostguard::{Around, HostGuard},
    localnet::Trouble,
};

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
    /// The addresses at which the cell reaches its machines, by the name of each.
    reached: BTreeMap<String, Vec<SocketAddr>>,
    asked: Option<Instant>,
    /// Whether the table is in force, or why not. `None` until that was tried.
    written: Option<Result<(), String>>,
}

impl Guarding {
    fn seen(&self) -> std::sync::MutexGuard<'_, Seen> {
        self.seen.lock().expect("never poisoned")
    }

    /// What the names of this node's taps begin with.
    pub(super) fn taps(&self) -> &str {
        &self.guard.taps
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
                reached: BTreeMap::new(),
                asked: None,
                written: None,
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
        let around = match guarding.guard.check() {
            Ok(()) => {
                guarding
                    .guard
                    .look_around(&before.peers, &before.around)
                    .await
            }
            Err(why) => Err(why),
        };
        // Kept whether or not the table can be written: this node needs what is there.
        if let Ok(around) = &around {
            guarding.seen().around = around.clone();
        }
        let written = match self.write_guard(&guarding.guard, around).await {
            Ok(around) => {
                let is_news = around != before.around || !matches!(before.written, Some(Ok(())));
                if is_news {
                    let (open, closed) = guarding.guard.said(&around);
                    tracing::info!(%open, %closed, "where the guests of this node are forwarded, apart from what lies beyond");
                }
                Ok(())
            }
            Err(why) => {
                tracing::error!(%why, "could not keep this node's guests away from the node itself");
                Err(why)
            }
        };
        let fine = written.is_ok();
        guarding.seen().written = Some(written);
        fine
    }

    async fn write_guard(
        &self,
        guard: &HostGuard,
        around: Result<Around, String>,
    ) -> Result<Around, String> {
        let around = around?;
        let ruleset = guard.ruleset(&around, &self.listening_on());
        crate::localnet::load(&ruleset)
            .await
            .map_err(|e| e.to_string())?;
        Ok(around)
    }

    /// Where the machines of the cell are, as this node last found them.
    pub(super) fn machines_of_the_cell(&self) -> BTreeMap<String, Vec<SocketAddr>> {
        let guarding = self.guarding.as_ref();
        guarding.map_or_else(BTreeMap::new, |g| {
            let seen = g.seen();
            let mut machines = seen.reached.clone();
            machines.extend(seen.around.resolved.clone());
            machines
        })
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
        let reached = nodes.items.iter().map(|node| {
            let at = node.status.addresses().map(|at| SocketAddr::new(at, 0));
            (node.meta.name.to_string(), at.collect())
        });
        let mut seen = guarding.seen();
        let mut reached: BTreeMap<_, _> = reached.collect();
        if !nodes.unreadable.is_empty() {
            let before = seen.reached.clone().into_iter();
            reached.extend(
                before.filter(|(node, _)| nodes.unreadable.iter().any(|u| u.name == *node)),
            );
        }
        seen.reached = reached;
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

    /// Why guests do not start on this node, or not all of them: a word for it, and
    /// what an operator can do. Only what has been tried counts.
    fn what_is_not_filtered(&self) -> Option<(&'static str, String)> {
        let guarded = self
            .guarding
            .as_ref()
            .and_then(|g| g.seen().written.clone());
        if let Some(Err(why)) = guarded {
            return Some((
                NOT_GUARDED,
                format!(
                    "no guest starts here before the rules between guests and this node are in force: {why}"
                ),
            ));
        }
        let localnet = self.localnet.as_ref()?;
        if let Some(trouble) = localnet.trouble() {
            return Some(match trouble {
                Trouble::NotInForce(why) => (
                    NOT_WRITTEN,
                    format!(
                        "guests whose rules are not in force do not start here, and what is \
                         running stays as it is: {why}"
                    ),
                ),
                Trouble::PortsShut(why) => (
                    PORTS_SHUT,
                    format!("every other guest has its rules, but these ports are {why}"),
                ),
                Trouble::SegmentsHeld(why) => (
                    SEGMENTS_HELD,
                    format!("every guest has its rules, but {why}"),
                ),
            });
        }
        let asked = self.said_no_tracking.load(Ordering::Relaxed);
        (asked && !localnet.filters_same_segment()).then(|| {
            (
                MODULE_MISSING,
                "the kernel module nf_conntrack_bridge is not there, so an answer between two \
                 guests on one segment cannot be told from a question. Guests with \
                 security-group rules do not start here, and those that run exchange nothing \
                 with their neighbours. Load the module; it comes with the kernel"
                    .to_string(),
            )
        })
    }

    /// Put that on the node — once there was something, and from then on both ways.
    pub(super) fn say_what_is_not_filtered(&self, node: &mut Node) {
        let generation = node.meta.generation;
        let said_before = node
            .status
            .conditions
            .iter()
            .any(|c| c.kind == GUESTS_FILTERED);
        let (status, reason, message) = match self.what_is_not_filtered() {
            Some((reason, why)) => (ConditionStatus::False, reason, why),
            None if said_before => {
                let fine = "what guests may do here is in force".to_string();
                (ConditionStatus::True, "InForce", fine)
            }
            None => return,
        };
        let condition = Condition::new(GUESTS_FILTERED, status, reason, &message, generation);
        set_condition(&mut node.status.conditions, condition);
    }

    /// Whether that table is in force, or why no guest may start.
    pub(super) fn host_is_guarded(&self) -> Result<(), String> {
        let Some(guarding) = &self.guarding else {
            return Ok(());
        };
        let written = guarding.seen().written.clone();
        let written = written.unwrap_or_else(|| Err("nothing has been written yet".to_string()));
        written.map_err(|why| format!("this node is not guarded against its guests: {why}"))
    }
}
