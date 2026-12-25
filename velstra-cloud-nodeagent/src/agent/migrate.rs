//! Moving a guest, from a node's side of it.
//!
//! A node is on exactly one side of any migration and the two sides do
//! different things, so this file is two functions and not one:
//!
//! * [`Agent::destination_pass`] runs where `spec.to_node` is this node. The
//!   destination **owns the migration's status** — it is the party with
//!   something to report about the object — so this is where `receiver_url`,
//!   `receiver_ready` and `transferred_mib` are written, and they are written
//!   from what the machine says right now rather than from what was started.
//! * [`Agent::source_pass`] runs where `spec.from_node` is this node. The source
//!   **never writes the migration's status**; it owns the *instance's*, which is
//!   the only thing it has to say — and the one moment it says something new is
//!   when the guest is no longer here.
//!
//! The order is not ours to choose. Both hypervisors require the receiving side
//! to be listening before the sending side may send, which is why the
//! destination acts first and why [`reconcile_source`] refuses to send on a URL
//! that is merely *published* rather than confirmed listening.
//!
//! Three things live here rather than in the model, because all three are
//! observations about this machine and the model is pure:
//!
//! 1. A `Send` is skipped while a transfer of that guest is already under way.
//!    `reconcile_source` asks for a send on every pass until the guest is gone,
//!    which is right — the ask does not change — but obeying it twice would put
//!    a second `ch-remote` on top of the first while a large guest copies.
//! 2. A `Cancel` is skipped when there is no transfer to cancel, so a migration
//!    that has been abandoned stops costing anything on the very next pass.
//! 3. What "the guest is not here any more" *means*. It is the same observation
//!    whether the guest left, whether its VMM died, or whether it was never
//!    started here, and the source has nothing else to go on. The three are told
//!    apart by what this node last reported on the instance — which lives on the
//!    object rather than in this process, so a restarted agent reads the same
//!    answer — and where they cannot be told apart, this node does the thing
//!    that cannot produce two copies of a live guest: it starts nothing while a
//!    migration of it is open, and says so on the instance.

use std::collections::{BTreeMap, BTreeSet};

use velstra_cloud_model::{
    meta::set_condition,
    migration::{
        DestinationAction, Migration, MigrationMode, SourceAction, reconcile_destination,
        reconcile_source,
    },
    references::stranger_in,
    resources::{Instance, InstanceState},
};

use super::{
    Agent, Ownership, Pass, Undone,
    status::{fetching_condition, host_condition},
};
use crate::host::{HostState, Transfer};

/// What this node did as the source of a migration, for the instance pass to
/// finish saying.
///
/// The source cannot report on the migration object at all, so everything it
/// has to say goes on the instance — including why a transfer would not start.
/// That is the object an operator is looking at anyway.
#[derive(Debug, Default)]
pub(super) struct Moving {
    /// Instances this node no longer holds because they have been moved away.
    ///
    /// The one signal that completes a handover, and the reason it is a set
    /// computed here rather than a flag anywhere: the instance pass must not
    /// act on these — not start them, and above all not claim them back once
    /// the status says nobody owns them — it must only report, once, that this
    /// node has let go.
    pub released: BTreeSet<String>,
    /// Instances that are not on this machine while a migration of them is
    /// open, and that this node must therefore leave alone.
    ///
    /// This is the safe half of an ambiguity the source cannot resolve on its
    /// own: "the guest is not here" is the same observation whether it left or
    /// whether its VMM died. Starting it would be the more expensive mistake by
    /// far — a second copy of a guest that may well be running on the
    /// destination — so while a migration of it is open, this node starts
    /// nothing and says why on the object.
    pub stalled: BTreeSet<String>,
    /// Why a transfer could not be started, per instance.
    pub trouble: BTreeMap<String, String>,
    pub progress: BTreeMap<String, String>,
}

impl Agent {
    // ---- the source ------------------------------------------------------

