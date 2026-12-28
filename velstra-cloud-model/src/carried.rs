//! The volumes that go along when a guest is moved while it runs.
//!
//! A hypervisor that was given a volume while its guest ran tells the next one
//! nothing about it. So the receiver is started with the same volumes, each
//! plugged in as it is on the source, and this is where both nodes decide
//! whether that is so:
//!
//! * [`to_open`] is the destination's half: what its receiver has to have. The
//!   attachments say it, not the guest's description. One that is on its way out
//!   or was changed since the source reported on it is waited for.
//! * [`may_send`] is the source's half, before anything is sent: whether the
//!   receiver has what the guest has. A hypervisor finds a difference only when
//!   the guest has stopped here, which is too late.
//!
//! The source keeps what is plugged in as it is from the moment it has written
//! down that it sends. The destination opens a volume for reading only until the
//! guest is there; see `prepare_receiver` in the node agent.

use std::collections::BTreeMap;

use crate::{
    migration::ReceiverVolume,
    resources::{Attachment, Instance},
    throttle::Limits,
};

/// How a device is plugged in, by the names its hypervisor has for it.
pub type DeviceOptions = BTreeMap<String, String>;

/// Said of a volume the guest can only read. Of what is reported, the one thing an
/// attachment says as well.
pub const READ_ONLY: &str = "read-only";

/// A volume a receiver has to be started with.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Arriving {
    pub volume: String,
    pub at: String,
    /// The uid of the attachment that says so.
    pub attachment: String,
    pub limits: Limits,
    pub device_options: DeviceOptions,
}

/// A volume the guest has open where it runs.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Held {
    pub at: String,
    pub device_options: DeviceOptions,
}

/// The volumes a receiver for `instance` is started with, or what has to happen
/// first. The volume it boots from is not one of them: a guest is described with it.
///
/// `has_begun` as for [`may_send`]: the source keeps a volume that is being detached
/// from then on, so the guest arrives with it.
pub fn to_open(
    instance: &Instance,
    source: &str,
    to: &str,
    attachments: &[Attachment],
    has_begun: bool,
) -> Result<Vec<Arriving>, String> {
    if !has_begun {
        may_follow(instance, attachments, to)?;
    }
    let mut arriving: Vec<Arriving> = Vec::new();
    for attachment in of_guest(instance, attachments) {
        let (spec, status) = (&attachment.spec, &attachment.status);
        let volume = &spec.volume;
        if !status.attached {
            // Open nowhere. Who has the guest afterwards plugs it in, or lets it go.
            continue;
        }
        if attachment.meta.is_deleting() && !has_begun {
            return Err(format!("{volume} is being detached from this guest"));
        }
        if status.node.as_deref() != Some(source)
            || status.observed_generation != attachment.meta.generation
        {
            return Err(format!(
                "{source} has not reported on {volume} since its attachment was changed"
            ));
        }
        if status.device_options.is_empty() {
            return Err(format!(
                "{source} does not say how {volume} is plugged in. Update its agent, or create the \
                 migration with the mode Reboot"
            ));
        }
        let is_read_only = status.device_options.get(READ_ONLY).map(String::as_str);
        if is_read_only.is_some_and(|said| said != spec.read_only.to_string()) {
            return Err(format!(
                "whether {volume} is read-only was changed while it was attached. Detach it and \
                 attach it again"
            ));
        }
        if arriving.iter().any(|other| other.volume == *volume) {
            return Err(format!("{volume} is attached to this guest twice"));
        }
        arriving.push(Arriving {
            volume: volume.clone(),
            at: spec.at.clone(),
            attachment: attachment.meta.uid.clone(),
            limits: spec.limits,
            device_options: status.device_options.clone(),
        });
    }
    // The same list for the same volumes, whatever order they were read in.
    arriving.sort_by(|a, b| a.volume.cmp(&b.volume));
    Ok(arriving)
}

/// Whether `to` reaches everything that is attached to this guest, the volume it boots
/// from included. Asked before anything is made there or sent: what has the same name on
/// another machine is not the volume, and nothing at its place says so.
pub fn may_follow(instance: &Instance, attachments: &[Attachment], to: &str) -> Result<(), String> {
    let name = instance.meta.name.to_string();
    let its = attachments
        .iter()
        .filter(|a| a.spec.instance == name && !a.meta.is_deleting());
    for attachment in its {
        if let Some(only_on) = &attachment.spec.only_on {
            only_on.may_be_opened_on(&attachment.spec.volume, to)?;
        }
    }
    Ok(())
}

/// Whether the receiver on `to` has the volumes the guest has here, each plugged in
/// the same way. `has_begun` once it was written down that the guest is sent: what
/// is detached from then on is detached where the guest arrives.
pub fn may_send(
    instance: &Instance,
    held: &BTreeMap<String, Held>,
    attachments: &[Attachment],
    receiver: Option<&BTreeMap<String, ReceiverVolume>>,
    to: &str,
    has_begun: bool,
) -> Result<(), String> {
    let held: BTreeMap<&String, &Held> = held
        .iter()
        .filter(|(volume, _)| **volume != instance.spec.boot_volume)
        .collect();
    let Some(receiver) = receiver else {
        let volumes: Vec<&str> = held.keys().map(|volume| volume.as_str()).collect();
        return match volumes.is_empty() {
            true => Ok(()),
            false => Err(format!(
                "the agent on {to} does not say that it takes {} along with this guest. Update \
                 it, detach what is attached, or create the migration with the mode Reboot",
                volumes.join(", ")
            )),
        };
    };
    if let Some(volume) = receiver.keys().find(|volume| !held.contains_key(volume)) {
        return Err(format!(
            "the receiver on {to} has {volume}, which is not attached to this guest any more. It \
             is made anew"
        ));
    }
    for (volume, here) in held {
        let Some(there) = receiver.get(volume) else {
            return Err(format!(
                "the receiver on {to} does not have {volume} yet, which is attached to this guest"
            ));
        };
        let its = of_guest(instance, attachments).find(|a| a.spec.volume == *volume);
        let Some(attachment) = its.filter(|a| a.meta.uid == there.attachment) else {
            return Err(format!(
                "{volume} was attached to this guest anew since the receiver on {to} was made"
            ));
        };
        if attachment.meta.is_deleting() && !has_begun {
            return Err(format!("{volume} is being detached from this guest"));
        }
        if attachment.spec.at != here.at {
            return Err(format!(
                "{volume} is open here at another place than its attachment says"
            ));
        }
        if here.device_options.is_empty() {
            return Err(format!(
                "the hypervisor does not say how {volume} is plugged in"
            ));
        }
        for (name, value) in &here.device_options {
            let other = there.device_options.get(name);
            if other != Some(value) {
                return Err(format!(
                    "{volume} would not be the same device on {to}: its {name} is {value} here and \
                     {} there",
                    other.map_or("not known", String::as_str)
                ));
            }
        }
    }
    Ok(())
}

/// What is attached to it while it runs.
fn of_guest<'a>(
    instance: &'a Instance,
    attachments: &'a [Attachment],
) -> impl Iterator<Item = &'a Attachment> {
    let name = instance.meta.name.to_string();
    attachments
        .iter()
        .filter(move |a| a.spec.instance == name && a.spec.volume != instance.spec.boot_volume)
}

#[cfg(test)]
#[path = "carried_tests.rs"]
mod tests;
