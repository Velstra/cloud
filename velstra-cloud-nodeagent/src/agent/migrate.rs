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
//! What each side does, and when, is decided in [`velstra_cloud_model::handover`]
//! from what this machine shows and what the other side has written down. This
//! file looks, acts, and reports. Two rules of it matter here:
//!
//! * "The guest is not here" says nothing about where it is. It is the same
//!   whether the guest left or its hypervisor died, so this node starts nothing
//!   until the destination has said which.
//! * A step that the next one depends on is stored first. The source writes
//!   `Sending` in one pass and sends in a later one, so an agent that is
//!   replaced in between finds out that it may have to ask.

use std::collections::{BTreeMap, BTreeSet};

use velstra_cloud_model::{
    handover::{
        self, DestinationStep, DestinationView, GuestTransfer, ReceiverPhase, SourceStep,
        SourceView, TransferState,
    },
    meta::{Condition, ConditionStatus, Timestamp, set_condition},
    migration::{Migration, MigrationMode, RESTARTED_CONDITION},
    references::stranger_in,
    resources::{DesiredState, Instance, InstanceState},
};

use super::{
    Agent, Ownership, Pass,
    closed::{NotReady, say_on_the_migration},
    power_button::{self, AskedOf},
    root_disk,
    status::host_condition,
    volumes::{self, Receives},
};
use crate::{
    clock::Moment,
    host::{HostError, HostState, Transfer},
    hostfs::unit_slug,
    progress,
};

/// How often one migration is tried. What makes a transfer fail five times in a
/// row does not go away by itself, and every try fills the wire with the whole
/// memory of the guest.
const MAX_SENDS: u32 = 5;
/// Longer than any migration lasts after its last attempt.
const FORGET_SENDS_AFTER: std::time::Duration = std::time::Duration::from_secs(24 * 3600);

/// Why no receiver is opened here, for the operator who has to look at this machine.
fn does_not_answer(migration: &Migration) -> String {
    let (from, to) = (migration.source(), migration.destination());
    format!(
        "a hypervisor of this guest is on {to} and does not answer, so the guest cannot be \
         received there. It is not ended, because a guest may be in it. The guest stays on {from}. \
         Look at it on {to} with `systemctl status 'velstra-*-{}.service'`. Once it has ended, \
         this migration goes on; or delete this migration",
        unit_slug(migration.guest())
    )
}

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
    /// Instances in a live transfer. Nothing is started, stopped or torn down
    /// for them, not even for a guest that is being deleted: until both sides
    /// have said where the guest is, that could be the wrong copy.
    pub transferring: BTreeSet<String>,
    /// What to write down about a transfer, or `None` to clear it.
    pub transfer: BTreeMap<String, Option<GuestTransfer>>,
    /// Why a transfer could not be started, per instance.
    pub trouble: BTreeMap<String, String>,
    pub progress: BTreeMap<String, String>,
}

impl Agent {
    // ---- the source ------------------------------------------------------

    /// Leave alone every instance a transfer is bringing *here*.
    ///
    /// A transfer that is still landing has no guest on this machine yet. Once
    /// the source has let go this node is assigned the instance, and an ordinary
    /// pass would see a guest that should be running and is not, and start it.
    ///
    /// The source lets go only of a guest this node has said it holds, so what
    /// is missing then has died here, and starting it is right. Only a receiver
    /// that is still open keeps the guard up: that is a source from before this
    /// rule, which let go because the guest was no longer there.
    pub(super) fn freeze_arrivals(
        &self,
        migrations: &[Migration],
        instances: &[Instance],
        host: &HostState,
        moving: &mut Moving,
    ) {
        for migration in migrations {
            if migration.destination() != self.config.node
                || migration.status.completed_at.is_some()
                // A cold move brings nothing over a wire. Starting the guest
                // here is the move.
                || !handover::is_transfer(migration)
            {
                continue;
            }
            let name = migration.guest().to_string();
            let silent = host.unanswered.contains(&name);
            if host.vms.contains_key(&name) && !silent {
                // It has arrived. This node runs it like any other guest.
                continue;
            }
            let instance = instances.iter().find(|i| i.meta.name.to_string() == name);
            if handover::was_given(migration, instance) && !host.receivers.contains_key(&name) {
                continue;
            }
            moving.trouble.insert(
                name.clone(),
                "a transfer is bringing this guest to this node; it will not be started here \
                 until that transfer has ended"
                    .to_string(),
            );
            moving.transferring.insert(name);
        }
    }

