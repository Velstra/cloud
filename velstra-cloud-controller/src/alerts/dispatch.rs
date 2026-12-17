//! Getting a transition out, without the getting-out holding anything else up.
//!
//! Delivery used to happen inside the alert pass: every transition still
//! waiting, then every fresh one, then the heartbeat, one target after the
//! other, each allowed its full timeout. With the webhook down and the queue
//! full that was well over an hour of one pass, and nothing else in it moved —
//! not the fresh critical alert, not the mail that was working fine, not the
//! heartbeat whose absence is the only thing that tells somebody outside that
//! something is wrong, and not the drift gauges computed on the same pass.
//!
//! So the pass only hands transitions over, and delivery runs beside it:
//!
//! - **One worker per target.** The webhook and the mail each keep their own
//!   queue and their own record of what they have taken, so a target that
//!   works is never held up by one that does not, and a transition one target
//!   took is never sent to it again because the other refused it.
//! - **In order, one at a time, per target.** A target's queue is first in,
//!   first out, and only the oldest transition is ever in flight. `firing`
//!   and `resolved` about the same problem share the queue, so they cannot
//!   arrive the wrong way round.
//! - **Backing off.** A target that refused or timed out is not tried again
//!   until a delay has passed, doubling with every failure up to a ceiling. A
//!   dead target costs one timed-out request per delay, not one per queued
//!   transition. Once it answers, the queue drains as fast as it takes them.
//! - **Bounded.** Each queue holds [`MOST_UNDELIVERED`] transitions and drops
//!   the oldest past that, saying so.
//! - **The heartbeat is a timer of its own**, never behind a queue: a webhook
//!   that answers heartbeats but hangs on alerts still shows a live
//!   controller, and a dead one stops the beat.
//! - **Leadership is a term.** Every transition carries the term it was
//!   produced in, and a worker that learns of a newer term drops everything
//!   from older ones, in flight or not. That is how a process that stops
//!   leading stops talking, wherever its queues were.

use std::{collections::VecDeque, future::Future, pin::Pin, time::Duration};

use tokio::{
    sync::{mpsc, watch},
    task::JoinHandle,
    time::{Instant, MissedTickBehavior},
};
use tracing::warn;
use velstra_cloud_model::meta::Timestamp;

use super::{Alert, DELIVERIES, Severity, Targets, WAITING, fingerprint, mail_body, run_sendmail};
use crate::Metrics;

/// How many transitions one target keeps before the oldest are dropped.
///
/// A cell has a few dozen objects that can be wrong at once; this is room for
/// several passes' worth of everything being wrong at the same time as a
/// target being down, which is the case worth surviving.
pub const MOST_UNDELIVERED: usize = 512;

/// How many transitions may be on their way from the pass to one worker. The
/// worker takes them as they come, so this only fills when a single pass hands
/// over more than a queue holds anyway.
const INBOX: usize = 2 * MOST_UNDELIVERED;

/// How long delivery is allowed to take, and how it waits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Timing {
    /// How long one attempt at one target gets, the heartbeat included.
    pub attempt: Duration,
    /// How long a target that failed is left alone before the next attempt,
    /// doubled after every further failure...
    pub backoff: Duration,
    /// ...up to this.
    pub most_backoff: Duration,
    /// How often the leader says it is alive.
    pub beat_every: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            attempt: Duration::from_secs(10),
            backoff: Duration::from_secs(5),
            most_backoff: Duration::from_secs(300),
            beat_every: Duration::from_secs(60),
        }
    }
}

impl Timing {
    /// The wait after `failures` failed attempts in a row.
    fn backoff_after(&self, failures: u32) -> Duration {
        let doubled = self
            .backoff
            .checked_mul(1 << failures.saturating_sub(1).min(16))
            .unwrap_or(self.most_backoff);
        doubled.min(self.most_backoff)
    }
}

/// One transition on its way to a target.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Pending {
    /// `firing` or `resolved`.
    pub kind: &'static str,
    pub alert: Alert,
    /// Sent because this process became the leader, not because the alert
    /// changed: an earlier leader may already have said the same.
    pub replay: bool,
    /// The leadership term it belongs to — see the module note.
    pub term: u64,
}

/// What the pass tells delivery about the process it runs in.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct State {
    /// Whether this process leads, and so whether the heartbeat goes out.
    pub leading: bool,
    /// How many alerts are firing, for the heartbeat.
    pub firing: usize,
    /// Bumped on every change of leadership.
    pub term: u64,
}

