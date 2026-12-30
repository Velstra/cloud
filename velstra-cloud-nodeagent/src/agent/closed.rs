//! The ports that stay closed because Fabric's agent has not confirmed their filter.
//!
//! A guest that is new here starts all the same where its hypervisor leaves such a port
//! as it is. There is no limit to that: the next passes ask again, and open it once the
//! agent answers. A guest on its way here is waited for, see
//! [`FILTER_CONFIRMED_WITHIN_MS`].
//!
//! [`FILTER_CONFIRMED_WITHIN_MS`]: velstra_cloud_model::handover::FILTER_CONFIRMED_WITHIN_MS

use std::{collections::BTreeMap, sync::Mutex};

use velstra_cloud_model::{
    Condition,
    handover::{PORT_NOT_FILTERED, PORTS_FILTERED_CONDITION, filter_condition},
    meta::{ConditionStatus, Timestamp, set_condition},
    migration::Migration,
};

/// A port of a guest that stays closed for now.
pub(super) struct Closed {
    /// It is there, and down.
    pub tap: String,
    pub why: String,
}

/// What this pass has found closed, by port.
#[derive(Default)]
pub(super) struct ClosedPorts(Mutex<BTreeMap<String, String>>);

impl ClosedPorts {
    pub fn forget_all(&self) {
        self.0.lock().expect("never poisoned").clear();
    }

    pub fn note(&self, port: &str, why: &str) {
        let mut closed = self.0.lock().expect("never poisoned");
        closed.insert(port.to_string(), why.to_string());
    }

    pub fn is_empty(&self) -> bool {
        self.0.lock().expect("never poisoned").is_empty()
    }

    /// What such a port says of itself.
    pub fn condition(&self, port: &str, at_generation: u64) -> Option<Condition> {
        let closed = self.0.lock().expect("never poisoned");
        let why = closed.get(port)?;
        let status = ConditionStatus::False;
        Some(Condition::new(
            "Ready",
            status,
            PORT_NOT_FILTERED,
            &format!("it stays closed for now: {why}"),
            at_generation,
        ))
    }
}

/// What a guest that runs on closed ports says, or `None` when all are open.
pub(super) fn runs_without(closed: &BTreeMap<String, Closed>) -> Option<String> {
    let said = closed
        .iter()
        .map(|(port, closed)| format!("{port} stays closed for now: {}", closed.why));
    let said: Vec<String> = said.collect();
    (!said.is_empty()).then(|| said.join("; "))
}

/// Why this node does not listen for a guest yet.
pub(super) enum NotReady {
    /// The filter of this port is not confirmed.
    Unfiltered {
        port: String,
        why: String,
    },
    Failed(String),
}

impl From<String> for NotReady {
    fn from(why: String) -> Self {
        Self::Failed(why)
    }
}

/// Write on a migration what came of preparing for its guest. Only a wait that goes on
/// without a break counts towards its limit.
pub(super) fn say_on_the_migration(
    next: &mut Migration,
    prepared: &Result<bool, NotReady>,
    now: Timestamp,
) {
    if let Err(NotReady::Unfiltered { port, .. }) = prepared {
        let said = filter_condition(next, port, now);
        set_condition(&mut next.status.conditions, said);
        return;
    }
    let conditions = &mut next.status.conditions;
    conditions.retain(|c| c.kind != PORTS_FILTERED_CONDITION || c.status == ConditionStatus::False);
}