    /// Send the guests this node is being asked to give up.
    ///
    /// Runs *before* the instance pass, and that order matters twice over: a
    /// successful send takes the guest off this machine, and an instance pass
    /// that ran first would have seen a running guest and reported it as still
    /// here; one that ran after without knowing about the migration would see
    /// a missing guest and start it again — a second copy of a guest that is
    /// now running somewhere else.
    /// Leave alone every instance a transfer is bringing *here*.
    ///
    /// The mirror of [`Moving::stalled`] on the receiving side, and it was
    /// missing. Once the source has let go, the destination claims the instance
    /// — and the instance pass then sees a guest that should be running and is
    /// not, and starts one. On one machine that collides with the outgoing VMM's
    /// unit name and fails loudly, which is how this was found; on two machines
    /// it is a **second copy of a live guest writing the same disk**, which is
    /// the worst thing this platform could do.
    ///
    /// The guard lifts by itself in both directions: once the guest is here,
    /// `host.vms` has it and nothing is stalled; once the migration is
    /// abandoned, it is deleting and no longer holds anything back.
    pub(super) fn freeze_arrivals(
        &self,
        migrations: &[Migration],
        host: &HostState,
        moving: &mut Moving,
    ) {
        for migration in migrations {
            if migration.spec.to_node != self.config.node
                || migration.meta.is_deleting()
                || migration.status.completed_at.is_some()
            {
                continue;
            }
            // A cold move is not an arrival: nothing is coming over a wire, and
            // starting the guest here *is* the move. Freezing it would be
            // freezing the one action that completes the migration, for ever.
            //
            // Safe for the same reason the freeze is safe for the others, and
            // by the same mechanism: the source does not let go until the guest
            // is no longer running there, and this node is not handed the
            // instance until it has. So by the time anything here would start
            // it, the guest is already stopped on the source.
            if migration.spec.mode == MigrationMode::Reboot {
                continue;
            }
            let name = migration.spec.instance.clone();
            if host.vms.contains_key(&name) {
                // It has arrived. This node runs it like any other guest.
                continue;
            }
            moving.trouble.insert(
                name.clone(),
                "a transfer is bringing this guest to this node; it will not be started here \
                 until that transfer lands or the migration is abandoned"
                    .to_string(),
            );
            moving.stalled.insert(name);
        }
    }