/// The workers, and the ends of the channels the pass talks to them through.
/// Dropping it stops them.
pub(super) struct Dispatcher {
    state: watch::Sender<State>,
    inboxes: Vec<(&'static str, mpsc::Sender<Pending>)>,
    tasks: Vec<JoinHandle<()>>,
    metrics: Metrics,
}

impl Dispatcher {
    /// One worker per configured target, and the heartbeat if there is a
    /// webhook to send it to. Needs a tokio runtime.
    pub(super) fn start(
        targets: &Targets,
        cell: &str,
        metrics: &Metrics,
        timing: Timing,
        state: State,
    ) -> Self {
        let (state_tx, state_rx) = watch::channel(state);
        let client = reqwest::Client::builder()
            .timeout(timing.attempt)
            .build()
            .unwrap_or_default();
        let mut workers = Vec::new();
        if let Some(url) = &targets.webhook {
            workers.push(Target::Webhook {
                url: url.clone(),
                cell: cell.to_string(),
                client: client.clone(),
            });
        }
        if !targets.mail_to.is_empty() {
            workers.push(Target::Mail {
                targets: targets.clone(),
                cell: cell.to_string(),
                timeout: timing.attempt,
            });
        }

        let mut inboxes = Vec::new();
        let mut tasks = Vec::new();
        for target in workers {
            let (tx, rx) = mpsc::channel(INBOX);
            inboxes.push((target.name(), tx));
            tasks.push(tokio::spawn(work(
                target,
                rx,
                state_rx.clone(),
                metrics.clone(),
                timing,
            )));
        }
        if let Some(url) = &targets.webhook {
            tasks.push(tokio::spawn(beat(
                url.clone(),
                cell.to_string(),
                client,
                state_rx,
                metrics.clone(),
                timing.beat_every,
            )));
        }
        Self {
            state: state_tx,
            inboxes,
            tasks,
            metrics: metrics.clone(),
        }
    }

    /// Tell every worker and the heartbeat where this process stands.
    pub(super) fn publish(&self, state: State) {
        self.state.send_if_modified(|current| {
            let changed = *current != state;
            *current = state;
            changed
        });
    }

    /// Hand a transition to every target. Never waits: a full inbox drops it
    /// for that target, with a line and a count saying so.
    pub(super) fn send(&self, pending: &Pending) {
        for (name, inbox) in &self.inboxes {
            if inbox.try_send(pending.clone()).is_err() {
                warn!(
                    destination = name,
                    rule = pending.alert.rule,
                    subject = %pending.alert.subject,
                    "the alert target is too far behind to take this transition; dropped"
                );
                self.metrics
                    .count(DELIVERIES, &[("target", name), ("outcome", "dropped")]);
            }
        }
    }
}

impl Drop for Dispatcher {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

/// Somewhere an alert goes.
#[derive(Clone)]
enum Target {
    Webhook {
        url: String,
        cell: String,
        client: reqwest::Client,
    },
    Mail {
        targets: Targets,
        cell: String,
        timeout: Duration,
    },
}

type Attempt = Pin<Box<dyn Future<Output = bool> + Send>>;

impl Target {
    fn name(&self) -> &'static str {
        match self {
            Target::Webhook { .. } => "webhook",
            Target::Mail { .. } => "mail",
        }
    }

    /// One attempt, owning everything it needs, so it can be held in flight
    /// beside the worker's other business and dropped if that business says
    /// so. `true` when the target took it.
    fn attempt(&self, pending: Pending, metrics: Metrics) -> Attempt {
        let target = self.clone();
        Box::pin(async move {
            let outcome = target.deliver(&pending).await;
            metrics.count(
                DELIVERIES,
                &[("target", target.name()), ("outcome", outcome)],
            );
            outcome == "ok"
        })
    }

    async fn deliver(&self, pending: &Pending) -> &'static str {
        let Pending {
            kind,
            alert,
            replay,
            ..
        } = pending;
        match self {
            Target::Webhook { url, cell, client } => {
                let body = serde_json::json!({
                    "kind": kind,
                    "rule": alert.rule,
                    // The one field an on-call rota routes on. Without it every
                    // alert arrived looking the same, and a receiver could only
                    // tell a stopped machine from a pool at 80 % by keeping its
                    // own copy of this table.
                    "severity": alert.severity().as_str(),
                    "subject": alert.subject,
                    "message": alert.message,
                    "cell": cell,
                    "at": Timestamp::now().0,
                    // The same for every message about the same problem, so a
                    // receiver can deduplicate: delivery is at least once, and
                    // a change of leader repeats what is still firing.
                    "fingerprint": fingerprint(cell, alert),
                    // Sent because this process became the leader, not because
                    // the alert changed.
                    "replay": replay,
                });
                let sent = client
                    .post(url)
                    .header("content-type", "application/json")
                    .body(body.to_string())
                    .send()
                    .await;
                match sent {
                    Ok(r) if r.status().is_success() => "ok",
                    Ok(r) => {
                        warn!(status = %r.status(), "the alert webhook refused the message");
                        "refused"
                    }
                    Err(e) => {
                        warn!(error = %e, "the alert webhook could not be reached");
                        "unreachable"
                    }
                }
            }
            Target::Mail {
                targets,
                cell,
                timeout,
            } => {
                let body = mail_body(targets, cell, kind, alert, *replay);
                match run_sendmail(&targets.sendmail, body, *timeout).await {
                    Ok(()) => "ok",
                    Err(e) => {
                        warn!(error = %e, "the alert mail could not be handed to sendmail");
                        "failed"
                    }
                }
            }
        }
    }
}

