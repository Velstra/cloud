//! Telling a human, now, that the cell is not doing its job.
//!
//! The metrics say everything; an alert is for the handful of conditions where
//! waiting until somebody reads a dashboard is already too late. Sentinel has
//! the same thing for a failed unit, and the mechanics are deliberately the
//! same: every configured target is tried, one failing target never stops the
//! others, and a failed delivery is logged rather than propagated — a
//! controller that fell over because a webhook was down would be a second
//! outage caused by the first.
//!
//! ## What fires
//!
//! The rules are few and fixed, because a rule nobody asked for is a rule
//! somebody learns to ignore:
//!
//! | rule | when |
//! |---|---|
//! | `node-wires-nowhere` | a machine carries guest traffic with a bare tap, so its guests have a wire with nothing at the other end |
//! | `node-cannot-filter` | a machine says that it cannot put in force what its guests may do, for all of them or for the ports it names |
//! | `old-disk-left` | a machine still has a root disk of a guest that is not its own, from a move with a restart |
//! | `disk-out-of-place` | a machine says that a guest there has a disk open at a place that is not its volume's own, with the guest, the volume and the place |
//! | `volume-attached-twice` | more than one attachment has been given the place of one volume; it names them |
//! | `guest-network-refused` | a node does not set up a guest's network, because the range is one of its own or in use there |
//! | `node-silent` | a machine has not reported for longer than its own fencing deadline plus a margin — the point from which its guests may be started elsewhere once somebody confirms that the machine is off ([`velstra_cloud_model::ha::is_fenced`]) |
//! | `pool-nearly-full` | a pool has allocated more than a share of its capacity (80 % unless told otherwise) |
//! | `pool-unwatched` | no agent has reported on a pool, ever or lately — so nothing is provisioned into it and nothing is released from it |
//! | `quota-exhausted` | a project has used every unit of some quota dimension, so its next create is refused |
//! | `ceph-error` / `ceph-warning` | the Ceph cluster says `HEALTH_ERR` or `HEALTH_WARN`, with the checks it named |
//! | `ceph-osd-down` | a disk is not up, or is up and out, so the cluster is carrying data on fewer disks than it has |
//! | `ceph-nearly-full` | the cluster holds more than a share of its raw capacity; at its full ratio every tenant's writes stop |
//! | `stuck` | an object has disagreed with itself — unconverged, unreported, not ready, or blocked from deleting — for longer than a threshold (15 min unless told otherwise) |
//! | `object-unreadable` | something is stored that this version cannot read; one alert per object, by kind, project and name |
//!
//! Each one is `critical` or `warning` — see [`RULES`].
//!
//! The judgement is a pure function of what was listed ([`evaluate`]); the
//! delivery is the only part with the outside in it.
//!
//! ## Transitions, not levels
//!
//! A pool at 85 % is at 85 % on every pass. What a person wants to hear is that
//! it *became* so, and later that it stopped being so — so the notifier keeps
//! the set of alerts that are firing and delivers the difference: a `firing`
//! message when one appears and a `resolved` message when it goes.
//!
//! Only the leader delivers. Every process evaluates (the gauge is per process
//! and cheap), but two controllers telling the same person the same thing is
//! how a pager gets silenced.
//!
//! ## A new leader, and what it says
//!
//! What is firing and what this process has *told anybody* are two different
//! sets, kept apart: a standby observes every pass for its gauge and delivers
//! nothing. When it becomes the leader — or a controller starts as one — it
//! cannot know what its predecessor got out before it stopped, so it announces
//! every alert that is active at that moment as `firing`, marked
//! `"replay": true`, and resolves anything it had seen firing as a standby that
//! is gone by then. A process that stops leading drops its retry queue and its
//! record of what it announced; whoever leads next starts from the truth, not
//! from a queue that may by then be stale. A lease lost and won back between
//! two passes counts as a change of leader too: the caller says so with
//! [`Notifier::leadership_changed`], because the flag reads `true` both times.
//!
//! What a new leader cannot do is resolve an alert that cleared before it
//! first looked. A standby has seen everything its predecessor could have
//! announced and resolves what has gone since; a controller that *starts* as
//! the leader — the only one, restarted — has seen nothing, so an alert that
//! cleared while it was down stays open at the receiver until it fires and
//! resolves again. Give such alerts a timeout at the receiver, or run a
//! standby.
//!
//! So delivery is **at least once**: a receiver sees one repeated `firing` for
//! each alert still active across a change of leader or a restart. Every
//! message carries a `fingerprint`, the hex SHA-256 of `cell|rule|subject`,
//! which is the same for every message about the same problem; a receiver
//! that deduplicates on it sees each problem open once and close once. Exactly
//! once would need the announced set written to the store on every
//! transition, and an alert is the wrong thing to make depend on the store
//! being healthy.
//!
//! ## Getting there
//!
//! Three things stand between a rule firing and somebody knowing:
//!
//! - **How loud.** Every rule carries a [`Severity`], in one table
//!   ([`RULES`]) that is also what the gauge iterates. It is on the webhook
//!   body and in the mail subject, because that is what a receiver routes on.
//! - **Whether it arrives.** A delivery a target refuses is kept and tried
//!   again, by that target alone, with a growing pause, in order, and
//!   bounded. Before that it was dropped: the firing set is updated before
//!   delivery is attempted, so nothing would ever mention it again.
//! - **Whether anything else waits for it.** Nothing does. The pass hands
//!   transitions over and moves on; each target, and the heartbeat, has a
//!   worker of its own — see `dispatch.rs`.
//! - **Whether the silence means anything.** Every rule here fires only when
//!   something is wrong, so a controller that is down produces exactly the
//!   stream a healthy cell does. A `heartbeat` to the webhook once a minute,
//!   from the leader, on a timer no queue can hold up, is what lets an
//!   external watcher tell those apart — alert on its absence.
//!
//! And one thing that stops a rule firing at all: a node inside a maintenance
//! window somebody declared is not reported silent. Being paged for work you
//! announced is how a team learns to ignore the pager.

mod refused_network;

use std::{collections::BTreeMap, path::PathBuf, time::Duration};

use serde::Serialize;
use tracing::{info, warn};
use velstra_cloud_model::{
    allowance::dimensions,
    filtering::GUESTS_FILTERED,
    ha::{NodeView, is_fenced, what_a_confirmation_says},
    meta::{ConditionStatus, Timestamp, condition},
    resources::{NodeSpec, NodeStatus, PoolSpec, PoolStatus, ProjectSpec, ProjectStatus, Resource},
    storage::DISKS_IN_PLACE,
};

use crate::{
    Metrics,
    drift::{Divergent, Unreadable},
};

mod dispatch;

pub use dispatch::Timing;
use dispatch::{Dispatcher, Pending, State};

/// Where an alert goes. Empty means nobody is told, and the gauge still moves.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Targets {
    /// A URL to POST one JSON object per transition to.
    pub webhook: Option<String>,
    /// Addresses to mail, through a sendmail-compatible binary.
    pub mail_to: Vec<String>,
    /// The sender the mail carries.
    pub mail_from: String,
    /// The binary that takes the message on stdin with `-t`.
    pub sendmail: PathBuf,
}

impl Targets {
    pub fn is_empty(&self) -> bool {
        self.webhook.is_none() && self.mail_to.is_empty()
    }
}

/// The thresholds. Named so the flags and the sentences agree.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rules {
    /// A pool is nearly full at this share of its capacity, in percent.
    pub pool_full_percent: u8,
    /// A backup target with less than this many GiB free is worth a word.
    ///
    /// Absolute rather than a share, because a target's total size is not
    /// reported — only what is left — and because what matters is whether the
    /// next copy fits, which is an absolute question.
    pub backup_target_free_gib: u32,
    /// An object is stuck when it has diverged for this long.
    pub stuck_after: Duration,
    /// Added to a node's fencing deadline before it counts as silent — the
    /// same margin recovery uses, so the two agree about when a machine is
    /// gone.
    pub silence_margin: Duration,
    /// A pool whose agent has not reported for this long is unwatched.
    ///
    /// Generous on purpose. A pool agent reports on its own resync and there
    /// is no fencing deadline to hang this off, so the number only has to be
    /// long enough that a restart or a slow pass is not an alert — what it is
    /// really there to catch is a pool that has *no* agent at all, which is
    /// the same silence going on for ever.
    pub pool_silent_after: Duration,
}

impl Default for Rules {
    fn default() -> Self {
        Self {
            pool_full_percent: 80,
            backup_target_free_gib: 32,
            stuck_after: Duration::from_secs(15 * 60),
            silence_margin: Duration::from_secs(60),
            pool_silent_after: velstra_cloud_model::resources::POOL_SILENT_AFTER,
        }
    }
}

/// Everything the notifier is told at startup.
#[derive(Clone, Debug, Default)]
pub struct Config {
    pub targets: Targets,
    pub rules: Rules,
}

/// How much of a hurry somebody is in.
///
/// Two rungs and no more. A scheme with five is a scheme where three of them
/// mean "later", and the only decision an on-call rota actually makes is
/// whether to wake somebody up. `Critical` is "a tenant's workload is stopped
/// or their data is one failure from gone"; `Warning` is "this becomes that if
/// nobody looks".
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    Warning,
    Critical,
}

impl Severity {
    pub fn as_str(self) -> &'static str {
        match self {
            Severity::Critical => "critical",
            Severity::Warning => "warning",
        }
    }
}

/// Every rule, with how loud it is. One table, so a rule cannot exist without
/// somebody having decided whether it is worth a phone call.
///
/// It is also what the gauge iterates, so a rule added here is a rule the
/// metrics know about — the two used to be separate lists, and a rule in one
/// and not the other fired and delivered while reading as zero on the
/// dashboard.
pub const RULES: &[(&str, Severity)] = &[
    // A machine is gone and its guests are stopped. Nothing about this waits.
    ("node-silent", Severity::Critical),
    // It came back and cannot tell whether its guests are running elsewhere by
    // now. If they are, two copies are writing to one disk.
    ("node-ownership-unknown", Severity::Critical),
    // Guests on it have wires that lead nowhere. Not critical — nothing is
    // *lost* — but it is the shape that looks like a working cell and is not,
    // and an operator who does not know will spend the day on the guest.
    ("node-wires-nowhere", Severity::Warning),
    // Guests wait there, or get no new neighbours. What runs keeps its rules.
    ("node-cannot-filter", Severity::Warning),
    // A tenant's data on a machine that has nothing to do with the guest.
    ("old-disk-left", Severity::Warning),
    // A guest may be writing to what is not its own. It is left that way until
    // somebody decides, so somebody has to know.
    ("disk-out-of-place", Severity::Critical),
    // Two guests may be writing to one volume. Neither loses it until somebody
    // decides which one keeps it.
    ("volume-attached-twice", Severity::Critical),
    // One guest is off the network, or on two that are in each other's way.
    (refused_network::RULE, Severity::Warning),
    // Data is being carried on fewer disks than it should be, or the cluster
    // says it is in trouble. One more failure is the whole point.
    ("ceph-error", Severity::Critical),
    ("ceph-osd-down", Severity::Critical),
    // Everything below becomes one of the above if nobody looks.
    ("ceph-warning", Severity::Warning),
    ("ceph-nearly-full", Severity::Warning),
    ("pool-nearly-full", Severity::Warning),
    // Nobody is provisioning into this pool or letting anything out of it. The
    // reason it is a rule of its own rather than a corner of `stuck`: an
    // operator learns of it today by deleting a volume and watching the
    // deletion never finish, with the cause on no screen anywhere.
    ("pool-unwatched", Severity::Warning),
    // The place the copies go is filling up. A leading indicator on purpose:
    // by the time a backup *fails* for want of room, the target is already
    // full for everybody else on it — including for the delete that would
    // make room.
    ("backup-target-nearly-full", Severity::Warning),
    // Nobody is looking at whether the mount is up. A target with no agent
    // named is one whose disappearance is discovered by a failing copy.
    ("backup-target-unwatched", Severity::Warning),
    ("quota-exhausted", Severity::Warning),
    ("stuck", Severity::Warning),
    // Something is stored that this build cannot read. Nothing is taken from
    // it and nothing it may hold is given out, so it holds things up until
    // somebody repairs it — and only its name says where to look.
    ("object-unreadable", Severity::Warning),
];