    pub(super) async fn source_pass(
        &self,
        cell: &super::CellView,
        host: &HostState,
        pass: &mut Pass,
    ) -> Moving {
        let mut moving = Moving::default();
        let migrations = &cell.migrations;
        self.disk_copies.lock().unwrap().retain(|uid, task| {
            let keep = migrations
                .iter()
                .any(|m| m.meta.uid == *uid && !m.meta.is_deleting());
            if !keep {
                task.abort();
            }
            keep
        });
        for migration in migrations {
            if cell.is_stale(migration) {
                continue;
            }
            // A cold move leaves a private root-disk copy behind on its source.
            // Keep that copy until the destination has recorded completion, so
            // an interrupted handover can still recover here. After the receipt,
            // reclaim it only if this node no longer owns or runs the guest.
            if migration.spec.from_node == self.config.node
                && migration.spec.mode == MigrationMode::Reboot
                && !self.config.shared_state
                && migration.status.completed_at.is_some()
                && host.disks.contains(&migration.spec.instance)
                && !host
                    .vms
                    .get(&migration.spec.instance)
                    .is_some_and(|vm| vm.state == InstanceState::Running)
                && let Ok(Some(current)) = self.cell.instance(&migration.spec.instance).await
                && current
                    .status
                    .node
                    .as_deref()
                    .is_some_and(|node| node != self.config.node)
                && current.spec.node.as_deref() != Some(self.config.node.as_str())
            {
                match self.vmm.delete(&migration.spec.instance).await {
                    Ok(()) => pass.actions += 1,
                    Err(error) => {
                        tracing::warn!(instance = %migration.spec.instance, %error, "could not reclaim migrated source disk");
                        pass.failures += 1;
                    }
                }
            }
            if migration.spec.from_node != self.config.node
                || migration.spec.to_node == self.config.node
                || migration.status.completed_at.is_some()
            {
                continue;
            }
            let name = migration.spec.instance.clone();
            let current = match self.cell.instance(&name).await {
                Ok(Some(current)) => current,
                Ok(None) => continue,
                // Whose guest this is now cannot be said, so nothing here may
                // start it: it may be running where it was sent.
                Err(e) => {
                    moving.trouble.insert(
                        name.clone(),
                        format!("a transfer of this guest is open and it cannot be read: {e}"),
                    );
                    moving.stalled.insert(name);
                    continue;
                }
            };
            // A reboot on a later host ends earlier migration requests. A
            // restart on this source while the request is still open is a
            // recovery and must be allowed to continue the same migration.
            if current
                .status
                .started_at
                .is_some_and(|at| at > migration.meta.created_at)
                && current.status.node.as_deref() != Some(self.config.node.as_str())
            {
                continue;
            }
            let active = migrations
                .iter()
                .filter(|m| {
                    !m.meta.is_deleting()
                        && m.status.completed_at.is_none()
                        && m.spec.instance == name
                        && m.spec.from_node == self.config.node
                        && (current
                            .status
                            .started_at
                            .is_none_or(|at| at <= m.meta.created_at)
                            || current.status.node.as_deref() == Some(self.config.node.as_str()))
                })
                .count();
            if active > 1 {
                moving.stalled.insert(name.clone());
                moving.trouble.insert(
                    name,
                    "Multiple migration requests target this instance; cancel the duplicates"
                        .into(),
                );
                continue;
            }
            let here = host.vms.contains_key(&name);
            let running_here = host
                .vms
                .get(&name)
                .map(|vm| vm.state == InstanceState::Running)
                .unwrap_or(false);
            let failed_here = host
                .vms
                .get(&name)
                .is_some_and(|vm| vm.state == InstanceState::Failed);

            // A failed VMM is still positive evidence that the guest is on
            // this source. In particular, QEMU may be alive after its QMP
            // socket pathname was lost: it cannot be managed or migrated, but
            // it has not arrived on the destination either. Let the ordinary
            // instance reconciliation restart that known-local guest first.
            // Treating it like an absent guest freezes the very repair that
            // would let the migration continue; treating it like a handover
            // would release ownership without ever transferring the guest.
            if failed_here {
                moving.trouble.insert(
                    name,
                    "the source guest failed while migration was pending; it is being restarted automatically"
                        .into(),
                );
                continue;
            }

            // A guest this node reported as running, that is now not running
            // here, is one this node may not start again while a transfer of it
            // is open — **including when it is still here but stopped**, which
            // is exactly what a handed-over guest looks like on the source:
            // Cloud Hypervisor leaves the VMM up with the machine shut down.
            // Read as "wanted Running, reports Stopped", the instance pass
            // starts a fresh guest from the same disk that is by then running on
            // the destination.
            //
            // **While a transfer of this guest is open, this node does not start
            // it.** Not when the guest is gone, and not when it is still here but
            // stopped — which is what a handed-over guest looks like on the
            // source, and what a VMM that exited leaves behind.
            //
            // The invariant that makes this safe rather than merely cautious is
            // `may_migrate`: a migration only exists for an instance that was
            // *running*. So an open migration from this node is proof the guest
            // ran here, and anything other than "running here now" means it has
            // either left or died — and starting it in either case risks a second
            // copy of a guest that is by then on the destination.
            //
            // Every narrower version of this was tried and each failed on a real
            // hypervisor: keyed on the store's reported state, the source's own
            // honest "Stopped" erased the signal; keyed on the VMM still being
            // present, a VMM that exited after the send slipped through.
            if !migration.meta.is_deleting() && !running_here {
                moving.stalled.insert(name.clone());
            }

            if let Some(stranger) = stranger_in(migration) {
                tracing::warn!(migration = %migration.meta.name, %stranger, "this guest is not moved");
                continue;
            }

            // A guest takes its open disks along, by their places.
            let misplaced = cell.misplaced.of(&name);
            for action in reconcile_source(migration, here) {
                let done = match (&action, &misplaced) {
                    (SourceAction::Send { .. }, Some(why)) => Err(why.clone()),
                    _ => self.perform_source(&action, migration, host).await,
                };
                match done {
                    Ok(acted) => pass.actions += usize::from(acted),
                    Err(why) => {
                        // Counted by the instance pass, which is also where it
                        // is reported: this node may not write the migration's
                        // status, and a failure nobody can read is a failure
                        // nobody fixes.
                        tracing::warn!(instance = %name, %why, "this guest could not be moved");
                        moving.trouble.insert(name.clone(), why);
                    }
                }
            }

            // Read the machine again: a send that landed took the guest with
            // it, and the whole handover hangs on noticing that in this pass
            // rather than the next one.
            // "Still here" means **still running here**, not "there is still a
            // VMM". Cloud Hypervisor's source VMM does not exit when a transfer
            // completes: it stays up holding a stopped machine. Read as presence,
            // the source never noticed the handover, never reported letting go,
            // and so `spec.node` never moved and no migration could finish — even
            // with the guest already running on the destination.
            let still_here = match self.vmm.observe().await {
                Ok(fresh) => {
                    if let Some(why) = fresh.migration_failures.get(&name) {
                        moving.trouble.insert(name.clone(), why.clone());
                    }
                    fresh.sending.contains(&name)
                        || fresh
                            .vms
                            .get(&name)
                            .map(|vm| vm.state == InstanceState::Running)
                            .unwrap_or(false)
                }
                Err(e) => {
                    tracing::error!(error = %e, "could not re-read this machine after sending");
                    pass.failures += 1;
                    true
                }
            };
            if still_here || migration.meta.is_deleting() {
                continue;
            }

            // The guest is not on this machine. What that *means* depends on
            // what this node last said about it, which is on the object rather
            // than in this process — and is the difference between a guest that
            // has been handed over and one that was never started here.
            // Through the cell, not off a store handle: under `--api` that
            // handle is a placeholder and answers "no such object", which reads
            // here as "this node has already let go" — the moment a migration
            // exists, before the guest has moved anywhere.
            //
            // Nor does a read that fails say it. Whether this node has let go is
            // then open, and it goes on holding what it holds.
            let stored = match self.cell.instance(&name).await {
                Ok(stored) => stored,
                Err(e) => {
                    moving.trouble.insert(
                        name.clone(),
                        format!(
                            "the guest is not running here any more and it cannot be read: {e}"
                        ),
                    );
                    continue;
                }
            };
            let owner = stored.as_ref().and_then(|i| i.status.node.clone());

            match owner.as_deref() {
                // This node has already let go. There is nothing left to say —
                // and, more to the point, nothing left to claim back: the
                // instance is on its way to the destination and a node that
                // picked it up again here would be racing the guest it just
                // sent away.
                None => {
                    moving.released.insert(name);
                    continue;
                }
                // Still ours, and the guest is not running here. That is all this
                // node needs, and reading the *reported state* as well was what
                // stopped it: the pass that notices the guest is gone also reports
                // it, and the next pass then read its own honest report as "it was
                // never running here" and let go of nothing, for ever.
                //
                // `may_migrate` is what makes ownership enough — a migration only
                // exists for an instance that was running — so an open migration
                // plus "ours" plus "not running here" is a guest that has left or
                // died, and both want the same thing from this node: let go, and
                // do not start it again.
                Some(node) if node == self.config.node => {}
                // It was not running here in the first place, so nothing can
                // have been handed over. An ordinary missing guest, and the
                // instance pass deals with it exactly as it always does.
                _ => continue,
            }

            // A completed sender may leave a stopped VMM holding its disks.
            // Close that process before handing storage ownership to another node.
            if let Err(e) = self.vmm.kill(&name).await {
                moving.trouble.insert(name.clone(), e.to_string());
                continue;
            }

            if migration.spec.mode == MigrationMode::Reboot
                && !self.config.shared_state
                && self.config.disk_transfer.is_some()
                && stored
                    .as_ref()
                    .is_some_and(|i| i.spec.boot_volume.is_empty())
            {
                match self.copy_local_root(migration).await {
                    Ok(true) => {}
                    Ok(false) => {
                        moving.progress.insert(
                            name.clone(),
                            "Copying local root disk to the destination".into(),
                        );
                        continue;
                    }
                    Err(why) => {
                        moving.trouble.insert(name.clone(), why);
                        continue;
                    }
                }
            }

            // Release the source's address before the destination advertises it.
            // The VM has stopped and any local disks have been copied already.
            let mut released_ports = true;
            if let Some(instance) = &stored {
                for port in &instance.spec.ports {
                    if let Err(e) = self.datapath.unprogram(port).await {
                        moving.trouble.insert(name.clone(), e.to_string());
                        released_ports = false;
                        break;
                    }
                }
            }
            if !released_ports {
                continue;
            }

            // Not gated on `receiver_ready`. It reads as "is the far end ready to
            // receive", and a transfer that has *completed* turns it back off —
            // the receiver is not listening any more, it is running the guest. So
            // the fast case, where the guest has arrived before anybody looked,
            // is precisely the case the gate refused, and the handover could
            // never finish. What is left is the ambiguity the comment below
            // already names, and it is narrowed the same way.
            {
                // Gone from here while something was listening for it there.
                // That is what a completed transfer looks like from this side,
                // and it is the whole of what "done" means to a source: there
                // is no flag to set and nothing to remember.
                //
                // It is not *proof*. A VMM that died while a receiver happened
                // to be listening looks the same, and the source cannot tell
                // the two apart — the only fact it has is that the guest is not
                // here. The model narrows it as far as it can be narrowed
                // without asking a node about another node: `may_migrate`
                // refuses a migration of anything that is not already running,
                // so this cannot be a guest that never started.
                moving.released.insert(name);
            }
        }
        moving
    }

