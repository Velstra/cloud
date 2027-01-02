//! Guests here that have a disk open which is not their volume's own.
//!
//! A node opens a volume only at the volume's own place; see [`crate::places`].
//! What is open already is another matter: a disk that is taken from a running
//! guest is data lost, and one that is left may be somebody else's. So it is
//! left, and said: on the guest, on the attachment, and on the node, where the
//! alert `disk-out-of-place` reads it. The operator decides. The guest is not
//! started again with it and not sent to another node.
//!
//! Nor is it started without it by itself, after a crash or with the machine: from its
//! volume it would run without what it wrote at the other place. It stays down until it
//! is asked to be `Stopped`, which is how somebody says that this is settled.

use std::collections::{BTreeMap, BTreeSet};

use velstra_cloud_model::{
    meta::{Condition, ConditionStatus, ResourceName, condition, set_condition},
    resources::{Attachment, DesiredState, Instance, InstanceState, Node},
    storage::DISKS_IN_PLACE,
};

use super::{Agent, Pass};
use crate::{
    host::{HostState, OpenDisk},
    places,
};

pub(super) const WRONG_PLACE: &str = "WrongPlace";
/// On a guest that lists volumes: whether it has them.
pub(super) const VOLUMES: &str = "VolumesAttached";
/// So many are named on the node. The rest is counted.
const NAMED: usize = 5;

/// A disk that is open where none of the guest's volumes is.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Wrong {
    /// The volume it is open as. Where the hypervisor does not say, those of the
    /// guest that are open nowhere else.
    volumes: Vec<String>,
    place: String,
}

/// What of it there is on this machine, by guest.
#[derive(Clone, Debug, Default)]
pub(super) struct Misplaced {
    wrong: BTreeMap<String, Vec<Wrong>>,
    /// Guests with a disk nobody can tell anything of this time, or whose
    /// hypervisor does not answer. What was said of them stays.
    unsure: BTreeSet<String>,
    /// Guests of this node that had such a disk, are down and are not started.
    held: BTreeSet<String>,
}

/// Whether it had such a disk when its node last knew, and nobody has settled that since.
fn is_open_question(guest: &Instance) -> bool {
    let said = condition(&guest.status.conditions, DISKS_IN_PLACE);
    said.is_some_and(|c| c.status == ConditionStatus::False)
        && guest.spec.desired_state != DesiredState::Stopped
        && !guest.meta.is_deleting()
}

/// Whether this guest is down and stays down for that.
pub fn is_held_down(guest: &Instance, host: &HostState) -> bool {
    is_open_question(guest) && !host.may_run(&guest.meta.name.to_string())
}

const HELD_DOWN: &str = "a disk of this guest was open at a place that is not its volume's own, \
     and the guest is down. It is not started by itself, because its volume may not have what \
     it wrote there. Ask the operator of this cell first, who knows the place, keeps that file \
     and can tell which of the two counts: the place is not named any more afterwards. \
     Then set desiredState to Stopped, and back to Running once DisksInPlace is True";

/// Whether the hypervisor of this guest said what the guest has open, or the guest is
/// not here. Without that a volume may be open whatever the list of them says.
pub fn is_answered(host: &HostState, instance: &str) -> Result<(), String> {
    match host.silent_on_disks.contains(instance) {
        true => Err(format!(
            "the hypervisor of {instance} does not answer, so nobody knows which volumes are open"
        )),
        false => Ok(()),
    }
}

impl Misplaced {
    fn judge(&mut self, instance: &str, disks: &[OpenDisk], its: &BTreeSet<String>) {
        let elsewhere = |volume: &&String| {
            let is_there = |d: &OpenDisk| places::volume_at(&d.place).as_ref() == Some(volume);
            !disks.iter().any(is_there)
        };
        for disk in disks {
            let volumes = match &disk.volume {
                Some(volume) if places::may_open(instance, volume, &disk.place).is_ok() => continue,
                Some(volume) => vec![volume.clone()],
                None => match places::volume_at(&disk.place) {
                    Some(volume) if are_beside(instance, &volume) => {
                        // Of the guest's own project, and perhaps attached to it
                        // by an object that is not this node's yet: a guest that
                        // has just arrived has its disks before that.
                        if !its.contains(&volume) {
                            self.unsure.insert(instance.to_string());
                        }
                        continue;
                    }
                    _ => its.iter().filter(elsewhere).cloned().collect(),
                },
            };
            let wrong = Wrong {
                volumes,
                place: disk.place.clone(),
            };
            tracing::error!(%instance, volumes = ?wrong.volumes, place = %wrong.place,
                "a guest has a disk open at a place that is not its volume's; it is left as it is");
            self.wrong
                .entry(instance.to_string())
                .or_default()
                .push(wrong);
        }
    }