    /// Give up the guests this node is being asked to give up.
    ///
    /// Runs *before* the instance pass, because it decides which guests that
    /// pass must leave alone.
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
            progress::step(&format!("moving {}", migration.guest()));
            // A cold move leaves a private root-disk copy behind on its source.
            // Keep that copy until the destination has recorded completion, so
            // an interrupted handover can still recover here. After the receipt,
            // reclaim it only if this node no longer owns or runs the guest.
            if migration.source() == self.config.node
                && migration.mode() == MigrationMode::Reboot
                && !self.config.shared_state
                && migration.status.completed_at.is_some()
                && !host
                    .vms
                    .get(migration.guest())
                    .is_some_and(|vm| vm.state == InstanceState::Running)
                && let Ok(Some(_)) = self.vmm.root_disk_gib(migration.guest()).await
                && let Ok(Some(current)) = self.cell.instance(migration.guest()).await
                && current
                    .status
                    .node
                    .as_deref()
                    .is_some_and(|node| node != self.config.node)
                && current.spec.node.as_deref() != Some(self.config.node.as_str())
            {
                match self.vmm.delete(migration.guest()).await {
                    Ok(()) => pass.actions += 1,
                    Err(error) => {
                        tracing::warn!(instance = %migration.guest(), %error, "could not reclaim migrated source disk");
                        pass.failures += 1;
                    }
                }
            }
            if migration.source() != self.config.node
                || migration.destination() == self.config.node
                || migration.status.completed_at.is_some()
            {
                continue;
            }
            let name = migration.guest().to_string();
            let current = match self.cell.instance(&name).await {
                Ok(Some(current)) => current,
                Ok(None) => continue,
                // Not knowing what was last said about the transfer is not knowing
                // whose guest this is, so nothing here may start it: it may be
                // running where it was sent.
                Err(e) => {
                    tracing::error!(error = %e, instance = %name, "could not read the instance being moved away");
                    pass.failures += 1;
                    moving.trouble.insert(
                        name.clone(),
                        format!("a transfer of this guest is open and it cannot be read: {e}"),
                    );
                    if handover::is_transfer(migration) {
                        moving.transferring.insert(name.clone());
                    }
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
                        && m.status.receiver_state != handover::ReceiverState::Closed
                        && m.guest() == name
                        && m.source() == self.config.node
                        && (current
                            .status
                            .started_at
                            .is_none_or(|at| at <= m.meta.created_at)
                            || current.status.node.as_deref() == Some(self.config.node.as_str()))
                })
                .count();
            // One that has begun is taken to its end first.
            let begun = handover::unsettled(&current);
            if active > 1 && begun.is_none() {
                moving.stalled.insert(name.clone());
                moving.trouble.insert(
                    name,
                    "Multiple migration requests target this instance; cancel the duplicates"
                        .into(),
                );
                continue;
            }
            if handover::is_transfer(migration) {
                self.give_up_live(migration, cell, &current, host, &mut moving, pass)
                    .await;
                continue;
            }
            if begun.is_some() {
                // A cold move stops the guest here, and it may be on its way.
                continue;
            }
            if handover::is_of_another_project(migration) {
                tracing::warn!(migration = %migration.meta.name, instance = %name,
                    "this guest is not moved: the migration is another project's");
                continue;
            }
            if handover::waits_for_the_destination(migration, &current)
                || handover::destination_is_out(migration)
            {
                // Until then, or for good, it is a guest like any other.
                continue;
            }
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
            //
            // The same for one whose hypervisor does not say whether it has a
            // guest: that is no word of its end.
            //
            // One that was asked to stop for this move has not failed. Its
            // hypervisor goes silent a moment before its process ends, and may
            // leave its socket behind.
            let is_unsaid = !running_here && host.unanswered.contains(&name);
            let asked = self.handover_asked.lock().unwrap().get(&name).cloned();
            let asked = asked
                .filter(|asked| asked.is_for(&migration.meta.uid) && !migration.meta.is_deleting());
            match asked {
                Some(asked) if is_unsaid => {
                    let now = Timestamp::now().0;
                    if !asked.is_time_up(migration.spec.timeout_s, now) {
                        moving.stalled.insert(name);
                        continue;
                    }
                }
                None if failed_here || is_unsaid => {
                    let why = match failed_here {
                        true => {
                            "the source guest failed while migration was pending; it is being \
                             restarted automatically"
                        }
                        false => {
                            "the hypervisor of the source guest does not say whether it still has \
                             it; the guest is moved once that is known"
                        }
                    };
                    moving.trouble.insert(name, why.into());
                    continue;
                }
                _ => {}
            }

            // The destination would start it from the volume, without what is
            // written at the other place.
            if running_here && let Some(why) = cell.misplaced.keeps_here(&current) {
                moving.trouble.insert(name, why);
                continue;
            }
            // Nor would it find a volume there that only this node reaches.
            if running_here
                && !migration.meta.is_deleting()
                && let Err(why) = self.its_volumes_reach(migration, &current).await
            {
                moving.trouble.insert(name, why);
                continue;
            }

            // Nor its own disk, if the storage there is another one. That counts for one
            // that is off as well, as long as this node has not let it go.
            let is_ours = current.status.node.as_deref() == Some(self.config.node.as_str());
            if (running_here || is_ours) && !migration.meta.is_deleting() {
                match self.has_its_root_disk_there(migration, &current).await {
                    Ok(true) => {}
                    // Until the destination has looked, it is a guest like any other.
                    Ok(false) if !root_disk::has_looked(migration) => continue,
                    Ok(false) => {
                        moving
                            .trouble
                            .insert(name, root_disk::is_another(migration));
                        continue;
                    }
                    Err(why) => {
                        if !running_here {
                            moving.stalled.insert(name.clone());
                        }
                        moving.trouble.insert(name, why);
                        continue;
                    }
                }
            }