    async fn copy_local_root(&self, migration: &Migration) -> Result<bool, String> {
        let uid = &migration.meta.uid;
        let finished = {
            let mut tasks = self.disk_copies.lock().unwrap();
            match tasks.get(uid) {
                Some(task) if task.is_finished() => tasks.remove(uid),
                Some(_) => return Ok(false),
                None => None,
            }
        };
        if let Some(task) = finished {
            task.await.map_err(|e| e.to_string())??;
            // Re-read the ask after a long copy; cancellation must not hand over the guest.
            let current = self.cell.migrations().await.map_err(|e| e.to_string())?;
            if !current
                .iter()
                .any(|m| m.meta.uid == *uid && !m.meta.is_deleting() && m.spec == migration.spec)
            {
                return Err("migration changed or was cancelled during disk transfer".into());
            }
            return Ok(true);
        }
        let config = self
            .config
            .disk_transfer
            .clone()
            .ok_or("local disk transfer is not configured")?;
        if !config.peers.contains_key(&migration.spec.to_node) {
            return Err("destination has no configured disk-transfer peer".into());
        }
        let source = self
            .vmm
            .disk_path(&migration.spec.instance)
            .ok_or("local root disk is missing")?;
        let m = migration.clone();
        let task = tokio::spawn(async move {
            config
                .copy(
                    &m.spec.to_node,
                    &m.spec.instance,
                    &m.meta.uid,
                    &source,
                    m.spec.timeout_s,
                )
                .await
                .map_err(|e| e.to_string())
        });
        self.disk_copies.lock().unwrap().insert(uid.clone(), task);
        Ok(false)
    }