    /// Whether `volume` is what is open at the wrong place, or may be.
    pub fn is_out_of_place(&self, instance: &str, volume: &str) -> bool {
        let wrong = self.wrong.get(instance).into_iter().flatten();
        wrong.flat_map(|w| &w.volumes).any(|v| v == volume)
    }

    /// What is wrong with the disks of a guest, in words for its owner: where
    /// the disk is, is not theirs to know.
    pub fn of(&self, instance: &str) -> Option<String> {
        let wrong = self.wrong.get(instance)?;
        let volumes: BTreeSet<&str> = wrong
            .iter()
            .flat_map(|w| w.volumes.iter().map(String::as_str))
            .collect();
        let what = match volumes.is_empty() {
            true => "a disk of this guest".to_string(),
            false => volumes.into_iter().collect::<Vec<_>>().join(", "),
        };
        Some(format!(
            "{what}: open at a place that is not the volume's own. It is left as it is, and the \
             guest is not moved with it. The operator of this cell decides what is done"
        ))
    }

    /// Why this guest is not started now, if it had such a disk.
    pub fn keeps_down(&self, guest: &Instance) -> Option<String> {
        let has_one = self.wrong.contains_key(&guest.meta.name.to_string());
        (has_one || is_open_question(guest)).then(|| HELD_DOWN.to_string())
    }

    pub fn is_held(&self, instance: &str) -> bool {
        self.held.contains(instance)
    }

    /// The same for a guest that is to go somewhere else. While nobody can say, what
    /// was said last holds.
    pub fn keeps_here(&self, guest: &Instance) -> Option<String> {
        let name = guest.meta.name.to_string();
        if self.is_held(&name) {
            return Some(HELD_DOWN.to_string());
        }
        let said_last = || {
            let said = condition(&guest.status.conditions, DISKS_IN_PLACE)?;
            let is_wrong = said.status == ConditionStatus::False;
            (is_wrong && self.unsure.contains(&name)).then(|| said.message.clone())
        };
        self.of(&name).or_else(said_last)
    }

    /// On the guest: from the first time something is wrong, and from then on
    /// both ways.
    pub fn say_on_guest(&self, next: &mut Instance) {
        let name = next.meta.name.to_string();
        let said_before = next
            .status
            .conditions
            .iter()
            .any(|c| c.kind == DISKS_IN_PLACE);
        let held = || self.is_held(&name).then(|| HELD_DOWN.to_string());
        let said = self.of(&name).or_else(held);
        if said.is_none() && (!said_before || self.unsure.contains(&name)) {
            return;
        }
        let condition = in_place(said, next.meta.generation);
        set_condition(&mut next.status.conditions, condition);
    }

    /// On the node, where only operators read: with the places.
    pub fn say_on_node(&self, node: &mut Node) {
        let said_before = node
            .status
            .conditions
            .iter()
            .any(|c| c.kind == DISKS_IN_PLACE);
        let held = self.held.iter().flat_map(|guest| was_open(node, guest));
        let all: Vec<String> = self
            .wrong
            .iter()
            .flat_map(|(guest, wrong)| wrong.iter().map(move |w| (guest, w)))
            .map(|(guest, wrong)| match wrong.volumes.is_empty() {
                true => format!("{guest} has a disk open at {}", wrong.place),
                false => format!(
                    "{guest} has {} open at {}",
                    wrong.volumes.join(" or "),
                    wrong.place
                ),
            })
            .chain(held)
            .collect();
        if all.is_empty() && (!said_before || !self.unsure.is_empty()) {
            return;
        }
        let said = (!all.is_empty()).then(|| {
            let more = all.len().saturating_sub(NAMED);
            let named = all[..all.len().min(NAMED)].join("; ");
            match more {
                0 => named,
                more => format!("{named}; and {more} more"),
            }
        });
        let condition = in_place(said, node.meta.generation);
        set_condition(&mut node.status.conditions, condition);
    }
}

/// What was said on the node of a guest that is down since. Its hypervisor is gone, so the
/// place is nowhere else but in the log.
fn was_open(node: &Node, guest: &str) -> Vec<String> {
    let said = condition(&node.status.conditions, DISKS_IN_PLACE);
    let said = said.iter().flat_map(|c| c.message.split("; "));
    let of_it = said.filter(|one| one.starts_with(&format!("{guest} ha")));
    let of_it: Vec<String> = of_it.map(str::to_string).collect();
    match of_it.is_empty() {
        true => vec![format!(
            "{guest} had a disk open at a place that is in the log of this node"
        )],
        false => of_it,
    }
}

