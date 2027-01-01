//! Ending a cold move whose destination does not answer any more. When and why is
//! [`velstra_cloud_model::giving_up`]'s; here are the two writes, in their order.

use tracing::warn;
use velstra_cloud_model::{
    access::Writer,
    giving_up::{
        GIVEN_UP_LABEL, TOLD_FOR_MS, given_up_at, is_decided, is_possible, is_silent, reason,
    },
    meta::Timestamp,
    migration::Migration,
    resources::{Instance, Node},
};

use super::{MigrationController, WHO};
use crate::Result;

/// How long this controller has to see the silence itself. After the store was away,
/// every node looks silent until it has reported again.
pub(super) const SEEN_SILENT_FOR_MS: u64 = 60 * 1000;

/// Whether the record is still there to say why.
pub(super) fn is_still_told(migration: &Migration, now: Timestamp) -> bool {
    given_up_at(migration).is_some_and(|at| now.0.saturating_sub(at.0) < TOLD_FOR_MS)
}

impl MigrationController {
    /// Give the move up if its destination is silent. `true` when nothing else is to be
    /// done for it now: while the destination is silent, the guest is not assigned to it.
    pub(super) async fn give_up(
        &self,
        name: &str,
        migration: &Migration,
        instance: &Instance,
        now: Timestamp,
    ) -> Result<bool> {
        if is_decided(migration, instance) && !migration.meta.is_deleting() {
            self.end_it(name, migration, now).await?;
            return Ok(true);
        }
        if !is_possible(migration, instance) {
            self.silent.lock().unwrap().remove(name);
            return Ok(false);
        }
        let [from, to] =
            [migration.source(), migration.destination()].map(|node| format!("nodes/{node}"));
        self.wake_me_when(&from, name);
        self.wake_me_when(&to, name);
        if self.is_silent(&to, now).await != Some(true) {
            self.silent.lock().unwrap().remove(name);
            return Ok(false);
        }
        let is_seen_long_enough = {
            let mut silent = self.silent.lock().unwrap();
            let since = *silent.entry(name.to_string()).or_insert(now);
            now.0.saturating_sub(since.0) >= self.sees_silence_for_ms
        };
        // Without its source nobody would start the guest, and a cell in which nobody is
        // heard says nothing about one node.
        if !is_seen_long_enough || self.is_silent(&from, now).await != Some(false) {
            return Ok(true);
        }

        let mut next = instance.clone();
        let uid = migration.meta.uid.clone();
        next.meta.labels.insert(GIVEN_UP_LABEL.to_string(), uid);
        // Refused if the guest was assigned to the destination in between.
        self.instances
            .update(&next, &Writer::controller(WHO))
            .await?;
        self.end_it(name, migration, now).await?;
        Ok(true)
    }

    /// Delete a move that is decided to be given up, and write down that it was.
    async fn end_it(&self, name: &str, migration: &Migration, now: Timestamp) -> Result<()> {
        let mut next = migration.clone();
        let at = now.0.to_string();
        next.meta.labels.insert(GIVEN_UP_LABEL.to_string(), at);
        next.meta.deleted_at = Some(now);
        self.migrations
            .update(&next, &Writer::controller(WHO))
            .await?;
        let why = reason(migration);
        warn!(migration = name, instance = %migration.guest(), %why, "a move is given up");
        self.silent.lock().unwrap().remove(name);
        Ok(())
    }

    /// `None` when the node cannot be read: that says nothing about it.
    async fn is_silent(&self, node: &str, now: Timestamp) -> Option<bool> {
        let read: std::result::Result<Option<Node>, _> = self.nodes.get(node).await;
        match read {
            Ok(node) => Some(is_silent(node.as_ref(), now)),
            Err(error) => {
                warn!(%node, %error, "whether this node answers is not known");
                None
            }
        }
    }
}