/// One target's worker: its queue, its one attempt in flight, its backoff.
async fn work(
    target: Target,
    mut inbox: mpsc::Receiver<Pending>,
    mut state: watch::Receiver<State>,
    metrics: Metrics,
    timing: Timing,
) {
    let name = target.name();
    let mut queue: VecDeque<Pending> = VecDeque::new();
    let mut term = state.borrow_and_update().term;
    // Always the attempt at `queue.front()`. Anything that removes the front
    // drops this with it.
    let mut in_flight: Option<Attempt> = None;
    let mut failures: u32 = 0;
    let mut next_attempt = Instant::now();

    loop {
        let idle = in_flight.is_none() && !queue.is_empty();
        tokio::select! {
            // Leadership first: a process that has stopped leading must stop
            // talking before it says anything else.
            biased;
            changed = state.changed() => {
                if changed.is_err() {
                    return;
                }
                let now = state.borrow_and_update().term;
                if now != term {
                    term = now;
                    queue.retain(|pending| pending.term >= term);
                    in_flight = None;
                    failures = 0;
                    next_attempt = Instant::now();
                }
            }
            received = inbox.recv() => {
                let Some(pending) = received else {
                    return;
                };
                if pending.term < term {
                    continue;
                }
                if pending.term > term {
                    // The pass is a term ahead of the state this worker has
                    // read; the state will say the same in a moment.
                    term = pending.term;
                    queue.retain(|queued| queued.term >= term);
                    in_flight = None;
                    failures = 0;
                    next_attempt = Instant::now();
                }
                queue.push_back(pending);
                if queue.len() > MOST_UNDELIVERED {
                    let dropped = queue.len() - MOST_UNDELIVERED;
                    queue.drain(..dropped).for_each(drop);
                    // The front is gone, and the attempt was at the front.
                    in_flight = None;
                    warn!(
                        destination = name,
                        dropped,
                        "the alert target has been unreachable long enough that older \
                         messages are being dropped"
                    );
                }
            }
            delivered = async { in_flight.as_mut().expect("guarded by the precondition").await },
                if in_flight.is_some() =>
            {
                in_flight = None;
                if delivered {
                    queue.pop_front();
                    failures = 0;
                    next_attempt = Instant::now();
                } else {
                    failures = failures.saturating_add(1);
                    next_attempt = Instant::now() + timing.backoff_after(failures);
                }
            }
            () = tokio::time::sleep_until(next_attempt), if idle => {
                if let Some(front) = queue.front() {
                    in_flight = Some(target.attempt(front.clone(), metrics.clone()));
                }
            }
        }
        metrics.set(WAITING, &[("target", name)], queue.len() as f64);
    }
}

/// The dead-man beat: while this process leads, say so on a timer of its
/// own, so that no queue can delay it.
///
/// The webhook only. A heartbeat in somebody's inbox every minute is a
/// heartbeat somebody makes a mail rule for.
async fn beat(
    url: String,
    cell: String,
    client: reqwest::Client,
    mut state: watch::Receiver<State>,
    metrics: Metrics,
    every: Duration,
) {
    let mut ticks = tokio::time::interval(every);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            changed = state.changed() => {
                if changed.is_err() {
                    return;
                }
            }
            _ = ticks.tick() => {
                let State { leading, firing, .. } = *state.borrow();
                if !leading {
                    continue;
                }
                let now = Timestamp::now();
                let body = serde_json::json!({
                    "kind": "heartbeat",
                    "rule": "watchdog",
                    "severity": Severity::Warning.as_str(),
                    "subject": cell,
                    "message": "the alerting controller is running and is the leader; \
                                alert on the absence of this",
                    "cell": cell,
                    "firing": firing,
                    "at": now.0,
                });
                let sent = client
                    .post(&url)
                    .header("content-type", "application/json")
                    .body(body.to_string())
                    .send()
                    .await;
                let outcome = match sent {
                    Ok(r) if r.status().is_success() => "ok",
                    Ok(_) => "refused",
                    Err(_) => "unreachable",
                };
                metrics.count(DELIVERIES, &[("target", "heartbeat"), ("outcome", outcome)]);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_doubles_from_the_first_failure_up_to_the_ceiling() {
        let timing = Timing::default();
        assert_eq!(timing.backoff_after(1), Duration::from_secs(5));
        assert_eq!(timing.backoff_after(2), Duration::from_secs(10));
        assert_eq!(timing.backoff_after(3), Duration::from_secs(20));
        assert_eq!(timing.backoff_after(7), Duration::from_secs(300));
        assert_eq!(timing.backoff_after(u32::MAX), Duration::from_secs(300));
    }
}