pub use refused_network::for_refused_networks;

/// How loud a rule is, or `Warning` for one nothing has decided about — the
/// safe direction: an unclassified rule that woke somebody at three in the
/// morning would be the last time anybody trusted the severity.
pub fn severity_of(rule: &str) -> Severity {
    RULES
        .iter()
        .find(|(name, _)| *name == rule)
        .map(|(_, severity)| *severity)
        .unwrap_or(Severity::Warning)
}

/// One condition worth a person's attention.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct Alert {
    /// The rule, as the table above names it.
    pub rule: &'static str,
    /// The object it is about, by full name.
    pub subject: String,
    /// A sentence.
    pub message: String,
}

impl Alert {
    pub fn severity(&self) -> Severity {
        severity_of(self.rule)
    }
}

/// What the notifier did on one pass.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Transitions {
    pub fired: Vec<Alert>,
    pub resolved: Vec<Alert>,
}

/// One alert for each object that is stored and cannot be read, whatever depends
/// on it: an operator repairs an object.
pub fn for_unreadable(objects: &[Unreadable]) -> Vec<Alert> {
    objects.iter().map(cannot_be_read).collect()
}

/// One alert for each volume that more than one attachment has a place of. A cell can
/// have those from before a volume named its holder, and none is taken from its guest.
pub fn for_volumes_attached_twice(
    attachments: &[velstra_cloud_model::resources::Attachment],
) -> Vec<Alert> {
    let mut by_volume: BTreeMap<&str, Vec<String>> = BTreeMap::new();
    for attachment in attachments.iter().filter(|a| !a.spec.at.is_empty()) {
        let said = format!("{} for {}", attachment.meta.name, attachment.spec.instance);
        by_volume
            .entry(&attachment.spec.volume)
            .or_default()
            .push(said);
    }
    let twice = by_volume.into_iter().filter(|(_, held)| held.len() > 1);
    twice
        .map(|(volume, mut held)| {
            held.sort();
            Alert {
                rule: "volume-attached-twice",
                subject: volume.to_string(),
                message: format!(
                    "{volume} has more than one attachment: {}. Stop all of these guests but one \
                     and detach the volume from them",
                    held.join(", ")
                ),
            }
        })
        .collect()
}

fn cannot_be_read(object: &Unreadable) -> Alert {
    let project = match object.name.split('/').nth(1) {
        Some(project) if object.name.starts_with("projects/") => format!(" of project {project}"),
        _ => String::new(),
    };
    Alert {
        rule: "object-unreadable",
        subject: object.name.clone(),
        message: format!(
            "{}{project} is stored in {} and this version cannot read it. What it may hold stays \
             taken, and what depends on it waits, until it is repaired or deleted",
            object.name, object.kind
        ),
    }
}

