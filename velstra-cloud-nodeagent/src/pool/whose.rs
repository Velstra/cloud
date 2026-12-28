//! Asked by name before this pool's storage is changed.
//!
//! A pass works from lists, and a list may be older than what this pool did since. The
//! storage is found by name, and a name can be given again: the volume that a list says
//! is being deleted may be gone, and another one of that name be here. So the object is
//! read itself first, compared by its uid, and what is done follows from what was read.
//!
//! Without an answer nothing is changed, and it is asked again in the next pass.

use velstra_cloud_model::{
    meta::{ConditionStatus, condition},
    resources::{Backup, Resource, Snapshot, Volume},
};

use super::{PoolAgent, RELEASE};
use crate::{agent::Pass, host::Result};

impl PoolAgent {
    pub(super) async fn volume_now(&self, listed: &Volume, pass: &mut Pass) -> Option<Volume> {
        let now = self.cell.volume(&listed.meta.name.to_string()).await;
        let now = the_same(listed, now, pass)?;
        (now.status.pool.as_ref() == Some(&self.config.pool)).then_some(now)
    }

    pub(super) async fn snapshot_now(
        &self,
        listed: &Snapshot,
        pass: &mut Pass,
    ) -> Option<Snapshot> {
        let now = self.cell.snapshot(&listed.meta.name.to_string()).await;
        let now = the_same(listed, now, pass)?;
        (now.status.pool.as_ref() == Some(&self.config.pool)).then_some(now)
    }

    pub(super) async fn backup_now(&self, listed: &Backup, pass: &mut Pass) -> Option<Backup> {
        let now = self.cell.backup(&listed.meta.name.to_string()).await;
        let now = the_same(listed, now, pass)?;
        (now.status.agent.as_ref() == Some(&self.config.pool)).then_some(now)
    }
}

/// The object as it is now, if it is still the one that was listed.
fn the_same<S, T>(
    listed: &Resource<S, T>,
    now: Result<Option<Resource<S, T>>>,
    pass: &mut Pass,
) -> Option<Resource<S, T>> {
    let name = &listed.meta.name;
    match now {
        Ok(Some(now)) if now.meta.uid == listed.meta.uid => Some(now),
        Ok(_) => {
            tracing::warn!(%name,
                "left alone: it is in this pool's list, and the cell says that it is gone or \
                 that another one has its name");
            None
        }
        Err(error) => {
            tracing::warn!(%name, %error, "left alone: could not ask what it is now");
            pass.failures += 1;
            None
        }
    }
}

/// Whether nothing else can be given the name of this object before this pool lets go
/// of it.
///
/// The object stays for as long as its finalizer does, and the controller takes that off
/// only after the pool has said `Released`. So once it was read like this, what is found
/// under its name is its own until this pool says otherwise.
pub(super) fn holds_its_name<S, T>(
    object: &Resource<S, T>,
    conditions: &[velstra_cloud_model::Condition],
) -> bool {
    let is_released =
        condition(conditions, "Released").is_some_and(|c| c.status == ConditionStatus::True);
    object.meta.has_finalizer(RELEASE) && !is_released
}