    /// Do one thing, and say whether anything was done.
    ///
    /// The distinction is the whole reason for the `bool`: an ask that is
    /// already satisfied costs nothing and must not be *counted* as an action,
    /// or an abandoned migration would report work on every pass forever and a
    /// settled node would never be quiet.
    async fn perform_source(
        &self,
        action: &SourceAction,
        migration: &Migration,
        host: &HostState,
    ) -> Result<bool, String> {
        match action {
            SourceAction::Send {
                instance,
                url,
                mode,
                downtime_ms,
                timeout_s,
                connections,
            } => {
                if host.sending.contains(instance) {
                    // Already going. The ask has not changed and neither has
                    // the answer; a second `send` would be a second transfer of
                    // one guest.
                    return Ok(false);
                }
                if *mode == MigrationMode::Reboot {
                    // A cold move is not a transfer, and the model no longer
                    // asks for one — it asks for `HandOver`. Reaching here at
                    // all would mean sending a guest's memory to a hypervisor
                    // that is not listening for it.
                    return Err(
                        "a reboot migration is not a transfer, and this node will not send one"
                            .to_string(),
                    );
                }
                self.vmm
                    .send(&Transfer {
                        instance: instance.clone(),
                        url: url.clone(),
                        mode: *mode,
                        downtime_ms: *downtime_ms,
                        timeout_s: *timeout_s,
                        connections: *connections,
                    })
                    .await
                    .map(|()| true)
                    .map_err(|e| e.to_string())
            }
            SourceAction::HandOver {
                instance,
                timeout_s,
            } => {
                // Stop it, and let the ordinary handover carry the rest: once
                // the guest is no longer running here this node lets go, and
                // only then does the destination claim and start it. There is
                // no second signal and no flag — the same path a live move
                // takes once its transfer lands.
                if host
                    .vms
                    .get(instance)
                    .is_none_or(|vm| vm.state != InstanceState::Running)
                {
                    // On its way down or already gone. Forgetting the ask here
                    // is what makes a re-opened migration of the same guest ask
                    // again rather than kill it on sight.
                    self.handover_asked.lock().unwrap().remove(instance);
                    return Ok(false);
                }
                // **Asked once, not on every pass.** `stop` is a power button:
                // ACPI, a request, and the guest takes seconds to act on it.
                // Level-triggered and unguarded, this pressed it seven times in
                // three seconds on a real machine — and a guest that ignores
                // the button would have been asked four times a second for ever.
                let now = velstra_cloud_model::meta::Timestamp::now().0;
                let waited = {
                    let mut asked = self.handover_asked.lock().unwrap();
                    match asked.get(instance) {
                        None => {
                            asked.insert(instance.clone(), now);
                            None
                        }
                        Some(at) => Some(now.saturating_sub(*at) / 1000),
                    }
                };
                match waited {
                    None => {
                        tracing::info!(%instance, migration = %migration.meta.name,
                            "stopping this guest so it can be started on the destination");
                        self.vmm
                            .stop(instance)
                            .await
                            .map(|()| true)
                            .map_err(|e| e.to_string())
                    }
                    // Asked, and the guest is still winding down. Nothing to do
                    // and nothing to count.
                    Some(waited) if waited < u64::from(*timeout_s) => Ok(false),
                    // It will not go politely. A cold move has already accepted
                    // an outage, so the honest end is to take the guest down —
                    // a migration that waits for ever on a guest ignoring its
                    // power button is a node that never drains.
                    Some(waited) => {
                        tracing::warn!(%instance, migration = %migration.meta.name, %waited,
                            "this guest did not shut down when asked; taking it down so the \
                             move can finish");
                        self.handover_asked
                            .lock()
                            .unwrap()
                            .insert(instance.clone(), now);
                        self.vmm
                            .kill(instance)
                            .await
                            .map(|()| true)
                            .map_err(|e| e.to_string())
                    }
                }
            }
            SourceAction::Cancel { instance } => {
                if !host.sending.contains(instance) {
                    // Nothing is in flight. Cancelling again every pass would
                    // make an abandoned migration a permanent cost.
                    return Ok(false);
                }
                tracing::info!(%instance, migration = %migration.meta.name, "abandoning a transfer");
                self.vmm
                    .cancel_send(instance)
                    .await
                    .map(|()| true)
                    .map_err(|e| e.to_string())
            }
        }
    }

