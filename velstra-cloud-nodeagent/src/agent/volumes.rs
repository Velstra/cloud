//! The volumes that were attached to a guest while it ran, when it is moved.
//!
//! Which node decides what is in [`velstra_cloud_model::carried`]. Here is what
//! each of them does with it on its machine, and one rule of both: between the
//! moment the source has written down that it sends and the moment one of the two
//! nodes has the guest for good, nothing is plugged in or taken out, and nobody
//! says that a volume was let go of.

use std::collections::BTreeMap;

use velstra_cloud_model::{
    carried::{self, Arriving, Held},
    handover::{self, ReceiverPhase, ReceiverState, TransferState},
    migration::{Migration, ReceiverVolume},
    resources::{Attachment, Instance},
};

use super::{Agent, CellView, migrate::Moving, open_disks};
use crate::{
    host::{HostState, ReceivedVolume, Receiver},
    old_errors, places,
};

/// What became of a receiver that was looked after.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Receives {
    /// It has what the guest has.
    ItsVolumes,
    /// There is none that waits, or it could not say.
    Unseen,
    /// It had something else and was ended. The next pass starts another one.
    Anew,
}

/// What the migration says of a receiver.
pub(super) fn reported(receiver: &Receiver) -> Option<BTreeMap<String, ReceiverVolume>> {
    let volumes = receiver.volumes.as_ref()?.iter().map(|(name, volume)| {
        let volume = ReceiverVolume {
            attachment: volume.attachment.clone(),
            device_options: volume.device_options.clone(),
        };
        (name.clone(), volume)
    });
    Some(volumes.collect())
}

/// Whether what a receiver has is what it has to have, apart from the limits: those
/// can be set while it waits.
fn is_the_same(has: &BTreeMap<String, ReceivedVolume>, wanted: &[Arriving]) -> bool {
    has.len() == wanted.len()
        && wanted.iter().all(|wanted| {
            has.get(&wanted.volume).is_some_and(|has| {
                has.attachment == wanted.attachment
                    && has.at == wanted.at
                    && wanted
                        .device_options
                        .iter()
                        .all(|(name, value)| has.device_options.get(name) == Some(value))
            })
        })
}

/// Whether the source has written down that it sends. It keeps every volume where
/// it is from then on.
fn has_begun(migration: &Migration, instance: &Instance) -> bool {
    let said = instance.status.transfer.as_ref();
    said.is_some_and(|t| t.migration == migration.meta.uid && t.state == TransferState::Sending)
}

impl Agent {
    // ---- the source ------------------------------------------------------

    /// Whether every volume of a guest can be opened where it is to be started.
    pub(super) async fn its_volumes_reach(
        &self,
        migration: &Migration,
        instance: &Instance,
    ) -> Result<(), String> {
        let attached = self.attached_to(&instance.meta.name.to_string()).await?;
        carried::may_follow(instance, &attached, migration.destination())
    }

    /// Whether the guest would find the volumes it has here where it is sent.
    pub(super) async fn has_its_volumes_there(
        &self,
        migration: &Migration,
        instance: &Instance,
        host: &HostState,
        has_begun: bool,
    ) -> Result<(), String> {
        let name = instance.meta.name.to_string();
        let to = migration.destination();
        // Most guests have none, and need no look at the cell for that.
        let has_volumes = !instance.spec.boot_volume.is_empty()
            || !instance.spec.volumes.is_empty()
            || host
                .open_disks
                .get(&name)
                .is_some_and(|open| !open.is_empty());
        let attached = match has_volumes {
            true => self.attached_to(&name).await?,
            false => Vec::new(),
        };
        if !has_begun {
            carried::may_follow(instance, &attached, to)?;
        }
        if !self.vmm.receives_with_volumes() {
            return Ok(());
        }
        open_disks::is_answered(host, &name)?;
        let open = host.open_disks.get(&name).into_iter().flatten();
        let held: BTreeMap<String, Held> = open
            .filter_map(|disk| {
                let volume = disk.volume.clone()?;
                let device_options = host.device_options.get(&volume).cloned();
                let held = Held {
                    at: disk.place.clone(),
                    device_options: device_options.unwrap_or_default(),
                };
                Some((volume, held))
            })
            .collect();
        let there = migration.status.receiver_volumes.as_ref();
        carried::may_send(instance, &held, &attached, there, to, has_begun)
    }

