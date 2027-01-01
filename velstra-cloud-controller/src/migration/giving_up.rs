//! Ending a cold move whose destination does not answer any more, or whose disk cannot
//! follow the guest. When and why is [`velstra_cloud_model::giving_up`]'s; here are the
//! two writes, in their order.

use tracing::warn;
use velstra_cloud_model::{
    access::Writer,
    giving_up::{
        GIVEN_UP_LABEL, NOT_SHARING_LABEL, TOLD_FOR_MS, given_up_at, is_decided, is_possible,
        is_refusable, is_silent, node_that_keeps_the_disk, reason,
    },
    meta::{Meta, Timestamp},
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
    /// Give the move up if the root disk cannot follow or the destination is silent. `true`
    /// when nothing else is to be done for it now: while the destination is silent, the
    /// guest is not assigned to it.
    pub(super) async fn give_up(
        &self,
        name: &str,
        migration: &Migration,
        instance: &Instance,
        now: Timestamp,
    ) -> Result<bool> {
        if is_decided(migration, instance) && !migration.meta.is_deleting() {
            let not_sharing = instance.meta.labels.get(NOT_SHARING_LABEL);
            self.end_it(name, migration, not_sharing, now).await?;
            return Ok(true);
        }
        let [from, to] =
            [migration.source(), migration.destination()].map(|node| format!("nodes/{node}"));
        if is_refusable(migration, instance) || is_possible(migration, instance) {
            self.wake_me_when(&from, name);
            self.wake_me_when(&to, name);
        }
        if let Some(node) = self.keeps_the_disk(migration, instance, &from, &to).await {
            self.decide(name, migration, instance, Some(&node), now)
                .await?;
            return Ok(true);
        }
        if !is_possible(migration, instance) {
            self.silent.lock().unwrap().remove(name);
            return Ok(false);
        }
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
        self.decide(name, migration, instance, None, now).await?;
        Ok(true)
    }

    /// The node that is not told that it shares its storage, if the root disk cannot follow
    /// for it and the guest is still the source's. A node that cannot be read, or has never
    /// reported, says nothing.
    async fn keeps_the_disk(
        &self,
        migration: &Migration,
        instance: &Instance,
        from: &str,
        to: &str,
    ) -> Option<String> {
        if !is_refusable(migration, instance) {
            return None;
        }
        let (from, to) = (self.read(from).await.ok()??, self.read(to).await.ok()??);
        let has_reported = |node: &Node| node.status.last_heartbeat != Timestamp::default();
        if !has_reported(&from) || !has_reported(&to) {
            return None;
        }
        let node = node_that_keeps_the_disk(instance, migration.mode(), &from, &to)?;
        Some(node.to_string())
    }

    /// Write on the guest that it is not given away by this move, and why. Then end it.
    async fn decide(
        &self,
        name: &str,
        migration: &Migration,
        instance: &Instance,
        not_sharing: Option<&String>,
        now: Timestamp,
    ) -> Result<()> {
        let mut next = instance.clone();
        let uid = migration.meta.uid.clone();
        next.meta.labels.insert(GIVEN_UP_LABEL.to_string(), uid);
        say_who(&mut next.meta, not_sharing);
        // Refused if the guest was let go, or assigned to the destination, in between.
        self.instances
            .update(&next, &Writer::controller(WHO))
            .await?;
        self.end_it(name, migration, not_sharing, now).await
    }

    /// Delete a move that is decided to be given up, and write down that it was.
    async fn end_it(
        &self,
        name: &str,
        migration: &Migration,
        not_sharing: Option<&String>,
        now: Timestamp,
    ) -> Result<()> {
        let mut next = migration.clone();
        let at = now.0.to_string();
        next.meta.labels.insert(GIVEN_UP_LABEL.to_string(), at);
        say_who(&mut next.meta, not_sharing);
        next.meta.deleted_at = Some(now);
        self.migrations
            .update(&next, &Writer::controller(WHO))
            .await?;
        let (_, why) = reason(&next);
        warn!(migration = name, instance = %migration.guest(), %why, "a move is given up");
        self.silent.lock().unwrap().remove(name);
        Ok(())
    }

    /// `None` when the node cannot be read: that says nothing about it.
    async fn is_silent(&self, node: &str, now: Timestamp) -> Option<bool> {
        let read = self.read(node).await.ok()?;
        Some(is_silent(read.as_ref(), now))
    }

    async fn read(&self, node: &str) -> std::result::Result<Option<Node>, ()> {
        self.nodes.get(node).await.map_err(|error| {
            warn!(%node, %error, "what is with this node is not known");
        })
    }
}

/// The node because of which the disk could not follow, and nothing of an earlier move.
fn say_who(meta: &mut Meta, not_sharing: Option<&String>) {
    let label = NOT_SHARING_LABEL.to_string();
    match not_sharing {
        Some(node) => meta.labels.insert(label, node.clone()),
        None => meta.labels.remove(&label),
    };
}
