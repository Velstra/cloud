//! Moves this controller has asked for and that their destination does not take.
//!
//! The scheduler's arithmetic is not the whole truth: a machine may refuse a guest for a
//! reason only it can see. The guest runs on, and the node is not emptied, for as long as
//! the move is open. So it is deleted after a while. Once both nodes have said that
//! nothing has moved, the guest is offered to the other machines.

use std::{collections::BTreeMap, sync::Mutex};

use tracing::{info, warn};
use velstra_cloud_model::{
    access::Writer,
    handover::{is_open, nothing_was_sent},
    meta::{ConditionStatus, Timestamp, condition},
    migration::Migration,
    resources::{Instance, InstanceState},
};
use velstra_cloud_store::{StoreError, typed::TypedError};

use super::{EvacuationController, WHO};
use crate::Result;

/// How long a destination may go on refusing. What it lacks may come with its next pass.
pub(super) const GIVEN_UP_AFTER_MS: u64 = 10 * 60 * 1000;
/// How long it is passed over for that guest afterwards.
const PASSED_OVER_FOR_MS: u64 = 60 * 60 * 1000;

/// Who has refused whom, and when. Kept by this process alone: another one asks once
/// more and learns it again.
#[derive(Default)]
pub(super) struct Refused(Mutex<BTreeMap<(String, String), Timestamp>>);

impl Refused {
    fn remember(&self, guest: &str, node: &str, now: Timestamp) {
        let mut all = self.0.lock().expect("never poisoned");
        all.retain(|_, at| now.0.saturating_sub(at.0) < PASSED_OVER_FOR_MS);
        all.insert((guest.to_string(), node.to_string()), now);
    }

    pub(super) fn has_refused(&self, guest: &str, node: &str, now: Timestamp) -> bool {
        let all = self.0.lock().expect("never poisoned");
        let at = all.get(&(guest.to_string(), node.to_string()));
        at.is_some_and(|at| now.0.saturating_sub(at.0) < PASSED_OVER_FOR_MS)
    }
}

/// Whether this controller asked for it. Somebody else's move is theirs to give up.
fn is_ours(migration: &Migration, guest: &Instance, here: &str) -> bool {
    let Some(first) = super::first_name(guest, here) else {
        return false;
    };
    let name = migration.meta.name.to_string();
    migration.source() == here
        && name
            .strip_prefix(&first)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('-'))
}

/// Whether the destination says no, has done so for long enough, and nothing has begun.
fn is_refused(migration: &Migration, guest: &Instance, now: Timestamp) -> bool {
    let long_ago = |at: Timestamp| now.0.saturating_sub(at.0) >= GIVEN_UP_AFTER_MS;
    let says_no = condition(&migration.status.conditions, "HostActions")
        .is_some_and(|c| c.status == ConditionStatus::False);
    says_no
        && long_ago(migration.meta.created_at)
        && guest.status.state == InstanceState::Running
        && migration.status.receiver_url.is_none()
        && nothing_was_sent(migration, guest)
}

impl EvacuationController {
    /// Delete the moves off this node that are refused.
    pub(super) async fn give_up_what_is_refused(
        &self,
        here: &str,
        all: &[Migration],
        guests: &[&Instance],
        now: Timestamp,
    ) -> Result<()> {
        let open = all.iter().filter(|m| is_open(m) && !m.meta.is_deleting());
        for migration in open {
            let name = migration.guest();
            let is_over = guests.iter().any(|guest| {
                guest.meta.name.to_string() == name
                    && is_ours(migration, guest, here)
                    && is_refused(migration, guest, now)
            });
            if !is_over {
                continue;
            }
            let mut next = migration.clone();
            next.meta.deleted_at = Some(now);
            let who = Writer::controller(WHO);
            let at = &migration.meta.name;
            match self.migrations.update(&next, &who).await {
                Ok(_) | Err(TypedError::Store(StoreError::Missing { .. })) => {}
                // It says something else by now. The next pass reads what.
                Err(TypedError::Store(StoreError::Conflict { .. })) => {
                    warn!(migration = %at, "not given up: it has just changed");
                    continue;
                }
                Err(e) => return Err(e.into()),
            }
            let to = migration.destination();
            info!(node = %here, instance = %name, refused_by = %to, migration = %at,
                "a guest is offered to another node: this one did not take it");
            self.refused.remember(name, to, now);
        }
        Ok(())
    }
}