    /// Whether this node leaves an attachment as it is because its guest is moving, or
    /// was moved, and has the volume with it.
    ///
    /// That the volume is not open here says nothing then. An attachment that is on
    /// its way out would be let go of by the wrong node, and somebody else could
    /// attach a volume the guest still writes to. The controller gives it to the
    /// node that has the guest, and that one closes it.
    pub(super) async fn goes_along(
        &self,
        attachment: &Attachment,
        host: &HostState,
        cell: &CellView,
        moving: &Moving,
    ) -> bool {
        let guest = &attachment.spec.instance;
        let me = self.config.node.as_str();
        if attachment.spec.node != me {
            return false;
        }
        // Nobody knows how far a transfer has got that this node cannot read this time.
        // The guest may be gone from here with the volume, or be about to go.
        if cell.untouchable(guest).is_some() {
            return true;
        }
        // Let go of in this pass, too: what it has open was seen before that.
        if moving.transferring.contains(guest) || moving.released.contains(guest) {
            return true;
        }
        if host.volumes.contains_key(&attachment.spec.volume) {
            return false;
        }
        let instance = match self.cell.instance(guest).await {
            Ok(Some(instance)) => instance,
            Ok(None) => return false,
            Err(e) => {
                tracing::warn!(error = %e, %guest, volume = %attachment.spec.volume,
                    "it is not known where this guest is, so its volume is left as it is");
                return true;
            }
        };
        match instance.status.node.as_deref() {
            Some(holder) => holder != me,
            // It is to be another node's, which has not said yet that it is.
            None if instance.spec.node.as_deref().is_some_and(|node| node != me) => true,
            // This node has just let go of it, and no controller has moved it yet.
            None => cell.migrations.iter().any(|m| {
                m.guest() == guest
                    && m.source() == me
                    && handover::is_transfer(m)
                    && m.status.completed_at.is_none()
                    && m.status.receiver_state == ReceiverState::Holding
                    && !handover::destination_is_out(m)
            }),
        }
    }

    // ---- the destination -------------------------------------------------

    /// The volumes a receiver here is started with, once an earlier guest's errors on
    /// them have been heard of.
    pub(super) async fn volumes_to_receive(
        &self,
        migration: &Migration,
        instance: &Instance,
    ) -> Result<Vec<Arriving>, String> {
        let attached = self.attached_to(&instance.meta.name.to_string()).await?;
        if self.vmm.receives_with_volumes() {
            return wanted(migration, instance, &attached);
        }
        carried::may_follow(instance, &attached, migration.destination())?;
        // Its receiver opens them by itself, by what the sender tells it.
        for attachment in attached {
            // One that has no place yet, or not its own, is open nowhere.
            if attachment.spec.at.is_empty() || places::may_attach(&attachment).is_err() {
                continue;
            }
            old_errors::hear(&attachment.spec.at)
                .await
                .map_err(|e| e.to_string())?;
        }
        Ok(Vec::new())
    }

    /// Keep a receiver that waits in step with what the guest has, for as long as
    /// that can change: until the source has written down that it sends.
    pub(super) async fn look_after(
        &self,
        migration: &Migration,
        receiver: Option<&Receiver>,
    ) -> Result<Receives, String> {
        let Some(receiver) = receiver.filter(|r| r.phase == ReceiverPhase::Waiting) else {
            return Ok(Receives::Unseen);
        };
        let Some(has) = &receiver.volumes else {
            return Ok(Receives::Unseen);
        };
        let name = migration.guest();
        let attached = self.attached_to(name).await?;
        // Asked last, and not of what this pass began with: it may have waited for an
        // image since, and the source may have begun.
        let instance = self.cell.instance(name).await.map_err(|e| e.to_string())?;
        let Some(instance) = instance else {
            return Ok(Receives::Unseen);
        };
        let has_begun = has_begun(migration, &instance);
        let wanted = wanted(migration, &instance, &attached);
        if !has_begun && !wanted.as_ref().is_ok_and(|wanted| is_the_same(has, wanted)) {
            let ended = self.vmm.tear_down_receiver(name).await;
            wanted?;
            ended.map_err(|e| e.to_string())?;
            tracing::info!(instance = %name, migration = %migration.meta.name,
                "what is attached to this guest has changed; its receiver is made anew");
            return Ok(Receives::Anew);
        }
        for volume in wanted.unwrap_or_default() {
            let received = has.get(&volume.volume);
            if received.is_none_or(|received| received.limits == volume.limits) {
                continue;
            }
            self.vmm
                .limit_received(name, &volume.volume, volume.limits)
                .await
                .map_err(|e| format!("{} was not given its limits: {e}", volume.volume))?;
        }
        Ok(Receives::ItsVolumes)
    }

    async fn attached_to(&self, instance: &str) -> Result<Vec<Attachment>, String> {
        let attached = self.cell.attachments_of(instance).await;
        attached.map_err(|e| e.to_string())
    }
}

/// What the cell says a receiver has to have, each volume at its own place.
fn wanted(
    migration: &Migration,
    instance: &Instance,
    attached: &[Attachment],
) -> Result<Vec<Arriving>, String> {
    let has_begun = has_begun(migration, instance);
    let wanted = carried::to_open(
        instance,
        migration.source(),
        migration.destination(),
        attached,
        has_begun,
    )?;
    let guest = instance.meta.name.to_string();
    for volume in &wanted {
        places::may_open(&guest, &volume.volume, &volume.at)?;
    }
    Ok(wanted)
}