            // While a cold move is open, a guest that is not running here is one
            // this node has stopped for it, and not one to start again. An open
            // migration is proof that the guest ran here: `may_migrate` refuses
            // one of a guest that does not.
            if !migration.meta.is_deleting() && !running_here {
                moving.stalled.insert(name.clone());
            }

            if !migration.meta.is_deleting() {
                match self.stop_for_a_cold_move(migration, host).await {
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

            // Read the machine again: the guest may have stopped by now. "Still
            // here" means still running, not that a VMM is left.
            let still_here = match self.look().await {
                Ok(fresh) => fresh
                    .vms
                    .get(&name)
                    .is_some_and(|vm| vm.state == InstanceState::Running),
                Err(e) => {
                    tracing::error!(error = %e, "could not re-read this machine after stopping a guest");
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

            if migration.mode() == MigrationMode::Reboot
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
            if let Some(instance) = &stored
                && let Err(why) = self.release_wires(instance).await
            {
                moving.trouble.insert(name.clone(), why);
                continue;
            }
            moving.released.insert(name);
        }
        self.forget_settled_transfers(migrations, &cell.instances, host, &mut moving);
        self.forget_sends(cell, host);
        moving
    }

    /// The source's half of a live migration. The decision is the model's; this
    /// says what this machine shows, does it, and leaves what has to be written
    /// down to the instance pass, so that the instance's status has one writer
    /// and one write per pass.
    async fn give_up_live(
        &self,
        migration: &Migration,
        cell: &super::CellView,
        current: &Instance,
        host: &HostState,
        moving: &mut Moving,
        pass: &mut Pass,
    ) {
        let name = migration.guest().to_string();
        let me = self.config.node.as_str();
        match current.status.node.as_deref() {
            Some(holder) if holder == me => {}
            Some(_) => return,
            None => {
                // Let go. Still assigned here until a controller has moved the
                // assignment, and claiming it back would be starting it again.
                if current.spec.node.as_deref() == Some(me)
                    && !handover::destination_is_out(migration)
                {
                    moving.released.insert(name);
                }
                return;
            }
        }
        let to = migration.destination();
        let seen = SourceView {
            running: host.runs(&name),
            sending: host.sending.contains(&name),
            unclear: host.unanswered.contains(&name),
        };
        let now = Timestamp::now();
        let step = handover::source_step(migration, current, seen, now);
        if step == SourceStep::Nothing {
            return;
        }
        if let Some(earlier) = handover::owed_to(migration, current, &cell.migrations) {
            // What is written on the instance answers that one, and there is
            // room for one answer.
            moving
                .progress
                .insert(name, format!("Waiting until {} is gone", earlier.meta.name));
            return;
        }
        // A guest takes its open disks along, by their places.
        let mut tied = cell.misplaced.keeps_here(current);
        if tied.is_none() && matches!(step, SourceStep::Announce | SourceStep::Send) {
            let has_begun = step == SourceStep::Send;
            let ready = self.has_its_volumes_there(migration, current, host, has_begun);
            tied = ready.await.err();
        }
        if step == SourceStep::Announce && tied.is_none() {
            tied = match self.has_its_root_disk_there(migration, current).await {
                Ok(true) => None,
                Ok(false) => Some(root_disk::is_another(migration)),
                Err(why) => Some(why),
            };
        }
        if step == SourceStep::Announce
            && let Some(why) = tied
        {
            moving.trouble.insert(name, why);
            return;
        }
        moving.transferring.insert(name.clone());
        let before = current
            .status
            .transfer
            .as_ref()
            .filter(|t| t.migration == migration.meta.uid);
        let say = match step {
            SourceStep::Announce => Some(TransferState::Sending),
            SourceStep::Watch if before.is_none() => Some(TransferState::Sending),
            SourceStep::Ask => Some(TransferState::Gone),
            SourceStep::Stay => Some(TransferState::Stayed),
            _ => None,
        };
        // Since when it has been so, not since when it was last looked at.
        if let Some(state) = say
            && before.is_none_or(|t| t.state != state)
        {
            let said = GuestTransfer {
                migration: migration.meta.uid.clone(),
                state,
                since: now,
            };
            moving.transfer.insert(name.clone(), Some(said));
        }
        // Somebody waits for this node to act, and it may not yet.
        let held_up = || {
            if !current.meta.is_deleting() && current.spec.desired_state != DesiredState::Stopped {
                return Ok(());
            }
            Err(format!(
                "this guest is being moved to {to} and is not stopped before {to} has said \
                 whether it arrived. If {to} is gone for good, turn it off and confirm that on \
                 the node; see {}",
                migration.meta.name
            ))
        };
        let failure = || match host.migration_failures.get(&name) {
            Some(why) => Err(why.clone()),
            None => Ok(()),
        };
        let result = match step {
            SourceStep::Nothing | SourceStep::Announce => Ok(()),
            SourceStep::Send => match tied {
                Some(why) => Err(why),
                None => match self.send_live(migration, current, seen, pass).await {
                    Ok(()) => failure(),
                    Err(why) => Err(why),
                },
            },
            SourceStep::Cancel => {
                tracing::info!(instance = %name, migration = %migration.meta.name, "abandoning a transfer");
                pass.actions += 1;
                // Being told to is not having done it: a guest that has landed
                // cannot be called back.
                self.vmm
                    .cancel_send(&name)
                    .await
                    .map_err(|e| e.to_string())
                    .and_then(|()| held_up())
            }
            SourceStep::Watch => failure().and_then(|()| match () {
                _ if seen.unclear => Err(format!(
                    "the hypervisor of this guest does not answer while it is being moved to \
                     {to}; nothing is done until it does, or {to} says where the guest is"
                )),
                _ => held_up(),
            }),
            SourceStep::Ask => Err(format!(
                "this guest stopped running here while it was being moved to {to}; it is not \
                 started again until {to} says whether it arrived"
            )),
            SourceStep::LetGo => match self.end_the_copy_here(current, seen, pass).await {
                Ok(()) => {
                    moving.transferring.remove(&name);
                    moving.released.insert(name.clone());
                    Ok(())
                }
                Err(why) => Err(format!(
                    "this guest runs on {to} and could not be ended here: {why}"
                )),
            },
            SourceStep::End => self
                .end_the_copy_here(current, seen, pass)
                .await
                .map_err(|why| {
                    format!(
                        "{to} was fenced after this guest had arrived there; the copy here has to \
                         end before the guest is started again: {why}"
                    )
                }),
            SourceStep::Stay => match self.take_the_ports_back(migration, current, cell).await {
                Ok(()) => {
                    tracing::info!(instance = %name, migration = %migration.meta.name, running = seen.running,
                        "the guest did not leave; it stays on this node");
                    Ok(())
                }
                Err(why) => {
                    moving.transfer.remove(&name);
                    Err(format!(
                        "this guest stays here, and its network does not yet: {why}"
                    ))
                }
            },
        };
        if let Err(why) = result {
            // Once per reason. It is on the instance for as long as it holds.
            let new = self
                .said_about
                .lock()
                .unwrap()
                .insert(name.clone(), why.clone())
                .is_none_or(|last| last != why);
            if new {
                tracing::warn!(instance = %name, migration = %migration.meta.name, %why, "a live migration needs attention");
            }
            moving.trouble.insert(name, why);
        } else {
            self.said_about.lock().unwrap().remove(&name);
        }
    }

    /// The guest may have been on the destination for a moment, and its ports went
    /// along. The destination gives back what it still has a wire for. After a
    /// restart of the machine it has none, and nobody else would do it.
    ///
    /// Before `Stayed` is said: afterwards the migration may be gone, and with it
    /// the name of the node they went to.
    async fn take_the_ports_back(
        &self,
        migration: &Migration,
        guest: &Instance,
        cell: &super::CellView,
    ) -> Result<(), String> {
        if !handover::destination_is_out(migration) {
            return Ok(());
        }
        for port in &guest.spec.ports {
            if cell.unread_ports.contains_key(port) {
                return Err(format!("{port} cannot be read"));
            }
            // One that is gone, or that gets no wire here, was not taken along.
            let Some(stored) = cell.ports.get(port).filter(|p| cell.no_wire(p).is_none()) else {
                continue;
            };
            let network = cell.network_for(stored)?;
            self.datapath
                .take_over(port, &stored.spec, network, &[migration.destination()])
                .await
                .map_err(|e| format!("{port}: {e}"))?;
        }
        Ok(())
    }

    /// Begin the transfer, unless one was begun a moment ago.
    ///
    /// Not every hypervisor shows from the first instant that it is sending, and
    /// a transfer that failed at once would fail again just as fast.
    async fn send_live(
        &self,
        migration: &Migration,
        current: &Instance,
        seen: SourceView,
        pass: &mut Pass,
    ) -> Result<(), String> {
        let name = migration.guest();
        let uid = &migration.meta.uid;
        let recently = self
            .sent_at
            .lock()
            .unwrap()
            .get(uid)
            .is_some_and(|(at, _)| at.elapsed() < self.config.resend_after);
        if recently {
            return Ok(());
        }
        let tries = self
            .sent_at
            .lock()
            .unwrap()
            .get(uid)
            .map_or(0, |(_, tries)| *tries);
        if tries >= MAX_SENDS {
            return Err(format!(
                "{tries} transfers to {} failed, and no further one is begun; delete {} and look \
                 at the hypervisors' logs on both nodes",
                migration.destination(),
                migration.meta.name
            ));
        }
        // As it is now, not as it was when this pass began: the destination may
        // have closed its receiver and given the port to another guest.
        let latest = self.cell.migrations().await.map_err(|e| e.to_string())?;
        let Some(latest) = latest.iter().find(|m| m.meta.uid == *uid) else {
            return Ok(());
        };
        let now = Timestamp::now();
        if handover::source_step(latest, current, seen, now) != SourceStep::Send {
            return Ok(());
        }
        let Some(url) = latest.status.receiver_url.clone() else {
            return Ok(());
        };
        let deadline = latest
            .meta
            .created_at
            .0
            .saturating_add(u64::from(latest.spec.timeout_s) * 1000);
        let left_s = (deadline.saturating_sub(now.0) / 1000).max(1);
        {
            let mut sent = self.sent_at.lock().unwrap();
            sent.retain(|_, (at, _)| at.elapsed() < FORGET_SENDS_AFTER);
            sent.insert(uid.clone(), (std::time::Instant::now(), tries + 1));
        }
        tracing::info!(instance = %name, %url, migration = %latest.meta.name, "sending this guest");
        self.vmm
            .send(&Transfer {
                instance: name.to_string(),
                url,
                mode: latest.mode(),
                downtime_ms: latest.spec.downtime_ms,
                timeout_s: u32::try_from(left_s).unwrap_or(u32::MAX),
                connections: latest.spec.connections,
            })
            .await
            .map_err(|e| e.to_string())?;
        pass.actions += 1;
        Ok(())
    }

    /// The guest runs elsewhere. End what is left of it here, make sure it has
    /// ended, and only then give up its addresses.
    async fn end_the_copy_here(
        &self,
        current: &Instance,
        seen: SourceView,
        pass: &mut Pass,
    ) -> Result<(), String> {
        let name = current.meta.name.to_string();
        if seen.running && !seen.sending {
            tracing::error!(instance = %name,
                "this guest runs here and on the node it was moved to; ending the copy here. \
                 Both have written to its disks: check its filesystems");
        }
        self.vmm.kill(&name).await.map_err(|e| e.to_string())?;
        if self
            .vmm
            .holds_process(&name)
            .await
            .map_err(|e| e.to_string())?
        {
            return Err("its hypervisor is still running".into());
        }
        pass.actions += 1;
        self.release_wires(current).await
    }

    async fn release_wires(&self, instance: &Instance) -> Result<(), String> {
        for port in &instance.spec.ports {
            self.datapath
                .unprogram(port)
                .await
                .map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    /// Clear what was written down about migrations that are gone.
    ///
    /// A migration goes only once this node has said `Stayed`, or no longer has
    /// the guest. If one is missing while its transfer is still open here, the
    /// record was removed around that rule, and nobody is left to ask where the
    /// guest is. A guest that runs here answers it. One that does not is left
    /// alone until its operator has looked: stopping the instance is how they
    /// say that it runs nowhere.
    fn forget_settled_transfers(
        &self,
        migrations: &[Migration],
        instances: &[Instance],
        host: &HostState,
        moving: &mut Moving,
    ) {
        for instance in instances {
            let Some(transfer) = &instance.status.transfer else {
                continue;
            };
            if instance.status.node.as_deref() != Some(self.config.node.as_str())
                || migrations.iter().any(|m| m.meta.uid == transfer.migration)
            {
                continue;
            }
            let name = instance.meta.name.to_string();
            let runs_here = host.runs(&name) && !host.sending.contains(&name);
            if transfer.state == TransferState::Stayed
                || runs_here
                || instance.spec.desired_state == DesiredState::Stopped
            {
                moving.transfer.insert(name, None);
                continue;
            }
            moving.trouble.insert(
                name.clone(),
                "this guest was being moved and the migration is no longer in the cell, so \
                 nothing says whether it arrived. Make sure that it runs on no other node, then \
                 stop this instance and start it again"
                    .into(),
            );
            moving.transferring.insert(name);
        }
    }

    /// Tell the hypervisor which guests are not being moved any more. As long as
    /// a migration of one is open, or may be, it can still turn out to have left.
    fn forget_sends(&self, cell: &super::CellView, host: &HostState) {
        let is_moved = |guest: &str| {
            let mut open = cell.migrations.iter().filter(|m| handover::is_open(m));
            open.any(|m| m.guest() == guest) || cell.untouchable(guest).is_some()
        };
        let here = host.vms.keys().filter(|guest| host.runs(guest));
        for guest in here.filter(|guest| !host.sending.contains(*guest) && !is_moved(guest)) {
            self.vmm.has_stayed(guest);
        }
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
        if !config.peers.contains_key(migration.destination()) {
            return Err("destination has no configured disk-transfer peer".into());
        }
        let source = self
            .vmm
            .disk_path(migration.guest())
            .ok_or("local root disk is missing")?;
        let m = migration.clone();
        let task = tokio::spawn(async move {
            config
                .copy(
                    m.destination(),
                    m.guest(),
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

    /// Stop a guest that is to be started on another node, and say whether
    /// anything was done.
    ///
    /// The distinction is the whole reason for the `bool`: an ask that is
    /// already satisfied costs nothing and must not be *counted* as an action,
    /// or a settled node would never be quiet.
    async fn stop_for_a_cold_move(
        &self,
        migration: &Migration,
        host: &HostState,
    ) -> Result<bool, String> {
        let instance = migration.guest();
        let timeout_s = migration.spec.timeout_s;
        // Stop it, and let the ordinary handover carry the rest: once
        // the guest is no longer running here this node lets go, and
        // only then does the destination claim and start it. There is
        // no second signal and no flag — the same path a live move
        // takes once its transfer lands.
        let running = host.vms.get(instance);
        let Some(vm) = running.filter(|vm| vm.state == InstanceState::Running) else {
            // On its way down or already gone.
            if running.is_none() {
                self.handover_asked.lock().unwrap().remove(instance);
            }
            return Ok(false);
        };
        let of = AskedOf {
            migration: migration.meta.uid.clone(),
            pid: vm.pid,
        };
        let now = Timestamp::now().0;
        let asked = self.handover_asked.lock().unwrap().get(instance).cloned();
        let done = match power_button::next(asked.as_ref(), &of, timeout_s, now) {
            // Asked, and the guest is still winding down. Nothing to do
            // and nothing to count.
            power_button::Step::Wait => return Ok(false),
            power_button::Step::Press => {
                tracing::info!(%instance, migration = %migration.meta.name,
                    "stopping this guest so it can be started on the destination");
                self.vmm.stop(instance).await
            }
            // It will not go politely. A cold move has already accepted
            // an outage, so the honest end is to take the guest down —
            // a migration that waits for ever on a guest ignoring its
            // power button is a node that never drains.
            power_button::Step::TakeDown => {
                tracing::warn!(%instance, migration = %migration.meta.name, timeout_s,
                    "this guest did not shut down when asked; taking it down so the \
                     move can finish");
                self.vmm.kill(instance).await
            }
        };
        done.map_err(|e| e.to_string())?;
        // Only once it was: a button that could not be pressed is tried again.
        let asked = power_button::pressed(asked.as_ref(), of, now);
        let mut all = self.handover_asked.lock().unwrap();
        all.insert(instance.to_string(), asked);
        Ok(true)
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
        next.status.transfer = None;
        next.status.on_node_loss = None;
        next.status.addresses = Vec::new();
        next.status.observed_generation = stored.meta.generation;
        set_condition(
            &mut next.status.conditions,
            host_condition(&Ok(()), stored.meta.generation),
        );
        // Until somebody has claimed it, this is the last word about it.
        set_condition(
            &mut next.status.conditions,
            Condition::new(
                "Ready",
                ConditionStatus::Unknown,
                "HandedOver",
                &format!(
                    "{} has let go of this guest for a migration; it is ready when the node it \
                     goes to has claimed it",
                    self.config.node
                ),
                stored.meta.generation,
            ),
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
            .filter(|m| m.destination() == self.config.node && m.status.completed_at.is_none())
            .collect();

        // A receiver with no migration behind it belongs to nobody. A migration
        // goes only once this node has said that it is closed, so this is what
        // an agent from before that rule, or a restored store, left behind. It
        // holds the guest's whole memory on a machine that will never run it.
        for instance in seen
            .receivers
            .keys()
            .filter(|i| !mine.iter().any(|m| m.guest() == i.as_str()))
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

        self.asked_at
            .lock()
            .unwrap()
            .retain(|uid, _| mine.iter().any(|m| m.meta.uid == *uid));
        self.arrivals.keep(&mine);
        if mine.is_empty() {
            return;
        }
        // The instance loop has been starting and stopping guests since this
        // pass began, so the picture it started with is out of date. One fresh
        // read for the whole destination half.
        let mut host = match self.look().await {
            Ok(host) => host,
            Err(e) => {
                tracing::error!(error = %e, "could not re-read this machine before receiving");
                pass.failures += 1;
                return;
            }
        };

        for migration in mine.into_iter().filter(|m| !cell.is_stale(m)) {
            let name = migration.guest().to_string();
            let instance = match self.cell.instance(&name).await {
                Ok(instance) => instance,
                Err(e) => {
                    tracing::error!(error = %e, instance = %name, "could not read the instance being moved here");
                    pass.failures += 1;
                    continue;
                }
            };
            let transfer = handover::is_transfer(migration);
            match self.ownership(
                migration.status.node.as_deref(),
                Some(migration.destination()),
            ) {
                Ownership::Mine => {}
                // On its way out before this node had begun. Taking it up now
                // would make the controller wait for this node as well.
                Ownership::Claim if migration.meta.is_deleting() => continue,
                Ownership::Claim => {
                    if !transfer {
                        let absent = self.destination_view(&host, &name).await.absent;
                        let here = instance.as_ref();
                        if !handover::may_take_up_a_cold_move(migration, here, absent) {
                            tracing::warn!(instance = %name, migration = %migration.meta.name,
                                "a hypervisor of this guest is still here from before; it is not \
                                 moved here until that has ended");
                            continue;
                        }
                    }
                    let me = self.config.node.clone();
                    let taken_up = migration.as_taken_up();
                    // Nothing on the machine happens first. A receiver started
                    // before the cell knows which node is running this
                    // migration is a memory reservation nobody can account for.
                    self.claim(
                        &self.migrations,
                        migration,
                        |status| {
                            status.node = Some(me);
                            status.taken_up = Some(taken_up);
                        },
                        pass,
                    )
                    .await;
                    continue;
                }
                Ownership::Skip => continue,
            }

            let step = if transfer {
                let here = DestinationView {
                    asked_for_ms: self.asked_for_ms(migration, instance.as_ref()),
                    ..self.destination_view(&host, &name).await
                };
                handover::destination_step(migration, instance.as_ref(), here, Timestamp::now())
            } else {
                DestinationStep::Nothing
            };
            let is_to_listen = step == DestinationStep::Listen;
            let has_its_disk = self
                .has_the_root_disk(migration, instance.as_ref(), is_to_listen)
                .await;
            let mut next = migration.clone();
            let outcome = match step {
                DestinationStep::Nothing => has_its_disk.map(|()| false),
                DestinationStep::Listen if has_its_disk.is_err() => {
                    // No port was looked at, so the wait for one is not going on.
                    let prepared = Err(NotReady::Failed(String::new()));
                    say_on_the_migration(&mut next, &prepared, Timestamp::now());
                    has_its_disk.map(|()| false)
                }
                DestinationStep::Listen => {
                    let prepared = self
                        .prepare_to_receive(
                            migration,
                            instance.as_ref(),
                            migration.mode(),
                            &host,
                            taps,
                            cell,
                        )
                        .await;
                    say_on_the_migration(&mut next, &prepared, Timestamp::now());
                    prepared.map_err(|why| match why {
                        NotReady::Unfiltered { why, .. } | NotReady::Failed(why) => why,
                    })
                }
                DestinationStep::Close => self.close_receiver(&name).await,
                DestinationStep::Abandon => {
                    tracing::warn!(instance = %name, migration = %migration.meta.name,
                        "nothing more comes from the source; ending the receiver");
                    self.vmm
                        .kill(&name)
                        .await
                        .map(|()| true)
                        .map_err(|e| e.to_string())
                }
                DestinationStep::Kill => {
                    tracing::error!(instance = %name, migration = %migration.meta.name,
                        "this node was fenced and this guest given to another one, and it still \
                         runs here; ending it. Check that fencing really stops this machine");
                    self.vmm
                        .kill(&name)
                        .await
                        .map(|()| true)
                        .map_err(|e| e.to_string())
                }
            };
            let mut outcome = outcome.map(|acted| pass.actions += usize::from(acted));

            // What is reported is what the machine says after all of that —
            // never what `prepare_receiver` returned. The difference matters on
            // the pass where a receiver was started and died again before this
            // line: the URL would be published for something that is not there,
            // and the source would send into nothing.
            let mut has_its_volumes = !(transfer && self.vmm.receives_with_volumes());
            let mut fresh = self.look().await;
            if !has_its_volumes && let Ok(seen) = &fresh {
                let after = self.look_after(migration, seen.receivers.get(&name)).await;
                has_its_volumes = after == Ok(Receives::ItsVolumes);
                if matches!(after, Ok(Receives::Anew) | Err(_)) {
                    pass.actions += 1;
                    fresh = self.look().await;
                }
                outcome = outcome.and(after.map(|_| ()));
            }
            let fresh = match fresh {
                Ok(fresh) => fresh,
                Err(e) => {
                    tracing::error!(error = %e, "could not re-read this machine after preparing to receive");
                    pass.failures += 1;
                    // What it now listens for is not known, so nothing more is taken.
                    return;
                }
            };
            let receiver = fresh.receivers.get(&name);
            match (step, &instance) {
                // Nothing that is ended here takes anything along any more.
                (DestinationStep::Close | DestinationStep::Abandon | DestinationStep::Kill, _) => {
                    self.arrivals.forget(migration)
                }
                // Also when it runs already: an agent that was replaced in that
                // moment has watched nothing.
                (DestinationStep::Listen | DestinationStep::Nothing, Some(instance))
                    if transfer && (receiver.is_some() || fresh.runs(&name)) =>
                {
                    self.watch_for_arrival(migration, instance, cell);
                }
                _ => {}
            }

            next.status.node = Some(self.config.node.clone());
            next.status.observed_generation = migration.meta.generation;
            if next.status.completed_at.is_none()
                && instance
                    .as_ref()
                    .is_some_and(|i| velstra_cloud_model::migration::arrived(migration, i))
                && fresh.runs(&name)
            {
                next.status.completed_at = Some(velstra_cloud_model::meta::Timestamp::now());
                if transfer && !fresh.arrived.contains(&name) {
                    set_condition(
                        &mut next.status.conditions,
                        Condition::new(
                            RESTARTED_CONDITION,
                            ConditionStatus::True,
                            "StartedFromDisk",
                            "the guest ended after it had arrived here and was started from its \
                             disk",
                            migration.meta.generation,
                        ),
                    );
                }
            }
            next.status.receiver_url = receiver.map(|r| r.url.clone());
            // Not while anything that runs here would be ended as an old copy. Held
            // back here as well as by the source, for a source that is older.
            // Nor before it was seen to have the guest's volumes.
            next.status.receiver_ready = has_its_volumes
                && receiver.is_some_and(|r| r.phase == ReceiverPhase::Waiting)
                && !(transfer
                    && instance
                        .as_ref()
                        .is_some_and(|i| handover::is_marked_at_the_destination(migration, i)));
            if transfer {
                let here = self.destination_view(&fresh, &name).await;
                next.status.receiver_state =
                    handover::receiver_state(&next, instance.as_ref(), here, Timestamp::now());
                let is_silent = here.receiver.is_some() && receiver.is_none();
                if let Some(instance) = instance.as_ref().filter(|_| is_silent && outcome.is_ok())
                    && handover::nothing_was_sent(migration, instance)
                {
                    outcome = Err(does_not_answer(migration));
                }
            }
            // Zero when nothing is listening any more, because that is what
            // this machine can see. Keeping the last number would be a memory,
            // and a memory is the one thing a status may not be — whether the
            // guest arrived is computed from where it runs, not from a count
            // that was left behind.
            next.status.receiver_volumes = receiver.and_then(volumes::reported);
            next.status.transferred_mib = receiver.map(|r| r.received_mib).unwrap_or(0);
            // Only what this node can say about itself goes in the conditions.
            // Whether the guest has moved is computed by whoever reads the two
            // objects; a node writing it would be writing about a machine it is
            // not.
            let generation = migration.meta.generation;
            let said = host_condition(&outcome, generation);
            set_condition(&mut next.status.conditions, said);
            if outcome.is_err() {
                pass.failures += 1;
            }
            self.report(&self.migrations, migration, next, pass).await;
            // With this one's receiver in it, whose memory the next one cannot have.
            host = fresh;
        }
    }

    /// For how long this node has known that nothing more comes from the source.
    fn asked_for_ms(&self, migration: &Migration, instance: Option<&Instance>) -> u64 {
        let mut asked_at = self.asked_at.lock().unwrap();
        if !handover::is_asked(migration, instance) {
            asked_at.remove(&migration.meta.uid);
            return 0;
        }
        let now = Moment::now();
        now.since(*asked_at.entry(migration.meta.uid.clone()).or_insert(now))
    }

    /// What this machine shows of a guest that is to arrive here.
    async fn destination_view(&self, host: &HostState, name: &str) -> DestinationView {
        let running = host.runs(name);
        let receiver = host.receivers.get(name).map(|r| r.phase);
        if running || receiver.is_some() {
            return DestinationView {
                running,
                receiver,
                absent: false,
                asked_for_ms: 0,
            };
        }
        // Asked of the machine and not concluded from the two above, which are
        // empty as well when a hypervisor does not answer. That one may be
        // taking the guest in at this moment, and a question that could not be
        // asked is not a no.
        let (receiver, absent) = match self.vmm.holds_process(name).await {
            Ok(false) => (None, true),
            Ok(true) => {
                tracing::debug!(instance = %name, "a hypervisor for this guest is here and does not answer");
                (Some(ReceiverPhase::Receiving), false)
            }
            Err(e) => {
                tracing::warn!(error = %e, instance = %name, "could not tell whether a hypervisor is left");
                (Some(ReceiverPhase::Receiving), false)
            }
        };
        DestinationView {
            running,
            receiver,
            absent,
            asked_for_ms: 0,
        }
    }

    /// End a receiver and whatever else is here of a guest that is not running.
    async fn close_receiver(&self, name: &str) -> Result<bool, String> {
        self.vmm
            .tear_down_receiver(name)
            .await
            .map_err(|e| e.to_string())?;
        if !self
            .vmm
            .holds_process(name)
            .await
            .map_err(|e| e.to_string())?
        {
            return Ok(true);
        }
        let fresh = self.vmm.observe().await.map_err(|e| e.to_string())?;
        if fresh.runs(name) {
            return Ok(true);
        }
        if fresh.unanswered.contains(name) || !fresh.vms.contains_key(name) {
            return Err(
                "a hypervisor for this guest is still here and does not say whether it runs it; it \
                 is not ended on a guess"
                    .into(),
            );
        }
        // It says itself that the guest does not run in it.
        self.vmm.kill(name).await.map_err(|e| e.to_string())?;
        Ok(true)
    }

    /// A receiver that died is taken down and not killed: how often it failed is
    /// remembered then, and the next one waits for that.
    async fn clear_the_name(&self, name: &str) -> Result<(), String> {
        let taken_down = self.vmm.tear_down_receiver(name).await;
        taken_down.map_err(|e| e.to_string())?;
        let left = self.vmm.observe().await.map_err(|e| e.to_string())?;
        if left.vms.contains_key(name) {
            self.vmm.kill(name).await.map_err(|e| e.to_string())?;
        }
        Ok(())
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
    ) -> Result<bool, NotReady> {
        let name = migration.guest();
        let from_node = migration.source();
        let ports = &cell.ports;
        let Some(instance) = instance else {
            // Not an error on the machine — a thing to wait for, said out loud
            // so nobody has to guess which half is late.
            return Err(format!("{name} is not in this cell's store yet").into());
        };
        if host.vms.contains_key(name) {
            // Not running, or this node would not have been asked to listen:
            // what a receiver that died has left, or a guest from earlier. The
            // new one needs its name.
            self.clear_the_name(name).await?;
        }
        if let Some(stranger) = stranger_in(instance) {
            return Err(stranger.to_string().into());
        }
        self.has_memory_for(instance, host, cell).await?;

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
                let why = match cell.unread_ports.contains_key(port) {
                    true => format!("{port} cannot be read"),
                    false => format!("{port} is not in the store yet"),
                };
                return Err(why.into());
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
                .map_err(|e| match e {
                    HostError::Unfiltered { why, .. } => NotReady::Unfiltered {
                        port: port.clone(),
                        why,
                    },
                    e => NotReady::Failed(e.to_string()),
                })?;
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
                // The one it runs with, which need not be the one it is meant
                // to have at its next start.
                machine_type: instance
                    .status
                    .hypervisor
                    .as_ref()
                    .map(|h| h.machine_type.clone())
                    .filter(|t| !t.is_empty()),
            },
            cloud_init,
        )?;
        let volumes = self.volumes_to_receive(migration, instance).await?;
        let url = self
            .vmm
            .prepare_receiver(&request, &volumes, mode)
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