/// The rules, applied.
///
/// Pure: the same inputs give the same alerts, in a stable order, so a test
/// can say exactly what fires and the notifier can diff two passes.
///
/// Eight arguments, and each one is a different collection the rules read. A
/// struct wrapping them would be a struct built at one call site and taken
/// apart at the other.
#[allow(clippy::too_many_arguments)]
pub fn evaluate(
    nodes: &[Resource<NodeSpec, NodeStatus>],
    pools: &[Resource<PoolSpec, PoolStatus>],
    projects: &[Resource<ProjectSpec, ProjectStatus>],
    ceph: &[velstra_cloud_model::ceph::CephCluster],
    targets: &[Resource<
        velstra_cloud_model::backup::BackupTargetSpec,
        velstra_cloud_model::backup::BackupTargetStatus,
    >],
    divergent: &[Divergent],
    windows: &[velstra_cloud_model::maintenance::WindowView],
    rules: &Rules,
    now: Timestamp,
) -> Vec<Alert> {
    let mut out = Vec::new();

    // What Ceph says about itself. A provider running it got no page for a
    // down OSD, a degraded placement group or a cluster in HEALTH_ERR — the
    // states where a tenant's data is one more failure from being gone. They
    // found out by somebody opening the console.
    for cluster in ceph {
        let seen = &cluster.status.seen;
        if seen.health == "HEALTH_ERR" || seen.health == "HEALTH_WARN" {
            let what: Vec<String> = seen
                .warnings
                .iter()
                .map(|w| format!("{}: {}", w.code, w.message))
                .collect();
            out.push(Alert {
                rule: if seen.health == "HEALTH_ERR" {
                    "ceph-error"
                } else {
                    "ceph-warning"
                },
                subject: cluster.meta.name.to_string(),
                message: if what.is_empty() {
                    format!("{} reports {}", cluster.meta.name, seen.health)
                } else {
                    format!(
                        "{} reports {}: {}",
                        cluster.meta.name,
                        seen.health,
                        what.join("; ")
                    )
                },
            });
        }
        let down: Vec<String> = seen
            .osds
            .iter()
            .filter(|o| !o.up || !o.r#in)
            .map(|o| format!("osd.{} on {}", o.id, o.host))
            .collect();
        if !down.is_empty() {
            out.push(Alert {
                rule: "ceph-osd-down",
                subject: cluster.meta.name.to_string(),
                message: format!(
                    "{} of {}'s disks are not carrying data: {}",
                    down.len(),
                    cluster.meta.name,
                    down.join(", ")
                ),
            });
        }
        // Fill, on the raw numbers Ceph reports. A cluster that reaches its
        // full ratio stops accepting writes for every tenant at once, and the
        // warning about it is worth having well before then.
        if let Some(percent) = seen
            .used_bytes
            .saturating_mul(100)
            .checked_div(seen.total_bytes)
        {
            if percent >= u64::from(rules.pool_full_percent) {
                out.push(Alert {
                    rule: "ceph-nearly-full",
                    subject: cluster.meta.name.to_string(),
                    message: format!(
                        "{} holds {percent} % of its raw capacity; a cluster that reaches its \
                         full ratio stops accepting writes for every tenant at once",
                        cluster.meta.name
                    ),
                });
            }
        }
    }

    for node in nodes {
        let view = NodeView::of(node);
        // A machine that has never reported is a machine being registered,
        // not one that fell silent; nothing is stopped on it yet.
        if node.status.last_heartbeat == Timestamp(0) {
            continue;
        }
        // Before the maintenance below: a machine that is being worked on is one
        // that was away, and declaring it makes a second copy no less real.
        if let Some(doubt) = condition(
            &node.status.conditions,
            velstra_cloud_model::ha::GUESTS_KNOWN,
        )
        .filter(|c| c.status == velstra_cloud_model::meta::ConditionStatus::False)
        {
            out.push(Alert {
                rule: "node-ownership-unknown",
                subject: view.name.clone(),
                message: format!("{}: {}", view.name, doubt.message),
            });
        }
        // Nor is a machine somebody is deliberately working on. An operator
        // who declared a window and pulled the power got paged for doing
        // exactly what they said they were going to do — which is how a team
        // learns that the pager is usually wrong. The window is the operator's
        // own statement of intent; honouring it is the least this can do.
        if is_out_for_maintenance(&view.name, windows, now) {
            continue;
        }
        if is_fenced(&view, now, rules.silence_margin.as_secs() as u32) {
            let quiet = node.status.last_heartbeat.age(now).as_secs();
            out.push(Alert {
                rule: "node-silent",
                subject: view.name.clone(),
                message: format!(
                    "{} has not reported for {quiet} s, past its fencing deadline of {} s; if \
                     it does not come back, switch it off and confirm that, and recovery starts \
                     its guests elsewhere if they allow it. {}",
                    view.name,
                    node.spec.fence_after_s,
                    what_a_confirmation_says(&view.name)
                ),
            });
        }
    }

    // A node whose datapath is a bare tap gives every guest a wire that leads
    // nowhere: an address, a gateway that answers nothing, and no way off its
    // own machine. It is the *right* answer on a node whose fabric carries the
    // segment — which is why it cannot simply be forbidden — and a silent dead
    // end on one without.
    //
    // Found on a live cell whose seed named no datapath at all, so every node
    // took the default and nobody was ever asked. The symptom was guests that
    // could not reach the internet; the cause was a setting that had no name
    // anywhere on the platform.
    for node in nodes.iter().filter(|n| n.status.datapath == "tap") {
        if node.status.last_heartbeat == Timestamp(0) {
            continue;
        }
        out.push(Alert {
            rule: "node-wires-nowhere",
            subject: node.meta.name.to_string(),
            message: format!(
                "{} carries guest traffic with a bare tap: each guest gets a wire and nothing \
                 at the other end of it. That is correct if a fabric carries this cell's \
                 segments, and a dead end if nothing does — set VELSTRA_LOCAL_NETWORK=1 in \
                 this node's seed to have it hold the gateways itself, or point it at a fabric.",
                node.meta.name
            ),
        });
    }

    for node in nodes {
        let said = condition(&node.status.conditions, GUESTS_FILTERED)
            .filter(|c| c.status == ConditionStatus::False);
        out.extend(said.map(|said| Alert {
            rule: "node-cannot-filter",
            subject: node.meta.name.to_string(),
            message: format!("{}: {} ({})", node.meta.name, said.message, said.reason),
        }));
    }

    for node in nodes {
        let left = node.status.old_disks.as_deref().unwrap_or_default();
        out.extend((!left.is_empty()).then(|| Alert {
            rule: "old-disk-left",
            subject: node.meta.name.to_string(),
            message: format!(
                "{} has a root disk of {} that is not known to be the one in use. If a move with \
                 a restart has left it there, the agent deletes it when the guest runs elsewhere, \
                 and logs why it cannot. If the guest is on this node, its condition HostActions \
                 says what to do. A file called set-aside was in the place of a disk that a move \
                 has brought: look at it, and remove it from the node",
                node.meta.name,
                left.join(", ")
            ),
        }));
    }

    for node in nodes {
        let said = condition(&node.status.conditions, DISKS_IN_PLACE)
            .filter(|c| c.status == ConditionStatus::False);
        out.extend(said.map(|said| Alert {
            rule: "disk-out-of-place",
            subject: node.meta.name.to_string(),
            message: format!(
                "{}: {}. That is not the volume's own place. The disk is left as it is until \
                 the guest is stopped or the volume is detached",
                node.meta.name, said.message
            ),
        }));
    }

    for pool in pools {
        if pool.meta.is_deleting() {
            continue;
        }
        // Before the fullness check, and not inside it: that one skips a pool
        // whose capacity is zero, and a pool nobody reports on has a capacity
        // of zero — so the one pool worth complaining about was the one pool
        // that produced no alert at all.
        let quiet = pool.status.last_heartbeat;
        if quiet == Timestamp(0) {
            out.push(Alert {
                rule: "pool-unwatched",
                subject: pool.meta.name.to_string(),
                message: format!(
                    "no agent has ever reported on {}. Nothing is provisioned into it and \
                     nothing is let out of it: a volume created here waits for ever, and a \
                     volume deleted here keeps its `pool.velstra.io/release` finalizer for \
                     ever, because the agent that would release it does not exist. Start the \
                     agent that serves this pool, or delete the pool object.",
                    pool.meta.name
                ),
            });
        } else if quiet.age(now) > rules.pool_silent_after {
            out.push(Alert {
                rule: "pool-unwatched",
                subject: pool.meta.name.to_string(),
                message: format!(
                    "{} has not been reported on for {} s. Its volumes are still there and \
                     still readable by the guests using them; what has stopped is creating, \
                     growing and releasing them — a deletion now waits on a finalizer nothing \
                     will remove.",
                    pool.meta.name,
                    quiet.age(now).as_secs()
                ),
            });
        }
        let (capacity, allocated) = (pool.status.capacity_gib, pool.status.allocated_gib);
        if capacity == 0 {
            continue;
        }
        let percent = allocated.saturating_mul(100) / capacity;
        if percent >= u64::from(rules.pool_full_percent) {
            out.push(Alert {
                rule: "pool-nearly-full",
                subject: pool.meta.name.to_string(),
                message: format!(
                    "{} has allocated {allocated} of {capacity} GiB ({percent} %); a volume \
                     that does not fit is refused at creation",
                    pool.meta.name
                ),
            });
        }
    }

    // Where the copies go. A backup target is the one piece of storage on a
    // cell that nothing else watches: pools are measured because the scheduler
    // needs them, and a target is measured only if somebody said who looks.
    for target in targets {
        if !target.spec.accepting {
            continue;
        }
        if target.spec.agent.is_empty() {
            out.push(Alert {
                rule: "backup-target-unwatched",
                subject: target.meta.name.to_string(),
                message: format!(
                    "{} is accepting backups and no agent reports on it: whether {} is mounted, \
                     writable or full is unknown, and a mount that has gone shows up as a \
                     failing copy rather than as this. Name an agent in spec.agent.",
                    target.meta.name, target.spec.path
                ),
            });
            continue;
        }
        // Only a measured target can be called full. `free_gib` is zero both
        // for a full target and for one whose agent has not reported yet, and
        // the condition is what tells them apart.
        if target.status.writable.is_none() {
            continue;
        }
        if target.status.free_gib < u64::from(rules.backup_target_free_gib) {
            out.push(Alert {
                rule: "backup-target-nearly-full",
                subject: target.meta.name.to_string(),
                message: format!(
                    "{} has {} GiB free; a copy that does not fit is refused, and a target run \
                     to the last byte fails every tenant's next backup — including the delete \
                     that would make room",
                    target.meta.name, target.status.free_gib
                ),
            });
        }
    }

    for project in projects {
        let exhausted: Vec<String> = dimensions(&project.spec.quota, &project.status.used)
            .into_iter()
            .filter(|d| d.exhausted())
            .map(|d| format!("{} ({} of {})", d.name, d.used, d.limit))
            .collect();
        if !exhausted.is_empty() {
            out.push(Alert {
                rule: "quota-exhausted",
                subject: project.meta.name.to_string(),
                message: format!(
                    "{} has used all of: {}; the next create in that dimension is refused",
                    project.meta.name,
                    exhausted.join(", ")
                ),
            });
        }
    }

    for d in divergent {
        if d.age_seconds >= rules.stuck_after.as_secs() {
            out.push(Alert {
                rule: "stuck",
                subject: d.name.clone(),
                // Two different situations wore one sentence. An object that
                // has said something has an explanation on it and the operator
                // should go and read it. An object with no conditions at all
                // has said nothing — because nothing has ever written to it —
                // and sending somebody to read its conditions sends them to an
                // empty place. Found on a live cell: a backup and a router,
                // both at `observedGeneration: 0` with no conditions, and the
                // only thing the platform ever said about either was this
                // alert telling an operator to look at what was not there.
                message: if d.explained {
                    format!(
                        "{} has been {} for {} s; the object's conditions say why",
                        d.name,
                        d.reason.label(),
                        d.age_seconds
                    )
                } else {
                    format!(
                        "{} has been {} for {} s and has said nothing at all — it carries no \
                         conditions, so nothing in this cell has ever reported on it. Check that \
                         whatever serves {} here is running.",
                        d.name,
                        d.reason.label(),
                        d.age_seconds,
                        d.name.rsplit('/').nth(1).unwrap_or("this kind")
                    )
                },
            });
        }
    }

    out.sort();
    out.dedup();
    out
}

/// Whether a node is inside a window somebody declared for it.
///
/// Any open window, not only a draining one: a firmware update that takes the
/// machine off the network for ten minutes is exactly the case, and it is
/// declared with `drain: false`.
fn is_out_for_maintenance(
    node: &str,
    windows: &[velstra_cloud_model::maintenance::WindowView],
    now: Timestamp,
) -> bool {
    // The node's id, because a window names the machine the way a node object
    // is named and this list carries full resource names.
    let id = node.rsplit('/').next().unwrap_or(node);
    windows
        .iter()
        .any(|w| (w.node == id || w.node == node) && w.is_open(now))
}

/// What is wrong with what: an alert's identity, without its sentence.
type AlertKey = (&'static str, String);

/// Keeps what is firing, delivers the difference.
pub struct Notifier {
    config: Config,
    cell: String,
    metrics: Metrics,
    /// What is currently wrong, keyed by rule and subject rather than by the
    /// whole alert — see [`Notifier::observe`]. Kept on every process, leader
    /// or not, because it is what the gauge reads.
    firing: BTreeMap<AlertKey, Alert>,
    /// What this process has announced as the leader: the baseline delivery
    /// is the difference from. Empty while not leading — see the module note.
    announced: BTreeMap<AlertKey, Alert>,
    /// Whether the previous pass delivered, so a pass can tell that this
    /// process has just become the leader, or has just stopped being it.
    was_leading: bool,
    /// Bumped on every change of leadership. Every transition carries the term
    /// it was produced in, and delivery drops what an older term left behind.
    term: u64,
    timing: Timing,
    /// The delivery workers, started on the first pass that delivers.
    dispatcher: Option<Dispatcher>,
}

pub const FIRING: &str = "alerts_firing";
pub const DELIVERIES: &str = "alert_deliveries_total";
/// How many transitions are waiting for a target that has not taken them,
/// labelled by `target`.
pub const WAITING: &str = "alerts_undelivered";

impl Notifier {
    pub fn new(config: Config, cell: &str, metrics: Metrics) -> Self {
        Self {
            config,
            cell: cell.to_string(),
            metrics,
            firing: BTreeMap::new(),
            announced: BTreeMap::new(),
            was_leading: false,
            term: 0,
            timing: Timing::default(),
            dispatcher: None,
        }
    }

    /// The same, with other delivery timing. For tests that cannot wait ten
    /// seconds for a timeout.
    pub fn with_timing(self, timing: Timing) -> Self {
        Self { timing, ..self }
    }

    pub fn rules(&self) -> &Rules {
        &self.config.rules
    }

    /// Forget that this process was leading, whatever the next pass says.
    ///
    /// For a caller that saw leadership change between two passes. A process
    /// that lost the lease and won it back before the next pass reads `true`
    /// both times, and without this it would neither drop what it had queued
    /// as the old leader nor re-announce what is firing as the new one.
    pub fn leadership_changed(&mut self) {
        if self.was_leading {
            info!("leadership changed since the last alert pass; starting a new term");
        }
        self.was_leading = false;
        self.announced.clear();
        self.term += 1;
        self.publish(false);
    }

    /// Take this pass's alerts, publish the gauge, and — when `deliver` — hand
    /// what changed to delivery. Returns what changed in what is firing
    /// either way, so a test can assert on transitions without a target.
    ///
    /// `deliver` is whether this process leads. What is *delivered* is the
    /// difference from what this process has announced, which is not always
    /// what changed: on the first pass as leader every active alert is
    /// announced again — see the module note.
    ///
    /// Never waits for a target. Delivery runs beside the pass, so a target
    /// that hangs delays neither the next pass nor anything else that runs on
    /// it — see the module note on getting there.
    pub async fn observe(&mut self, current: Vec<Alert>, deliver: bool) -> Transitions {
        // Compared by *what is wrong with what*, not by the sentence. Several
        // rules put the elapsed time in their message — "has been NotReady for
        // 10053 s" — so a set of whole alerts changed on every pass: the same
        // condition resolved and fired again every five minutes, for ever, and
        // an on-call reading that could not tell a new problem from an old one.
        let now: BTreeMap<AlertKey, Alert> = current
            .into_iter()
            .map(|a| ((a.rule, a.subject.clone()), a))
            .collect();
        let fired = missing_from(&now, &self.firing);
        let resolved = missing_from(&self.firing, &now);
        let observed_before = std::mem::replace(&mut self.firing, now);

        self.metrics.clear(FIRING, &[]);
        for (rule, severity) in RULES {
            let n = self.firing.keys().filter(|(r, _)| r == rule).count();
            self.metrics.set(
                FIRING,
                &[("rule", rule), ("severity", severity.as_str())],
                n as f64,
            );
        }

        if deliver != self.was_leading {
            // A new term either way. Stood down: whoever leads next announces
            // what is still true when it takes over, and anything this process
            // still had queued could only repeat that — or, were it to lead
            // again later, say something stale. Took over: nothing from an
            // earlier term of this process belongs in the new one.
            self.term += 1;
            self.announced.clear();
        }

        if deliver {
            let replay = !self.was_leading;
            let (to_fire, to_resolve): (Vec<Alert>, Vec<Alert>) = if replay {
                // Just became the leader. What the predecessor got out is
                // unknown, so everything active is announced again, and
                // anything this process saw firing as a standby that has gone
                // since is resolved — its predecessor may have announced it.
                (
                    self.firing.values().cloned().collect(),
                    missing_from(&observed_before, &self.firing),
                )
            } else {
                (
                    missing_from(&self.firing, &self.announced),
                    missing_from(&self.announced, &self.firing),
                )
            };
            self.publish(true);
            let term = self.term;
            let dispatcher = self.dispatcher();
            for alert in to_fire {
                warn!(rule = alert.rule, severity = alert.severity().as_str(), subject = %alert.subject, replay, "{}", alert.message);
                dispatcher.send(&Pending {
                    kind: "firing",
                    alert,
                    replay,
                    term,
                });
            }
            for alert in to_resolve {
                info!(rule = alert.rule, subject = %alert.subject, replay, "resolved: {}", alert.message);
                dispatcher.send(&Pending {
                    kind: "resolved",
                    alert,
                    replay,
                    term,
                });
            }
            // Announced means handed to delivery: what a target refuses is in
            // its queue, and must not be announced a second time as new.
            self.announced = self.firing.clone();
        } else {
            self.publish(false);
        }
        self.was_leading = deliver;
        Transitions { fired, resolved }
    }

    /// The delivery workers, started the first time they are needed.
    fn dispatcher(&mut self) -> &Dispatcher {
        let state = self.state(true);
        self.dispatcher.get_or_insert_with(|| {
            Dispatcher::start(
                &self.config.targets,
                &self.cell,
                &self.metrics,
                self.timing,
                state,
            )
        })
    }

    fn state(&self, leading: bool) -> State {
        State {
            leading,
            firing: self.firing.len(),
            term: self.term,
        }
    }

    /// Tell delivery where this process stands, if delivery has started.
    fn publish(&self, leading: bool) {
        if let Some(dispatcher) = &self.dispatcher {
            dispatcher.publish(self.state(leading));
        }
    }
}

/// The identity of a problem, stable across passes, processes and leaders:
/// the hex SHA-256 of `cell|rule|subject`. Neither a cell name nor a rule
/// contains `|`, so the three cannot run into each other.
pub fn fingerprint(cell: &str, alert: &Alert) -> String {
    use sha2::Digest as _;
    sha2::Sha256::digest(format!("{cell}|{}|{}", alert.rule, alert.subject).as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// The message as sendmail reads it from stdin.
pub fn mail_body(targets: &Targets, cell: &str, kind: &str, alert: &Alert, replay: bool) -> String {
    // A person reading a repeat should know it is one, and why.
    let repeat = if replay {
        "\r\n\r\nRepeated because this controller has just become the leader or \
         restarted; an earlier message may already have said this."
    } else {
        ""
    };
    format!(
        "From: {}\r\nTo: {}\r\nSubject: [velstra {cell}] {} {} {} {}\r\n\r\n{}{repeat}\r\n",
        targets.mail_from,
        targets.mail_to.join(", "),
        kind.to_uppercase(),
        // In the subject, because a mail client sorts and filters on the
        // subject and nothing else.
        alert.severity().as_str().to_uppercase(),
        alert.rule,
        alert.subject,
        alert.message
    )
}

/// What is in `these` and not in `those`, in key order.
fn missing_from(
    these: &BTreeMap<AlertKey, Alert>,
    those: &BTreeMap<AlertKey, Alert>,
) -> Vec<Alert> {
    these
        .iter()
        .filter(|(key, _)| !those.contains_key(*key))
        .map(|(_, alert)| alert.clone())
        .collect()
}

async fn run_sendmail(
    program: &std::path::Path,
    body: String,
    budget: Duration,
) -> Result<(), String> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let deadline = tokio::time::Instant::now() + budget;
    let mut child = tokio::process::Command::new(program)
        .arg("-t")
        .kill_on_drop(true)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| format!("starting {}: {e}", program.display()))?;
    // Dropping the caller closes this signal. An independent owner then kills
    // AND reaps the child instead of abandoning wait_with_output on cancellation.
    let (cancel_guard, mut cancelled) = tokio::sync::oneshot::channel::<()>();
    let owner = tokio::spawn(async move {
        let mut diagnostics = tokio::task::JoinSet::new();
        if let Some(mut stderr) = child.stderr.take() {
            diagnostics.spawn(async move {
                let mut saved = Vec::new();
                let mut buffer = [0; 1024];
                // Drain all output so pipe capacity cannot wedge sendmail,
                // retaining at most 4096 bytes regardless of child behavior.
                loop {
                    let count = stderr.read(&mut buffer).await?;
                    if count == 0 {
                        break;
                    }
                    let keep = count.min(4096 - saved.len());
                    saved.extend_from_slice(&buffer[..keep]);
                }
                Ok::<_, std::io::Error>(saved)
            });
        }
        let outcome = tokio::select! {
            _ = &mut cancelled => Err("sendmail delivery cancelled".to_string()),
            result = tokio::time::timeout_at(deadline, async {
                if let Some(mut stdin) = child.stdin.take() {
                    stdin.write_all(body.as_bytes()).await.map_err(|e| format!("writing the message: {e}"))?;
                }
                child.wait().await.map_err(|e| format!("waiting for sendmail: {e}"))
            }) => result.unwrap_or_else(|_| Err("sendmail did not finish in time".to_string())),
        };
        if outcome.is_err() {
            let _ = child.start_kill();
            match tokio::time::timeout(Duration::from_secs(2), child.wait()).await {
                Ok(Ok(_)) => {}
                _ => {
                    return Err(
                        "sendmail cleanup did not complete; kill-on-drop remains armed".to_string(),
                    );
                }
            }
        }
        let stderr =
            match tokio::time::timeout(Duration::from_millis(250), diagnostics.join_next()).await {
                Ok(Some(Ok(Ok(bytes)))) => bytes,
                _ => Vec::new(),
            }; // JoinSet drop aborts any inherited-pipe reader still waiting.
        let status = outcome?;
        if status.success() {
            Ok(())
        } else {
            Err(format!(
                "sendmail exited with {status}: {}",
                String::from_utf8_lossy(&stderr).trim()
            ))
        }
    });
    let result = owner
        .await
        .map_err(|e| format!("sendmail owner failed: {e}"))?;
    drop(cancel_guard);
    result
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    };

    use velstra_cloud_model::{
        meta::{Condition, Meta, Placement, ResourceName},
        reconcile::DivergenceReason,
        resources::Quota,
    };

    use super::*;

    fn mail_fixture(name: &str, body: &str) -> (std::path::PathBuf, std::path::PathBuf) {
        let directory = std::env::temp_dir().join(format!(
            "velstra-mail-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&directory).unwrap();
        let program = directory.join("sendmail");
        // By another process: a file this one has open for writing is inherited
        // by whatever another test starts, and cannot be run until that is gone.
        let written = std::process::Command::new("/bin/sh")
            .args([
                "-c",
                "printf '%s' \"$2\" > \"$1\" && chmod 700 \"$1\"",
                "sh",
            ])
            .arg(&program)
            .arg(format!(
                "#!/bin/sh\nprintf '%s' \"$$\" > \"${{0}}.pid\"\n{body}\n"
            ))
            .status()
            .unwrap();
        assert!(written.success());
        (directory, program)
    }

    async fn fixture_pid(program: &std::path::Path) -> u32 {
        let file = program.with_extension("pid");
        let started = std::time::Instant::now();
        loop {
            if let Some(pid) = std::fs::read_to_string(&file)
                .ok()
                .and_then(|text| text.parse().ok())
            {
                return pid;
            }
            assert!(
                started.elapsed() < Duration::from_secs(2),
                "fixture did not publish its PID"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[tokio::test]
    async fn sendmail_deadline_covers_blocked_stdin_and_wait_and_reaps_both() {
        for (name, script) in [
            ("no-read", "exec sleep 30"),
            ("no-exit", "cat >/dev/null\nexec sleep 30"),
        ] {
            let (directory, program) = mail_fixture(name, script);
            let started = std::time::Instant::now();
            let error = run_sendmail(
                &program,
                "x".repeat(1024 * 1024),
                Duration::from_millis(200),
            )
            .await
            .unwrap_err();
            assert!(error.contains("did not finish in time"), "{error}");
            assert!(started.elapsed() < Duration::from_secs(3));
            let pid = fixture_pid(&program).await;
            assert!(
                !std::path::Path::new(&format!("/proc/{pid}")).exists(),
                "timed-out child was not reaped"
            );
            std::fs::remove_dir_all(directory).unwrap();
        }
    }

    #[tokio::test]
    async fn cancelling_alert_delivery_kills_and_reaps_the_mail_child() {
        let (directory, program) = mail_fixture("cancel", "exec sleep 30");
        let child_program = program.clone();
        let delivery = tokio::spawn(async move {
            run_sendmail(
                &child_program,
                "x".repeat(1024 * 1024),
                Duration::from_secs(30),
            )
            .await
        });
        let pid = fixture_pid(&program).await;
        assert!(std::path::Path::new(&format!("/proc/{pid}")).exists());
        delivery.abort();
        let _ = delivery.await;
        let started = std::time::Instant::now();
        while std::path::Path::new(&format!("/proc/{pid}")).exists() {
            assert!(
                started.elapsed() < Duration::from_secs(3),
                "cancelled child was not reaped"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn sendmail_stderr_is_drained_but_retained_diagnostics_are_bounded() {
        let (directory, program) = mail_fixture(
            "stderr",
            "cat >/dev/null\nhead -c 1048576 /dev/zero >&2\nexit 1",
        );
        let error = run_sendmail(&program, "test".into(), Duration::from_secs(2))
            .await
            .unwrap_err();
        assert!(error.contains("sendmail exited"), "{error}");
        assert!(error.len() < 5000);
        let pid = fixture_pid(&program).await;
        assert!(!std::path::Path::new(&format!("/proc/{pid}")).exists());
        std::fs::remove_dir_all(directory).unwrap();
    }

    fn meta(name: &str) -> Meta {
        Meta::new(
            ResourceName::parse(name).unwrap(),
            Placement {
                region: "r".into(),
                cell: "c".into(),
            },
        )
    }

    fn node(name: &str, fence_after_s: u32, heard: u64) -> Resource<NodeSpec, NodeStatus> {
        Resource::new(
            meta(&format!("nodes/{name}")),
            NodeSpec {
                fence_after_s,
                ..Default::default()
            },
            NodeStatus {
                last_heartbeat: Timestamp(heard),
                ..Default::default()
            },
        )
    }

    /// A pool with an agent that reported a moment ago — the ordinary case, so
    /// a test about fullness is not also a test about silence.
    fn pool(name: &str, capacity: u64, allocated: u64) -> Resource<PoolSpec, PoolStatus> {
        let mut p = unwatched_pool(name, capacity, allocated);
        p.status.last_heartbeat = Timestamp(NOW.0 - 1_000);
        p
    }

    /// One nothing has ever reported on: `last_heartbeat` is zero, which is
    /// what a pool object created for an agent that was never started looks
    /// like for ever.
    fn unwatched_pool(name: &str, capacity: u64, allocated: u64) -> Resource<PoolSpec, PoolStatus> {
        Resource::new(
            meta(&format!("pools/{name}")),
            PoolSpec::default(),
            PoolStatus {
                capacity_gib: capacity,
                allocated_gib: allocated,
                ..Default::default()
            },
        )
    }

    fn target(
        name: &str,
        agent: &str,
        writable: Option<bool>,
        free_gib: u64,
    ) -> Resource<
        velstra_cloud_model::backup::BackupTargetSpec,
        velstra_cloud_model::backup::BackupTargetStatus,
    > {
        Resource::new(
            meta(&format!("backup-targets/{name}")),
            velstra_cloud_model::backup::BackupTargetSpec {
                path: format!("/srv/{name}"),
                accepting: true,
                agent: agent.to_string(),
                ..Default::default()
            },
            velstra_cloud_model::backup::BackupTargetStatus {
                agent: (!agent.is_empty()).then(|| agent.to_string()),
                writable,
                free_gib,
                ..Default::default()
            },
        )
    }

    /// A target filling up is said *before* a copy fails for want of room —
    /// by then the target is full for every other tenant on it too.
    #[test]
    fn a_target_running_out_of_room_is_worth_a_word() {
        let roomy = target("nas", "nodes/hv-1", Some(true), 500);
        let tight = target("usb", "nodes/hv-1", Some(true), 4);
        let alerts = evaluate(
            &[],
            &[],
            &[],
            &[],
            &[roomy, tight],
            &[],
            &[],
            &Rules::default(),
            NOW,
        );
        let named: Vec<&str> = alerts
            .iter()
            .filter(|a| a.rule == "backup-target-nearly-full")
            .map(|a| a.subject.as_str())
            .collect();
        assert_eq!(named, vec!["backup-targets/usb"], "{alerts:?}");
    }

    /// Zero free and nobody reporting are the same number and different facts.
    #[test]
    fn a_target_nobody_has_measured_is_not_called_full() {
        let unmeasured = target("nas", "nodes/hv-1", None, 0);
        let alerts = evaluate(
            &[],
            &[],
            &[],
            &[],
            &[unmeasured],
            &[],
            &[],
            &Rules::default(),
            NOW,
        );
        assert!(
            !alerts.iter().any(|a| a.rule == "backup-target-nearly-full"),
            "{alerts:?}"
        );
    }

    /// A target accepting copies with no agent named is one whose mount could
    /// have gone an hour ago with nothing to say so.
    #[test]
    fn a_target_with_nobody_watching_it_says_so() {
        let orphan = target("nas", "", None, 0);
        let alerts = evaluate(
            &[],
            &[],
            &[],
            &[],
            &[orphan],
            &[],
            &[],
            &Rules::default(),
            NOW,
        );
        let found: Vec<&Alert> = alerts
            .iter()
            .filter(|a| a.rule == "backup-target-unwatched")
            .collect();
        assert_eq!(found.len(), 1, "{alerts:?}");
        assert!(found[0].message.contains("spec.agent"), "{:?}", found[0]);
    }

    fn project(name: &str, limit: u32, used: u32) -> Resource<ProjectSpec, ProjectStatus> {
        Resource::new(
            meta(&format!("projects/{name}")),
            ProjectSpec {
                quota: Quota {
                    instances: limit,
                    ..Default::default()
                },
                ..Default::default()
            },
            ProjectStatus {
                used: Quota {
                    instances: used,
                    ..Default::default()
                },
                ..Default::default()
            },
        )
    }

    const NOW: Timestamp = Timestamp(1_000_000);

    #[test]
    fn a_node_past_its_deadline_is_silent_and_one_still_reporting_is_not() {
        let nodes = [
            node("quiet", 30, NOW.0 - 120_000),
            node("fresh", 30, NOW.0 - 5_000),
            node("new", 30, 0),
        ];
        let alerts = evaluate(&nodes, &[], &[], &[], &[], &[], &[], &Rules::default(), NOW);
        assert_eq!(alerts.len(), 1, "{alerts:?}");
        assert_eq!(alerts[0].rule, "node-silent");
        assert_eq!(alerts[0].subject, "nodes/quiet");
        assert!(alerts[0].message.contains("120 s"));
    }

    /// Also in a declared window: it is about guests, not about the machine.
    #[test]
    fn a_node_that_cannot_tell_whose_its_guests_are_is_a_loud_alert_that_names_them() {
        use velstra_cloud_model::{
            ha,
            meta::{Condition, ConditionStatus, set_condition},
        };
        let mut back = node("back", 60, NOW.0 - 5_000);
        let mut said = |status| {
            set_condition(
                &mut back.status.conditions,
                Condition::new(
                    ha::GUESTS_KNOWN,
                    status,
                    ha::OWNERSHIP_UNKNOWN,
                    "may run twice: projects/p1/instances/i1",
                    1,
                ),
            );
            evaluate(
                std::slice::from_ref(&back),
                &[],
                &[],
                &[],
                &[],
                &[],
                &[],
                &Rules::default(),
                NOW,
            )
        };
        let alerts = said(ConditionStatus::False);
        assert_eq!(alerts.len(), 1, "{alerts:?}");
        assert_eq!(alerts[0].rule, "node-ownership-unknown");
        assert_eq!(alerts[0].severity(), Severity::Critical);
        assert!(alerts[0].message.contains("projects/p1/instances/i1"));
        assert!(said(ConditionStatus::True).is_empty());
    }

    /// Delivery timing for tests: quick retries, an attempt long enough that a
    /// loaded runner does not time out a healthy loopback target, and no
    /// heartbeat after the first unless a test asks for one.
    fn quick() -> Timing {
        Timing {
            attempt: Duration::from_secs(2),
            backoff: Duration::from_millis(20),
            most_backoff: Duration::from_millis(200),
            beat_every: Duration::from_secs(3600),
        }
    }

    /// Long enough for several retries at [`quick`] timing, so "nothing more
    /// arrived" means something.
    const SETTLE: Duration = Duration::from_millis(500);

    /// Wait for `check` to hold, for at most `within`. Delivery runs beside
    /// the pass, so a test asks *when* something happened, not whether it had
    /// by the time the pass returned.
    async fn eventually(what: &str, within: Duration, check: impl Fn() -> bool) {
        let started = std::time::Instant::now();
        while !check() {
            assert!(started.elapsed() < within, "{what}: not within {within:?}");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    const WITHIN: Duration = Duration::from_secs(10);

    fn waiting(metrics: &Metrics, target: &str) -> f64 {
        metrics.get(WAITING, &[("target", target)]).unwrap_or(0.0)
    }

    fn deliveries(metrics: &Metrics, target: &str, outcome: &str) -> f64 {
        metrics
            .get(DELIVERIES, &[("target", target), ("outcome", outcome)])
            .unwrap_or(0.0)
    }

    /// What a [`mail_fixture`] that appends to `<program>.out` has been sent.
    fn mailed(program: &std::path::Path) -> String {
        std::fs::read_to_string(program.with_extension("out")).unwrap_or_default()
    }

    /// A transition a target would not take is kept and tried again. Without
    /// this it was lost for good: the firing set is updated before delivery is
    /// attempted, so the next pass sees no transition and says nothing, and
    /// the silence reads as "nothing is wrong".
    #[tokio::test]
    async fn a_refused_delivery_is_kept_and_tried_again() {
        let receiver = Receiver::start().await;
        let metrics = Metrics::new();
        let mut n = notifier_for(&receiver, &metrics);
        let a = stuck("projects/p1/instances/i1");

        receiver.accept(false);
        n.observe(vec![a.clone()], true).await;
        eventually("the refused delivery is tried again", WITHIN, || {
            deliveries(&metrics, "webhook", "refused") >= 3.0
        })
        .await;
        assert_eq!(
            waiting(&metrics, "webhook"),
            1.0,
            "a delivery nobody took was forgotten"
        );

        // Passes while it waits neither drop it nor double it.
        n.observe(vec![a.clone()], true).await;
        tokio::time::sleep(SETTLE).await;
        assert_eq!(waiting(&metrics, "webhook"), 1.0);

        // Once the target takes it, it arrives, once.
        receiver.accept(true);
        eventually("the kept delivery arrives", WITHIN, || {
            receiver.alerts().len() == 1
        })
        .await;
        eventually("the queue empties", WITHIN, || {
            waiting(&metrics, "webhook") == 0.0
        })
        .await;
        tokio::time::sleep(SETTLE).await;
        assert_eq!(receiver.alerts().len(), 1, "a kept delivery was doubled");

        // Refused again, this time the resolution, and then this process stops
        // leading. The queue goes with the leadership: whoever leads next
        // announces what is true when it takes over, and this queue could only
        // repeat that — or, were this process to lead again later, say
        // something stale.
        receiver.accept(false);
        n.observe(vec![], true).await;
        eventually("the resolution waits", WITHIN, || {
            waiting(&metrics, "webhook") == 1.0
        })
        .await;
        n.observe(vec![], false).await;
        eventually(
            "a process that no longer leads kept a delivery queue",
            WITHIN,
            || waiting(&metrics, "webhook") == 0.0,
        )
        .await;
        receiver.accept(true);
        tokio::time::sleep(SETTLE).await;
        assert_eq!(
            receiver.alerts().len(),
            1,
            "a process that stopped leading still delivered"
        );
    }

    /// A webhook receiver on a loopback port that keeps every message it takes.
    /// It refuses with a 503 while `accept` is false and keeps nothing then,
    /// and while `hang` is true it never answers an alert — heartbeats still
    /// go through.
    struct Receiver {
        url: String,
        taken: Arc<Mutex<Vec<serde_json::Value>>>,
        accept: Arc<AtomicBool>,
        hang: Arc<AtomicBool>,
        server: tokio::task::JoinHandle<()>,
    }

    impl Receiver {
        async fn start() -> Self {
            let taken = Arc::new(Mutex::new(Vec::new()));
            let accept = Arc::new(AtomicBool::new(true));
            let hang = Arc::new(AtomicBool::new(false));
            let app = axum::Router::new().route(
                "/alerts",
                axum::routing::post({
                    let taken = taken.clone();
                    let accept = accept.clone();
                    let hang = hang.clone();
                    move |body: String| {
                        let taken = taken.clone();
                        let accept = accept.clone();
                        let hang = hang.clone();
                        async move {
                            if !accept.load(Ordering::SeqCst) {
                                return axum::http::StatusCode::SERVICE_UNAVAILABLE;
                            }
                            let body: serde_json::Value =
                                serde_json::from_str(&body).expect("the webhook body is JSON");
                            if hang.load(Ordering::SeqCst) && body["kind"] != "heartbeat" {
                                std::future::pending::<()>().await;
                            }
                            taken.lock().unwrap().push(body);
                            axum::http::StatusCode::OK
                        }
                    }
                }),
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}/alerts", listener.local_addr().unwrap());
            let server = tokio::spawn(async move {
                let _ = axum::serve(listener, app).await;
            });
            Self {
                url,
                taken,
                accept,
                hang,
                server,
            }
        }

        fn accept(&self, accept: bool) {
            self.accept.store(accept, Ordering::SeqCst);
        }

        fn hang(&self, hang: bool) {
            self.hang.store(hang, Ordering::SeqCst);
        }

        /// Every `firing` and `resolved` taken so far, without the heartbeats.
        fn alerts(&self) -> Vec<serde_json::Value> {
            self.taken
                .lock()
                .unwrap()
                .iter()
                .filter(|body| body["kind"] != "heartbeat")
                .cloned()
                .collect()
        }

        fn heartbeats(&self) -> usize {
            self.taken
                .lock()
                .unwrap()
                .iter()
                .filter(|body| body["kind"] == "heartbeat")
                .count()
        }
    }

    impl Drop for Receiver {
        fn drop(&mut self) {
            self.server.abort();
        }
    }

    fn notifier_for(receiver: &Receiver, metrics: &Metrics) -> Notifier {
        Notifier::new(
            Config {
                targets: Targets {
                    webhook: Some(receiver.url.clone()),
                    ..Default::default()
                },
                rules: Rules::default(),
            },
            "cell-1",
            metrics.clone(),
        )
        .with_timing(quick())
    }

    fn stuck(subject: &str) -> Alert {
        Alert {
            rule: "stuck",
            subject: subject.into(),
            message: "has been NotReady for 900 s".into(),
        }
    }

    /// A standby that becomes the leader announces what is already firing.
    ///
    /// A standby observes every pass for its gauge, so when it took over, an
    /// alert that had been active all along was no transition at all and
    /// nobody was told — and whatever its predecessor had not got out was
    /// gone with the predecessor.
    #[tokio::test]
    async fn a_standby_that_becomes_the_leader_announces_what_is_already_firing() {
        let receiver = Receiver::start().await;
        let metrics = Metrics::new();
        let mut n = notifier_for(&receiver, &metrics);
        let x = stuck("projects/p1/instances/i1");

        n.observe(vec![x.clone()], false).await;
        tokio::time::sleep(SETTLE).await;
        assert!(receiver.alerts().is_empty(), "a standby delivered");

        n.observe(vec![x.clone()], true).await;
        eventually("the new leader announces the active alert", WITHIN, || {
            !receiver.alerts().is_empty()
        })
        .await;
        let taken = receiver.alerts();
        assert_eq!(
            taken.len(),
            1,
            "the new leader did not announce exactly the one active alert: {taken:?}"
        );
        assert_eq!(taken[0]["kind"], "firing");
        assert_eq!(taken[0]["subject"], "projects/p1/instances/i1");
        assert_eq!(taken[0]["replay"], true);
        assert_eq!(taken[0]["fingerprint"], fingerprint("cell-1", &x));

        // Once announced, it is not announced again while it stands.
        n.observe(vec![x.clone()], true).await;
        tokio::time::sleep(SETTLE).await;
        assert_eq!(receiver.alerts().len(), 1, "a standing alert was repeated");

        // And when it goes, it resolves once, as an ordinary transition.
        n.observe(vec![], true).await;
        eventually("the resolution arrives", WITHIN, || {
            receiver.alerts().len() == 2
        })
        .await;
        let taken = receiver.alerts();
        assert_eq!(taken[1]["kind"], "resolved");
        assert_eq!(taken[1]["replay"], false);
        assert_eq!(taken[1]["fingerprint"], taken[0]["fingerprint"]);
    }

    /// An alert whose delivery failed on the old leader is neither lost in a
    /// failover nor sent again from the old leader's queue: each change of
    /// leader costs one repeat, marked as one, and no more.
    #[tokio::test]
    async fn a_failed_delivery_survives_a_failover_once_and_does_not_flood() {
        let receiver = Receiver::start().await;
        let metrics_a = Metrics::new();
        let metrics_b = Metrics::new();
        let mut a = notifier_for(&receiver, &metrics_a);
        let mut b = notifier_for(&receiver, &metrics_b);
        let x = stuck("projects/p1/volumes/v1");

        // "a" leads and the receiver refuses; "b" stands by.
        receiver.accept(false);
        a.observe(vec![x.clone()], true).await;
        b.observe(vec![x.clone()], false).await;
        eventually("the old leader keeps the refused alert", WITHIN, || {
            waiting(&metrics_a, "webhook") == 1.0
        })
        .await;

        // Failover while the condition persists; then the receiver recovers.
        a.observe(vec![x.clone()], false).await;
        eventually("the old leader drops its queue", WITHIN, || {
            waiting(&metrics_a, "webhook") == 0.0
        })
        .await;
        receiver.accept(true);
        b.observe(vec![x.clone()], true).await;
        eventually("the new leader announces it", WITHIN, || {
            !receiver.alerts().is_empty()
        })
        .await;
        let taken = receiver.alerts();
        assert_eq!(taken.len(), 1, "{taken:?}");
        assert_eq!(taken[0]["kind"], "firing");
        assert_eq!(taken[0]["replay"], true);

        // Further passes on both sides add nothing.
        a.observe(vec![x.clone()], false).await;
        b.observe(vec![x.clone()], true).await;
        tokio::time::sleep(SETTLE).await;
        assert_eq!(receiver.alerts().len(), 1, "the receiver was flooded");

        // Back again: one more repeat for the second failover, still with the
        // same fingerprint — and not the stale entry the old queue held.
        b.observe(vec![x.clone()], false).await;
        a.observe(vec![x.clone()], true).await;
        eventually("the second failover repeats it", WITHIN, || {
            receiver.alerts().len() >= 2
        })
        .await;
        tokio::time::sleep(SETTLE).await;
        let taken = receiver.alerts();
        assert_eq!(taken.len(), 2, "{taken:?}");
        assert_eq!(taken[1]["replay"], true);
        assert_eq!(taken[1]["fingerprint"], taken[0]["fingerprint"]);
    }

    /// An alert that resolved between the old leader's last pass and the new
    /// leader's first is still resolved: the predecessor may have announced
    /// it, and nobody else will ever say it is over.
    #[tokio::test]
    async fn a_new_leader_resolves_what_went_away_during_the_handover() {
        let receiver = Receiver::start().await;
        let metrics = Metrics::new();
        let mut n = notifier_for(&receiver, &metrics);
        let x = stuck("projects/p1/instances/i1");

        n.observe(vec![x.clone()], false).await;
        n.observe(vec![], true).await;
        eventually("the resolution arrives", WITHIN, || {
            !receiver.alerts().is_empty()
        })
        .await;
        let taken = receiver.alerts();
        assert_eq!(taken.len(), 1, "{taken:?}");
        assert_eq!(taken[0]["kind"], "resolved");
        assert_eq!(taken[0]["replay"], true);
        assert_eq!(taken[0]["fingerprint"], fingerprint("cell-1", &x));
    }

    /// A lease lost and won back between two passes reads as leading on both,
    /// so only the caller can say it happened. When it does, the queue from
    /// before is dropped and what is firing is announced again — once.
    #[tokio::test]
    async fn leadership_lost_and_won_back_between_passes_is_a_new_term() {
        let receiver = Receiver::start().await;
        let metrics = Metrics::new();
        let mut n = notifier_for(&receiver, &metrics);
        let x = stuck("projects/p1/instances/i1");

        receiver.accept(false);
        n.observe(vec![x.clone()], true).await;
        eventually("the refused alert is kept", WITHIN, || {
            waiting(&metrics, "webhook") == 1.0
        })
        .await;

        n.leadership_changed();
        eventually(
            "the queue from the old term survived a change of leadership",
            WITHIN,
            || waiting(&metrics, "webhook") == 0.0,
        )
        .await;

        receiver.accept(true);
        n.observe(vec![x.clone()], true).await;
        eventually("the new term announces it", WITHIN, || {
            !receiver.alerts().is_empty()
        })
        .await;
        tokio::time::sleep(SETTLE).await;
        let taken = receiver.alerts();
        assert_eq!(taken.len(), 1, "{taken:?}");
        assert_eq!(taken[0]["replay"], true);
    }

    /// A webhook that takes connections and never answers an alert, with its
    /// queue full: the pass does not wait for it, the heartbeat keeps going,
    /// a working mail target keeps working, and a fresh critical alert
    /// reaches that mail within one attempt. Before, all of it queued behind
    /// the backlog, one full timeout per entry — over an hour.
    #[tokio::test]
    async fn a_target_that_never_answers_holds_up_nothing_else() {
        let receiver = Receiver::start().await;
        receiver.hang(true);
        let (directory, sendmail) = mail_fixture("healthy", "cat >> \"${0}.out\"");
        let metrics = Metrics::new();
        let timing = Timing {
            attempt: Duration::from_millis(500),
            beat_every: Duration::from_millis(100),
            ..quick()
        };
        let mut n = Notifier::new(
            Config {
                targets: Targets {
                    webhook: Some(receiver.url.clone()),
                    mail_to: vec!["noc@example.invalid".into()],
                    mail_from: "velstra@example.invalid".into(),
                    sendmail: sendmail.clone(),
                },
                rules: Rules::default(),
            },
            "cell-1",
            metrics.clone(),
        )
        .with_timing(timing);

        // A full queue's worth, all at once.
        let mut current: Vec<Alert> = (0..dispatch::MOST_UNDELIVERED)
            .map(|i| stuck(&format!("projects/p1/instances/i{i}")))
            .collect();
        let started = std::time::Instant::now();
        n.observe(current.clone(), true).await;
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "the pass waited for delivery: {:?}",
            started.elapsed()
        );
        eventually(
            "the mail took the whole backlog",
            Duration::from_secs(120),
            || mailed(&sendmail).matches("Subject:").count() >= dispatch::MOST_UNDELIVERED,
        )
        .await;
        assert_eq!(
            waiting(&metrics, "webhook"),
            dispatch::MOST_UNDELIVERED as f64,
            "the hanging webhook's queue is not the backlog"
        );
        // The last mail is written before its entry leaves the queue.
        eventually("the mail queue is empty", WITHIN, || {
            waiting(&metrics, "mail") == 0.0
        })
        .await;

        // The heartbeat goes out on its own timer, backlog or not.
        let before = receiver.heartbeats();
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(
            receiver.heartbeats() >= before + 3,
            "heartbeats stalled behind the backlog: {} in a second",
            receiver.heartbeats() - before
        );

        // A fresh critical alert reaches the working target within one attempt.
        current.push(Alert {
            rule: "node-silent",
            subject: "nodes/hv-9".into(),
            message: "hv-9 has not reported".into(),
        });
        let started = std::time::Instant::now();
        n.observe(current.clone(), true).await;
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "the pass waited for delivery: {:?}",
            started.elapsed()
        );
        eventually(
            "the fresh critical alert reached the working target",
            timing.attempt,
            || mailed(&sendmail).contains("FIRING CRITICAL node-silent nodes/hv-9"),
        )
        .await;

        // And the hanging target's queue stays bounded.
        current.extend((0..88).map(|i| stuck(&format!("projects/p1/volumes/v{i}"))));
        n.observe(current, true).await;
        eventually("the hanging target's queue is bounded", WITHIN, || {
            waiting(&metrics, "webhook") == dispatch::MOST_UNDELIVERED as f64
        })
        .await;
        assert!(receiver.alerts().is_empty());

        // No sendmail still running when its directory goes.
        eventually("the mail drained", Duration::from_secs(120), || {
            waiting(&metrics, "mail") == 0.0
        })
        .await;
        drop(n);
        std::fs::remove_dir_all(directory).unwrap();
    }

    /// One target failing does not make the other hear the same thing again:
    /// each target keeps its own record of what it took. The failing one gets
    /// everything once it recovers, `firing` before `resolved`.
    #[tokio::test]
    async fn one_failing_target_does_not_make_the_other_hear_it_twice() {
        let receiver = Receiver::start().await;
        let (directory, sendmail) = mail_fixture(
            "flaky",
            "[ -e \"${0}.fail\" ] && exit 1\ncat >> \"${0}.out\"",
        );
        let failing = sendmail.with_extension("fail");
        std::fs::write(&failing, "").unwrap();
        let metrics = Metrics::new();
        let mut n = Notifier::new(
            Config {
                targets: Targets {
                    webhook: Some(receiver.url.clone()),
                    mail_to: vec!["noc@example.invalid".into()],
                    mail_from: "velstra@example.invalid".into(),
                    sendmail: sendmail.clone(),
                },
                rules: Rules::default(),
            },
            "cell-1",
            metrics.clone(),
        )
        .with_timing(quick());
        let x = stuck("projects/p1/instances/i1");

        n.observe(vec![x.clone()], true).await;
        n.observe(vec![], true).await;
        eventually("the webhook took both", WITHIN, || {
            receiver.alerts().len() == 2
        })
        .await;
        eventually("the mail was tried three times", WITHIN, || {
            deliveries(&metrics, "mail", "failed") >= 3.0
        })
        .await;
        let taken = receiver.alerts();
        assert_eq!(
            taken.len(),
            2,
            "the webhook heard it again because the mail failed: {taken:?}"
        );
        assert_eq!(taken[0]["kind"], "firing");
        assert_eq!(taken[1]["kind"], "resolved");
        assert_eq!(waiting(&metrics, "mail"), 2.0);

        std::fs::remove_file(&failing).unwrap();
        eventually("the mail caught up", WITHIN, || {
            mailed(&sendmail).matches("Subject:").count() >= 2
        })
        .await;
        let out = mailed(&sendmail);
        let firing = out.find("FIRING WARNING stuck").expect("the firing mail");
        let resolved = out
            .find("RESOLVED WARNING stuck")
            .expect("the resolved mail");
        assert!(
            firing < resolved,
            "the mail heard it resolve before it fired"
        );
        tokio::time::sleep(SETTLE).await;
        assert_eq!(receiver.alerts().len(), 2, "the webhook heard it twice");

        eventually("the mail drained", WITHIN, || {
            waiting(&metrics, "mail") == 0.0
        })
        .await;
        drop(n);
        std::fs::remove_dir_all(directory).unwrap();
    }

    /// The fingerprint names the problem, not the sentence or the moment: the
    /// same cell, rule and subject give the same one, anything else differs.
    #[test]
    fn the_fingerprint_names_the_problem_and_nothing_else() {
        let x = stuck("projects/p1/instances/i1");
        let later = Alert {
            message: "has been NotReady for 1800 s".into(),
            ..x.clone()
        };
        assert_eq!(fingerprint("cell-1", &x), fingerprint("cell-1", &later));
        assert_eq!(fingerprint("cell-1", &x).len(), 64);
        assert_ne!(fingerprint("cell-1", &x), fingerprint("cell-2", &x));
        assert_ne!(
            fingerprint("cell-1", &x),
            fingerprint("cell-1", &stuck("projects/p1/instances/i2"))
        );
        assert_ne!(
            fingerprint("cell-1", &x),
            fingerprint(
                "cell-1",
                &Alert {
                    rule: "node-silent",
                    ..x.clone()
                }
            )
        );
    }

    /// A node whose wires lead nowhere says so. It is the shape that looks like
    /// a working cell and is not: guests get an address, a gateway that answers
    /// nothing, and no way off their own machine — and until this fired,
    /// nothing anywhere named the setting that caused it.
    #[test]
    fn a_node_with_a_bare_tap_says_its_guests_have_nowhere_to_go() {
        let mut bare = node("quiet-wire", 30, NOW.0 - 1_000);
        bare.status.datapath = "tap".into();
        let mut carried = node("on-a-fabric", 30, NOW.0 - 1_000);
        carried.status.datapath = "fabric".into();
        let mut gateway = node("holds-the-gateway", 30, NOW.0 - 1_000);
        gateway.status.datapath = "local-network".into();
        // An older agent reports nothing at all, and an empty answer is not a
        // claim that the wires lead nowhere.
        let silent_about_it = node("older-agent", 30, NOW.0 - 1_000);

        let alerts = evaluate(
            &[bare, carried, gateway, silent_about_it],
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            &Rules::default(),
            NOW,
        );
        let named: Vec<&str> = alerts
            .iter()
            .filter(|a| a.rule == "node-wires-nowhere")
            .map(|a| a.subject.as_str())
            .collect();
        assert_eq!(named, vec!["nodes/quiet-wire"], "{alerts:?}");
        assert!(
            alerts[0].message.contains("VELSTRA_LOCAL_NETWORK"),
            "the alert does not name the setting that fixes it: {}",
            alerts[0].message
        );
    }

    #[test]
    fn a_node_that_cannot_filter_is_named_with_what_it_says() {
        let saying = |name: &str, status: ConditionStatus| {
            let mut node = node(name, 30, NOW.0 - 1_000);
            let said = Condition::new(GUESTS_FILTERED, status, "NotWritten", "nft is missing", 1);
            node.status.conditions.push(said);
            node
        };
        let nodes = [
            saying("broken", ConditionStatus::False),
            saying("fine", ConditionStatus::True),
            node("older-agent", 30, NOW.0 - 1_000),
        ];
        let alerts = evaluate(&nodes, &[], &[], &[], &[], &[], &[], &Rules::default(), NOW);
        assert_eq!(alerts.len(), 1, "{alerts:?}");
        assert_eq!(alerts[0].rule, "node-cannot-filter");
        assert_eq!(alerts[0].subject, "nodes/broken");
        assert!(alerts[0].message.contains("nft is missing (NotWritten)"));
    }

    #[test]
    fn a_disk_that_a_move_has_left_is_an_alert_while_it_is_there() {
        let guest = "projects/p1/instances/i1".to_string();
        for (left, fires) in [(None, 0), (Some(vec![]), 0), (Some(vec![guest]), 1)] {
            let mut node = node("a", 30, NOW.0 - 1_000);
            node.status.old_disks = left;
            let nodes = [node];
            let alerts = evaluate(&nodes, &[], &[], &[], &[], &[], &[], &Rules::default(), NOW);
            assert_eq!(alerts.len(), fires, "{alerts:?}");
            for alert in alerts {
                assert_eq!(alert.rule, "old-disk-left");
                assert!(alert.message.contains("projects/p1/instances/i1"));
            }
        }
    }

    #[test]
    fn a_disk_that_is_out_of_place_is_named_with_its_guest() {
        let what = "projects/p1/instances/i1 has projects/p1/volumes/v1 open at /srv/x";
        let saying = |name: &str, status: ConditionStatus| {
            let mut node = node(name, 30, NOW.0 - 1_000);
            let said = Condition::new(DISKS_IN_PLACE, status, "WrongPlace", what, 1);
            node.status.conditions.push(said);
            node
        };
        let nodes = [
            saying("one", ConditionStatus::False),
            saying("fine", ConditionStatus::True),
        ];
        let alerts = evaluate(&nodes, &[], &[], &[], &[], &[], &[], &Rules::default(), NOW);
        assert_eq!(alerts.len(), 1, "{alerts:?}");
        assert_eq!(alerts[0].rule, "disk-out-of-place");
        assert_eq!(alerts[0].severity(), Severity::Critical);
        assert_eq!(alerts[0].subject, "nodes/one");
        assert!(alerts[0].message.contains(what), "{}", alerts[0].message);
    }

    /// A machine somebody declared out of service does not page anybody for
    /// being out of service. An operator who filed a window and pulled the
    /// power got paged for doing exactly what they said they would — which is
    /// how a team learns to ignore the pager.
    #[tokio::test]
    async fn a_node_in_a_declared_window_does_not_page() {
        let nodes = [node("quiet", 30, NOW.0 - 120_000)];
        let window = velstra_cloud_model::maintenance::WindowView {
            name: "maintenance-windows/w1".into(),
            node: "quiet".into(),
            starts_at: Timestamp(NOW.0 - 600_000),
            minutes: 60,
            drain: false,
            note: "memory swap".into(),
        };
        assert!(
            evaluate(
                &nodes,
                &[],
                &[],
                &[],
                &[],
                &[],
                std::slice::from_ref(&window),
                &Rules::default(),
                NOW
            )
            .is_empty(),
            "declared work paged somebody"
        );

        // And a window that has closed suppresses nothing: the machine is
        // supposed to be back.
        let over = velstra_cloud_model::maintenance::WindowView {
            minutes: 1,
            ..window
        };
        assert_eq!(
            evaluate(
                &nodes,
                &[],
                &[],
                &[],
                &[],
                &[],
                &[over],
                &Rules::default(),
                NOW
            )
            .len(),
            1,
            "a window that had ended was still suppressing the alert"
        );
    }

    /// Two rungs, decided in one table, and every rule is in it. The table is
    /// also what the gauge iterates, so a rule missing from it would fire and
    /// deliver while reading as zero on the dashboard.
    #[test]
    fn every_rule_has_a_severity_and_the_loud_ones_are_loud() {
        assert_eq!(severity_of("node-silent"), Severity::Critical);
        assert_eq!(severity_of("ceph-osd-down"), Severity::Critical);
        assert_eq!(severity_of("volume-attached-twice"), Severity::Critical);
        assert_eq!(severity_of("pool-nearly-full"), Severity::Warning);
        // A rule nobody classified is quiet, not loud: an unclassified rule
        // that woke somebody at three in the morning would be the last time
        // anybody trusted the field.
        assert_eq!(severity_of("something-new"), Severity::Warning);

        // Every rule the evaluator can produce is in the table. Collected from
        // the rules themselves rather than typed out again, because a second
        // list is a second list to forget.
        let mut produced: Vec<&str> = Vec::new();
        for health in ["HEALTH_ERR", "HEALTH_WARN"] {
            let mut cluster: velstra_cloud_model::ceph::CephCluster = Resource::new(
                velstra_cloud_model::meta::Meta::new(
                    velstra_cloud_model::meta::ResourceName::parse("ceph-clusters/lab").unwrap(),
                    velstra_cloud_model::meta::Placement::new("eu", "cell-1"),
                ),
                Default::default(),
                Default::default(),
            );
            cluster.status.seen = velstra_cloud_model::ceph::CephSeen {
                health: health.into(),
                osds: vec![velstra_cloud_model::ceph::OsdSeen {
                    id: 1,
                    host: "hv-2".into(),
                    up: false,
                    r#in: true,
                    ..Default::default()
                }],
                used_bytes: 900,
                total_bytes: 1000,
                ..Default::default()
            };
            for a in evaluate(
                &[],
                &[],
                &[],
                &[cluster],
                &[],
                &[],
                &[],
                &Rules::default(),
                NOW,
            ) {
                produced.push(a.rule);
            }
        }
        for a in evaluate(
            &[node("quiet", 30, NOW.0 - 120_000)],
            &[pool("p", 100, 95)],
            &[],
            &[],
            &[],
            &[],
            &[],
            &Rules::default(),
            NOW,
        ) {
            produced.push(a.rule);
        }
        for rule in produced {
            assert!(
                RULES.iter().any(|(name, _)| *name == rule),
                "{rule} fires and is not in the severity table"
            );
        }
    }

    /// Several rules put the elapsed time in their message, so a set of whole
    /// alerts changed on every pass: the same condition resolved and fired
    /// again every five minutes, for ever. An on-call reading that cannot tell
    /// a new problem from an old one.
    #[tokio::test]
    async fn a_standing_problem_fires_once_however_its_sentence_changes() {
        let metrics = Metrics::new();
        let mut notifier = Notifier::new(Config::default(), "cell-1", metrics.clone());
        let first = Alert {
            rule: "stuck",
            subject: "projects/p1/instances/i1".into(),
            message: "has been NotReady for 60 s".into(),
        };
        let later = Alert {
            rule: "stuck",
            subject: "projects/p1/instances/i1".into(),
            message: "has been NotReady for 360 s".into(),
        };

        let opened = notifier.observe(vec![first], false).await;
        assert_eq!(opened.fired.len(), 1);
        let again = notifier.observe(vec![later], false).await;
        assert!(
            again.fired.is_empty(),
            "the same problem fired twice: {:?}",
            again.fired
        );
        assert!(
            again.resolved.is_empty(),
            "the same problem resolved while still true"
        );

        // And when it really goes, it resolves once.
        let gone = notifier.observe(vec![], false).await;
        assert_eq!(gone.resolved.len(), 1);
    }

    /// A provider running Ceph got no page for a down disk, a degraded
    /// placement group or a cluster in HEALTH_ERR — the states where a
    /// tenant's data is one more failure from being gone. They found out by
    /// somebody opening the console.
    #[test]
    fn ceph_says_what_is_wrong_and_the_cell_hears_it() {
        use velstra_cloud_model::ceph::{CephSeen, CephWarning, OsdSeen};
        let mut cluster: velstra_cloud_model::ceph::CephCluster = Resource::new(
            velstra_cloud_model::meta::Meta::new(
                velstra_cloud_model::meta::ResourceName::parse("ceph-clusters/lab").unwrap(),
                velstra_cloud_model::meta::Placement::new("eu", "cell-1"),
            ),
            Default::default(),
            Default::default(),
        );
        cluster.status.seen = CephSeen {
            health: "HEALTH_WARN".into(),
            warnings: vec![CephWarning {
                code: "POOL_NO_REDUNDANCY".into(),
                severity: "HEALTH_WARN".into(),
                message: "2 pool(s) have no replicas configured".into(),
            }],
            osds: vec![
                OsdSeen {
                    id: 0,
                    host: "hv-1".into(),
                    up: true,
                    r#in: true,
                    ..Default::default()
                },
                OsdSeen {
                    id: 1,
                    host: "hv-2".into(),
                    up: false,
                    r#in: true,
                    ..Default::default()
                },
            ],
            used_bytes: 900,
            total_bytes: 1000,
            ..Default::default()
        };

        let fired = evaluate(
            &[],
            &[],
            &[],
            &[cluster],
            &[],
            &[],
            &[],
            &Rules::default(),
            NOW,
        );
        let rules: Vec<&str> = fired.iter().map(|a| a.rule).collect();
        assert!(rules.contains(&"ceph-warning"), "{rules:?}");
        assert!(rules.contains(&"ceph-osd-down"), "{rules:?}");
        assert!(rules.contains(&"ceph-nearly-full"), "{rules:?}");
        assert!(
            fired
                .iter()
                .any(|a| a.message.contains("POOL_NO_REDUNDANCY")),
            "the alert does not carry what Ceph said: {fired:?}"
        );

        // A healthy cluster is quiet.
        let mut ok: velstra_cloud_model::ceph::CephCluster = Resource::new(
            velstra_cloud_model::meta::Meta::new(
                velstra_cloud_model::meta::ResourceName::parse("ceph-clusters/lab").unwrap(),
                velstra_cloud_model::meta::Placement::new("eu", "cell-1"),
            ),
            Default::default(),
            Default::default(),
        );
        ok.status.seen = CephSeen {
            health: "HEALTH_OK".into(),
            osds: vec![OsdSeen {
                id: 0,
                host: "hv-1".into(),
                up: true,
                r#in: true,
                ..Default::default()
            }],
            used_bytes: 1,
            total_bytes: 1000,
            ..Default::default()
        };
        let quiet = evaluate(&[], &[], &[], &[ok], &[], &[], &[], &Rules::default(), NOW);
        assert!(
            quiet.is_empty(),
            "a healthy cluster woke somebody up: {quiet:?}"
        );
    }

    #[test]
    fn an_object_nobody_can_read_is_one_alert_that_names_it() {
        let object = |kind, name: &str| Unreadable {
            kind,
            name: name.into(),
        };
        let found = for_unreadable(&[
            object("instances", "projects/p1/instances/i1"),
            object("nodes", "nodes/a"),
        ]);
        assert_eq!(found.len(), 2);
        assert!(found.iter().all(|a| a.rule == "object-unreadable"));
        assert!(RULES.iter().any(|(rule, _)| *rule == found[0].rule));
        assert_eq!(found[0].subject, "projects/p1/instances/i1");
        assert!(found[0].message.contains("of project p1"), "{found:?}");
        assert!(found[0].message.contains("instances"));
        assert_eq!(found[1].subject, "nodes/a");
        assert!(!found[1].message.contains("of project"), "{found:?}");
    }

    /// A pool object whose agent was never started is a black hole: volumes
    /// created on it wait for ever and volumes deleted from it keep their
    /// release finalizer for ever, because the thing that would remove it does
    /// not exist. Before this rule the only way to learn that was to delete a
    /// volume and watch nothing happen.
    #[test]
    fn a_pool_nobody_reports_on_says_so_rather_than_swallowing_volumes() {
        // Capacity zero, which is what an unserviced pool reports — and which
        // the fullness rule skips, so this pool used to produce no alert at
        // all.
        let never = [unwatched_pool("ceph", 0, 0)];
        let alerts = evaluate(&[], &never, &[], &[], &[], &[], &[], &Rules::default(), NOW);
        assert_eq!(alerts.len(), 1, "{alerts:?}");
        assert_eq!(alerts[0].rule, "pool-unwatched");
        assert_eq!(alerts[0].subject, "pools/ceph");
        assert!(
            alerts[0].message.contains("finalizer"),
            "it did not say what actually goes wrong: {}",
            alerts[0].message
        );

        // An agent that reported and stopped is the other half, and reads
        // differently on purpose: the volumes are still there and still
        // readable, and what stopped is managing them.
        let mut stopped = unwatched_pool("local", 100, 10);
        stopped.status.last_heartbeat = Timestamp(NOW.0 - 900_000);
        let alerts = evaluate(
            &[],
            std::slice::from_ref(&stopped),
            &[],
            &[],
            &[],
            &[],
            &[],
            &Rules::default(),
            NOW,
        );
        assert_eq!(alerts.len(), 1, "{alerts:?}");
        assert_eq!(alerts[0].rule, "pool-unwatched");
        assert!(
            alerts[0].message.contains("still readable"),
            "{}",
            alerts[0].message
        );

        // A pool being deleted is not a pool to complain about: its agent
        // going away is the expected end of it.
        let mut going = unwatched_pool("old", 0, 0);
        going.meta.deleted_at = Some(NOW);
        assert!(
            evaluate(
                &[],
                std::slice::from_ref(&going),
                &[],
                &[],
                &[],
                &[],
                &[],
                &Rules::default(),
                NOW
            )
            .is_empty()
        );
    }

    #[test]
    fn a_pool_at_the_threshold_fires_and_one_below_does_not() {
        let pools = [
            pool("full", 100, 80),
            pool("fine", 100, 79),
            pool("unsized", 0, 0),
        ];
        let alerts = evaluate(&[], &pools, &[], &[], &[], &[], &[], &Rules::default(), NOW);
        assert_eq!(alerts.len(), 1);
        assert_eq!(alerts[0].subject, "pools/full");
        assert!(alerts[0].message.contains("80 %"));
        let strict = Rules {
            pool_full_percent: 50,
            ..Rules::default()
        };
        assert_eq!(
            evaluate(&[], &pools, &[], &[], &[], &[], &[], &strict, NOW).len(),
            2
        );
    }

    #[test]
    fn an_exhausted_quota_names_the_dimension_and_an_unlimited_one_never_fires() {
        let projects = [
            project("tight", 2, 2),
            project("roomy", 2, 1),
            project("free", 0, 9),
        ];
        let alerts = evaluate(
            &[],
            &[],
            &projects,
            &[],
            &[],
            &[],
            &[],
            &Rules::default(),
            NOW,
        );
        assert_eq!(alerts.len(), 1, "{alerts:?}");
        assert_eq!(alerts[0].subject, "projects/tight");
        assert!(alerts[0].message.contains("instances (2 of 2)"));
    }

    #[test]
    fn an_object_diverged_long_enough_is_stuck() {
        let divergent = [
            Divergent {
                name: "projects/p/instances/old".into(),
                reason: DivergenceReason::Unconverged,
                age_seconds: 1_000,
                explained: true,
            },
            Divergent {
                name: "projects/p/instances/young".into(),
                reason: DivergenceReason::Unconverged,
                age_seconds: 10,
                explained: true,
            },
        ];
        let alerts = evaluate(
            &[],
            &[],
            &[],
            &[],
            &[],
            &divergent,
            &[],
            &Rules::default(),
            NOW,
        );
        assert_eq!(alerts.len(), 1);
        assert_eq!(alerts[0].rule, "stuck");
        assert_eq!(alerts[0].subject, "projects/p/instances/old");
        assert!(
            alerts[0].message.contains("conditions say why"),
            "{}",
            alerts[0].message
        );
    }

    /// **An object that has said nothing is not told to explain itself.**
    ///
    /// The stuck alert sent an operator to read "the object's conditions",
    /// which is right for an object that has reported something and wrong for
    /// one that has reported nothing at all. Found on a live cell: a backup and
    /// a router, both at `observedGeneration: 0` with an empty condition list,
    /// because nothing in that cell serves either kind — and the only thing the
    /// platform ever said about them was this alert, pointing at an empty
    /// place.
    #[test]
    fn an_object_that_has_never_reported_is_not_sent_to_read_its_conditions() {
        let divergent = [Divergent {
            name: "projects/p/routers/r1".into(),
            reason: DivergenceReason::Unconverged,
            age_seconds: 1_000,
            explained: false,
        }];
        let alerts = evaluate(
            &[],
            &[],
            &[],
            &[],
            &[],
            &divergent,
            &[],
            &Rules::default(),
            NOW,
        );
        assert_eq!(alerts.len(), 1, "{alerts:?}");
        let said = &alerts[0].message;
        assert!(!said.contains("conditions say why"), "{said}");
        assert!(said.contains("said nothing at all"), "{said}");
        // And it names what to go and look at, which is the thing that serves
        // this kind — not the object, which is the part that is fine.
        assert!(said.contains("routers"), "{said}");
    }

    #[tokio::test]
    async fn the_notifier_reports_only_what_changed_and_keeps_the_gauge_current() {
        let metrics = Metrics::new();
        let mut n = Notifier::new(Config::default(), "c", metrics.clone());
        let a = Alert {
            rule: "stuck",
            subject: "x".into(),
            message: "m".into(),
        };
        let b = Alert {
            rule: "pool-nearly-full",
            subject: "y".into(),
            message: "m".into(),
        };
        let first = n.observe(vec![a.clone(), b.clone()], false).await;
        assert_eq!(first.fired, vec![b.clone(), a.clone()]);
        assert!(first.resolved.is_empty());
        assert_eq!(
            metrics.get(FIRING, &[("rule", "stuck"), ("severity", "warning")]),
            Some(1.0)
        );

        let second = n.observe(vec![a.clone()], false).await;
        assert!(second.fired.is_empty());
        assert_eq!(second.resolved, vec![b.clone()]);
        assert_eq!(
            metrics.get(
                FIRING,
                &[("rule", "pool-nearly-full"), ("severity", "warning")]
            ),
            Some(0.0)
        );

        let third = n.observe(vec![a.clone()], false).await;
        assert_eq!(third, Transitions::default());
    }

    #[test]
    fn the_mail_is_one_message_with_the_cell_and_the_rule_in_its_subject() {
        let targets = Targets {
            webhook: None,
            mail_to: vec!["noc@example.org".into()],
            mail_from: "velstra@example.org".into(),
            sendmail: "/usr/sbin/sendmail".into(),
        };
        let alert = Alert {
            rule: "node-silent",
            subject: "nodes/hv-2".into(),
            message: "hv-2 has not reported".into(),
        };
        let body = mail_body(&targets, "cell-1", "firing", &alert, false);
        assert!(body.starts_with("From: velstra@example.org\r\nTo: noc@example.org\r\n"));
        // The severity is in the subject, because a mail client sorts and
        // filters on the subject and nothing else.
        assert!(
            body.contains(
                "Subject: [velstra cell-1] FIRING CRITICAL node-silent nodes/hv-2\r\n\r\n"
            )
        );
        assert!(body.ends_with("hv-2 has not reported\r\n"));

        // A repeat after a change of leader says it is one.
        let repeated = mail_body(&targets, "cell-1", "firing", &alert, true);
        assert!(repeated.contains("hv-2 has not reported\r\n\r\nRepeated because"));
        assert!(repeated.ends_with("may already have said this.\r\n"));
    }
}