fn in_place(wrong: Option<String>, at_generation: u64) -> Condition {
    let (status, reason) = match wrong {
        Some(_) => (ConditionStatus::False, WRONG_PLACE),
        None => (ConditionStatus::True, "InPlace"),
    };
    let message = wrong.unwrap_or_default();
    Condition::new(DISKS_IN_PLACE, status, reason, &message, at_generation)
}

fn are_beside(instance: &str, volume: &str) -> bool {
    match (ResourceName::parse(instance), ResourceName::parse(volume)) {
        (Ok(instance), Ok(volume)) => instance.is_beside(&volume),
        _ => false,
    }
}

/// The volumes `instance` is to have open, as far as this node is told.
fn its(instance: &str, guests: &[Instance], attachments: &[Attachment]) -> BTreeSet<String> {
    let guest = guests.iter().find(|g| g.meta.name.to_string() == instance);
    let boots_from = guest.map(|g| g.spec.boot_volume.clone());
    let attached = attachments.iter().filter(|a| a.spec.instance == instance);
    boots_from
        .into_iter()
        .filter(|volume| !volume.is_empty())
        .chain(attached.map(|a| a.spec.volume.clone()))
        .collect()
}

impl Agent {
    fn held_down(&self, host: &HostState, guests: &[Instance]) -> BTreeSet<String> {
        let node = Some(self.config.node.as_str());
        let here = guests.iter().filter(|g| g.status.node.as_deref() == node);
        here.filter(|guest| is_held_down(guest, host))
            .map(|guest| guest.meta.name.to_string())
            .collect()
    }

    /// Every disk on this machine that is open at a place that is not its own.
    ///
    /// The attachments are read only where a hypervisor does not say which
    /// volume a disk was opened as.
    pub(super) async fn out_of_place(
        &self,
        host: &HostState,
        guests: &[Instance],
        pass: &mut Pass,
    ) -> Misplaced {
        let mut disks = host.open_disks.values().flatten();
        let attachments = match disks.any(|disk| disk.volume.is_none()) {
            false => Vec::new(),
            true => match self.cell.attachments().await {
                Ok(attachments) => attachments.items,
                Err(e) => {
                    tracing::error!(error = %e, "could not list attachments");
                    pass.failures += 1;
                    Vec::new()
                }
            },
        };
        let mut misplaced = Misplaced {
            unsure: host.silent_on_disks.clone(),
            held: self.held_down(host, guests),
            ..Default::default()
        };
        for (instance, disks) in &host.open_disks {
            let its = its(instance, guests, &attachments);
            misplaced.judge(instance, disks, &its);
        }
        misplaced
    }
}

/// On the guest: which volumes of its list it does not have.
///
/// A guest starts without them and gets each one while it runs, as soon as its place is
/// known and no other guest has it. Until then the guest runs with fewer disks than its
/// spec says, and that is not to be found out inside of it.
pub fn say_what_is_missing(next: &mut Instance, host: &HostState) {
    let name = next.meta.name.to_string();
    if is_answered(host, &name).is_err() {
        return;
    }
    let runs = (host.vms.get(&name)).is_some_and(|vm| vm.state == InstanceState::Running);
    if next.spec.volumes.is_empty() || !runs {
        next.status.conditions.retain(|c| c.kind != VOLUMES);
        return;
    }
    // Of this guest, and not `host.volumes`: another one here may have it open.
    let open = host.open_disks.get(&name).into_iter().flatten();
    let has: BTreeSet<String> = open
        .filter_map(|d| d.volume.clone().or_else(|| places::volume_at(&d.place)))
        .collect();
    let listed = next.spec.volumes.iter();
    let missing: Vec<&str> = listed
        .filter(|volume| !has.contains(*volume))
        .map(String::as_str)
        .collect();
    let (status, reason, message) = match missing.is_empty() {
        true => (ConditionStatus::True, "AllAttached", String::new()),
        false => (
            ConditionStatus::False,
            "WaitingForVolumes",
            format!(
                "the guest runs without {}. A volume is attached once its pool has placed it and \
                 no other guest has it",
                missing.join(", ")
            ),
        ),
    };
    let said = Condition::new(VOLUMES, status, reason, &message, next.meta.generation);
    set_condition(&mut next.status.conditions, said);
}