    /// Say that this node no longer has the guest.
    ///
    /// This is step 3 of the whole dance and the only write in it that changes
    /// who owns an instance. Nothing else here touches the machine: the guest
    /// is running on the destination, and every action an instance pass would
    /// otherwise take — starting it, claiming it back — would be a second copy
    /// of it.
    pub(super) async fn release_instance(&self, stored: &Instance, pass: &mut Pass) {
        let mut next = stored.clone();
        // The one moment ownership is given up. A controller sees this and
        // moves `spec.node`; the destination claims it after that, and not one
        // step earlier.
        next.status.node = None;
        // `Unknown` rather than `Stopped`, because this node has stopped
        // nothing. It is the same word the tear-down path uses for the same
        // situation: this node holds nothing of it and cannot see it.
        next.status.state = InstanceState::Unknown;
        next.status.vmm_pid = None;
        next.status.started_at = None;
        next.status.addresses = Vec::new();
        next.status.observed_generation = stored.meta.generation;
        set_condition(
            &mut next.status.conditions,
            host_condition(&Ok(()), stored.meta.generation),
        );
        self.report(&self.instances, stored, next, pass).await;
    }

    // ---- the destination -------------------------------------------------

    /// Take delivery of the guests this node is being asked to accept.
    ///
    /// Runs after the instance pass, so that on the pass where the guest
    /// arrives and is claimed here, the receiver it arrived through is torn
    /// down in the same sweep rather than the next one.
    pub(super) async fn destination_pass(
        &self,
        taps: &BTreeMap<String, String>,
        cell: &super::CellView,
        seen: &HostState,
        pass: &mut Pass,
    ) {
        let mine: Vec<&Migration> = cell
            .migrations
            .iter()
            .filter(|m| m.spec.to_node == self.config.node && m.status.completed_at.is_none())
            .filter(|m| stranger_in(m).is_none())
            .collect();

        // A receiver with no migration behind it belongs to nobody. It happens
        // whenever a migration is abandoned — the object is deleted outright, so
        // there is no deleting object left for the loop below to act on, and
        // nothing will ever arrive through it. Left alone it holds the guest's
        // whole memory reserved on a machine that will never run it.
        //
        // The fix is not a finalizer that makes deletion wait on this agent. It
        // is the discipline the rest of the crate already follows: look at the
        // machine, compare it with the objects, and close the gap. That also
        // covers the case a finalizer could not — the migration deleted while
        // this agent was down.
        for instance in seen
            .receivers
            .keys()
            .filter(|i| !mine.iter().any(|m| &&m.spec.instance == i))
            // Nor one a migration nobody can read may be sending through.
            .filter(|i| cell.untouchable(i).is_none())
            .cloned()
            .collect::<Vec<_>>()
        {
            tracing::info!(
                %instance,
                "tearing down a receiver no migration asks for any more"
            );
            match self.vmm.tear_down_receiver(&instance).await {
                Ok(()) => pass.actions += 1,
                Err(e) => {
                    tracing::error!(error = %e, %instance, "could not take down an orphaned receiver");
                    pass.failures += 1;
                }
            }
        }

        if mine.is_empty() {
            return;
        }
        // The instance loop has been starting and stopping guests since this
        // pass began, so the picture it started with is out of date. One fresh
        // read for the whole destination half.
        let mut host = match self.vmm.observe().await {
            Ok(host) => host,
            Err(e) => {
                tracing::error!(error = %e, "could not re-read this machine before receiving");
                pass.failures += 1;
                return;
            }
        };

        for migration in mine.into_iter().filter(|m| !cell.is_stale(m)) {
            match self.ownership(
                migration.status.node.as_deref(),
                Some(migration.spec.to_node.as_str()),
            ) {
                Ownership::Mine => {}
                Ownership::Claim => {
                    let me = self.config.node.clone();
                    // Nothing on the machine happens first. A receiver started
                    // before the cell knows which node is running this
                    // migration is a memory reservation nobody can account for.
                    self.claim(
                        &self.migrations,
                        migration,
                        |status| status.node = Some(me),
                        pass,
                    )
                    .await;
                    continue;
                }
                Ownership::Skip => continue,
            }

            let name = migration.spec.instance.clone();
            let instance = match self.cell.instance(&name).await {
                Ok(instance) => instance,
                Err(e) => {
                    tracing::error!(error = %e, instance = %name, "could not read the instance being moved here");
                    pass.failures += 1;
                    continue;
                }
            };
            let actions = reconcile_destination(
                migration,
                instance.as_ref(),
                host.receivers.contains_key(&name),
                // Read from this machine. See `reconcile_destination`: the
                // instance's `status.node` is this node's own claim, not an
                // answer to "is the guest here".
                host.vms.contains_key(&name),
            );

            let mut outcome = Ok(());
            let mut waits = None;
            for action in actions {
                let result = match action {
                    DestinationAction::PrepareReceiver { instance: _, mode } => {
                        self.prepare_to_receive(
                            migration,
                            instance.as_ref(),
                            mode,
                            &host,
                            taps,
                            cell,
                        )
                        .await
                    }
                    DestinationAction::TearDownReceiver { instance } => self
                        .vmm
                        .tear_down_receiver(&instance)
                        .await
                        .map(|()| true)
                        .map_err(Undone::from),
                };
                match result {
                    Ok(acted) => pass.actions += usize::from(acted),
                    Err(Undone::Waits(what)) => {
                        waits = Some(what);
                        break;
                    }
                    Err(Undone::Failed(why)) => {
                        outcome = Err(why);
                        break;
                    }
                }
            }

            // What is reported is what the machine says after all of that —
            // never what `prepare_receiver` returned. The difference matters on
            // the pass where a receiver was started and died again before this
            // line: the URL would be published for something that is not there,
            // and the source would send into nothing.
            let fresh = match self.vmm.observe().await {
                Ok(fresh) => fresh,
                Err(e) => {
                    tracing::error!(error = %e, "could not re-read this machine after preparing to receive");
                    pass.failures += 1;
                    // What it now listens for is not known, so nothing more is taken.
                    return;
                }
            };
            let receiver = fresh.receivers.get(&name);

            let mut next = migration.clone();
            next.status.node = Some(self.config.node.clone());
            next.status.observed_generation = migration.meta.generation;
            if next.status.completed_at.is_none()
                && instance
                    .as_ref()
                    .is_some_and(|i| velstra_cloud_model::migration::arrived(migration, i))
                && fresh
                    .vms
                    .get(&name)
                    .is_some_and(|vm| vm.state == InstanceState::Running)
            {
                next.status.completed_at = Some(velstra_cloud_model::meta::Timestamp::now());
            }
            next.status.receiver_url = receiver.map(|r| r.url.clone());
            next.status.receiver_ready = receiver.is_some();
            // Zero when nothing is listening any more, because that is what
            // this machine can see. Keeping the last number would be a memory,
            // and a memory is the one thing a status may not be — whether the
            // guest arrived is computed from where it runs, not from a count
            // that was left behind.
            next.status.transferred_mib = receiver.map(|r| r.received_mib).unwrap_or(0);
            // Only what this node can say about itself goes in the conditions.
            // Whether the guest has moved is computed by whoever reads the two
            // objects; a node writing it would be writing about a machine it is
            // not.
            let generation = migration.meta.generation;
            let said = match &waits {
                Some(what) => fetching_condition("HostActions", what, generation),
                None => host_condition(&outcome, generation),
            };
            set_condition(&mut next.status.conditions, said);
            if outcome.is_err() {
                pass.failures += 1;
            }
            self.report(&self.migrations, migration, next, pass).await;
            // With this one's receiver in it, whose memory the next one cannot have.
            host = fresh;
        }
    }

    /// Everything that has to be true here before a guest can arrive.
    ///
    /// A receiver on its own is not enough. The guest resumes into its own root
    /// disk and its own taps, by the names its configuration carries, and every
    /// one of them has to already exist on this machine — the transfer carries
    /// memory and device state, not storage and not network. Each step is
    /// skipped when the machine already has it, so a second pass over a
    /// prepared destination does nothing.
    async fn prepare_to_receive(
        &self,
        migration: &Migration,
        instance: Option<&Instance>,
        mode: MigrationMode,
        host: &HostState,
        taps: &BTreeMap<String, String>,
        cell: &super::CellView,
    ) -> Result<bool, Undone> {
        let name = migration.spec.instance.as_str();
        let from_node = migration.spec.from_node.as_str();
        let ports = &cell.ports;
        let Some(instance) = instance else {
            // Not an error on the machine — a thing to wait for, said out loud
            // so nobody has to guess which half is late.
            return Err(format!("{name} is not in this cell's store yet").into());
        };
        if host.vms.contains_key(name) {
            // It is already here: the transfer landed and this node has not yet
            // been given the instance to claim. There is nothing to receive,
            // and a second receiver for a guest that has arrived is what the
            // VMM would refuse anyway.
            return Ok(false);
        }
        if let Some(stranger) = stranger_in(instance) {
            return Err(stranger.to_string().into());
        }
        self.has_memory_for(instance, host, cell).await?;

        let want = cell
            .image(&instance.spec.image)
            .ok()
            .and_then(|i| crate::hostfs::stored_as(&i.digest));
        // Only for a disk that has to be made here. One that is there, on storage
        // both machines mount, is all the guest needs.
        if instance.spec.boot_volume.is_empty()
            && !host.disks.contains(name)
            && !want.is_some_and(|name| host.images.contains(&name))
        {
            // The destination fetches from the registered source, the same way
            // an ordinary pass does. Finding out here that it cannot — before a
            // receiver is opened — is what keeps a half-prepared destination
            // from waiting for a transfer that will never be usable.
            let image = cell.verified_image(&instance.spec.image)?;
            let (source, digest) = (image.source_url.clone(), image.digest.clone());
            self.fetch(&instance.spec.image, &digest, &source).await?;
        }
        if instance.spec.boot_volume.is_empty() && !host.disks.contains(name) {
            let image_format = cell.verified_image(&instance.spec.image)?.format;
            self.vmm
                // A destination makes the same disk from the same image, so it
                // needs the same format — a raw copy of a qcow2 here would land
                // a guest that boots on the source and not on the destination.
                .create_disk(
                    name,
                    instance.spec.root_disk_gib,
                    &instance.spec.image,
                    image_format,
                )
                .await
                .map_err(|e| e.to_string())?;
        }

        // Node-scoped lists still assign these ports to the source; the pass
        // has asked for them by name.
        let mut ports = ports.clone();
        ports.extend(cell.arriving_ports.clone());
        let mut taps = taps.clone();
        for port in &instance.spec.ports {
            if taps.contains_key(port) {
                continue;
            }
            let Some(stored) = ports.get(port) else {
                self.may_wire(cell, &taps, port)?;
                return Err(match cell.unread_ports.contains_key(port) {
                    true => format!("{port} cannot be read"),
                    false => format!("{port} is not in the store yet"),
                }
                .into());
            };
            // The destination resolves the groups itself rather than being told
            // what the source had: membership is a property of the cell, not of
            // the node the guest is leaving.
            let network = cell.network_for(stored)?;
            // A port the guest arrives on as it left: rules nobody can read
            // are a reason to wait, not to begin without them.
            self.may_wire(cell, &taps, port)?;
            let rules = self.rules_to_program(cell, port, &stored.spec)?;
            let tap = self
                .datapath
                .prepare_incoming(port, &stored.spec, network, &rules)
                .await
                .map_err(|e| e.to_string())?;
            taps.insert(port.clone(), tap);
        }
        // With the wires of whoever else was prepared for in this pass: a segment
        // whose tap is not named here is one nobody needs.
        let now = self.datapath.observe().await.map_err(|e| e.to_string())?;
        taps.extend(super::taps_of(&now));
        self.ensure_first_hop(cell, &taps).await;
        // Whoever asked for the move has looked, and knew nothing of another guest
        // that was asked for in the same moment. This node sees both.
        self.has_segments(&instance.spec.ports)?;
        self.all_filtered(cell, &instance.spec.ports, &taps)?;

        // The receiver must describe the same machine as the sender, and the
        // CPU is part of that machine. Read here rather than assumed, so a
        // destination with a different baseline builds a different request —
        // which `may_migrate` has already refused before anything got here.
        // Whatever it already holds, which for a migrating guest is nothing:
        // `may_migrate` refuses a live move of a guest holding hardware, and a
        // reboot migration starts it fresh on the destination.
        let devices = instance.status.devices.clone();
        // And the same root disk. A guest that boots from a volume is one whose
        // disk this machine has to open too — which is the arrangement that
        // makes the move possible at all, since a root disk in a pool does not
        // need both machines to share a filesystem. The attachment controller
        // has already pointed the attachment at this node; if it has not yet,
        // this says so rather than building a receiver with the wrong disk.
        let boot_disk = self.boot_disk_for(instance).await?;
        let cloud_init = self.cloud_init_seed(instance, &ports, &taps, cell)?;
        let request = self.vm_request(
            instance,
            &taps,
            &ports,
            cell.image(&instance.spec.image)
                .map(|i| i.digest.as_str())
                .unwrap_or_default(),
            super::Resolved {
                baseline: self.declared_baseline().await?,
                devices,
                boot_disk,
            },
            cloud_init,
        )?;
        let url = self
            .vmm
            .prepare_receiver(&request, mode)
            .await
            .map_err(|e| e.to_string())?;
        if from_node != self.config.node && url.starts_with("unix:") {
            self.vmm
                .tear_down_receiver(name)
                .await
                .map_err(|e| e.to_string())?;
            return Err(format!(
                "{} has no network migration address; configure one before moving a guest from {}",
                self.config.node, from_node
            )
            .into());
        }
        tracing::info!(instance = %name, %url, "listening for a guest");
        Ok(true)
    }
}
