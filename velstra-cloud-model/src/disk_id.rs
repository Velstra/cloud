//! Which file is the root disk of a guest.
//!
//! A move copies the disk, so an old copy of it can be left on a node, and so can the disk
//! of an earlier guest with the same name. Both are called `root.raw`. So each disk has an
//! id, which is written down beside it, and the guest says which one is its own. It starts
//! from no other.
//!
//! The guest says it in the message of its condition [`ROOT_DISK`], and not in a field of
//! its status. A node agent, an API or a controller from before this writes the whole object
//! again without the fields it does not know, and it keeps the conditions. Lost like that,
//! the id would let an old copy pass for the disk. Only this file writes and reads it.

use crate::{
    meta::{Condition, ConditionStatus, condition, set_condition},
    resources::{Instance, InstanceStatus},
    root_disk::{LEFT_THERE, NOT_MADE, ROOT_DISK},
};

/// Beside `root.raw`.
pub const FILE: &str = "root.id";

const SAYS: &str = "its id is ";
/// The reason while the guest has come from another node, and its disk was not seen here.
const CAME: &str = "NotSeenHere";
/// The reason while the node of a guest that has a disk finds one that is not it.
const NOT_ITS: &str = "AnotherDisk";
const LONGEST: usize = 300;

/// What a guest says of its disk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Said<'a> {
    /// No node has given it an id yet.
    Nothing,
    Id(&'a str),
    /// It has one, and it cannot be made out.
    Unclear,
}

pub fn said(status: &InstanceStatus) -> Said<'_> {
    let message = condition(&status.conditions, ROOT_DISK).map_or("", |c| c.message.as_str());
    match message.strip_prefix(SAYS).and_then(read) {
        Some(id) => Said::Id(id),
        None if message.is_empty() => Said::Nothing,
        None => Said::Unclear,
    }
}

/// The id in this text, if it is one. Anything else is no id, and not another one.
pub fn read(text: &str) -> Option<&str> {
    let id = text.trim();
    let is_one = |c: char| c.is_ascii_alphanumeric() || "-._".contains(c);
    (!id.is_empty() && id.len() <= LONGEST && id.chars().all(is_one)).then_some(id)
}

/// Say that this is the disk of the guest. Goes into the same write that hands the guest
/// over, or that says for the first time that it has one.
pub fn note(guest: &mut Instance, id: &str) {
    if said(&guest.status) == Said::Id(id) {
        return;
    }
    let message = format!("{SAYS}{id}");
    let at = guest.meta.generation;
    let now = Condition::new(ROOT_DISK, ConditionStatus::True, "Made", &message, at);
    set_condition(&mut guest.status.conditions, now);
}

/// For the write with which `node` takes a guest, before it has looked at anything.
///
/// A move that has copied the disk leaves its own id with the guest. Until a node has taken
/// it, the disk it was copied from is as good: if the move is given up just then, the guest
/// goes back to that. This write decides between the two.
///
/// Of a guest without an id it notes that what is found next was not seen here with it. One
/// that a move has brought, `has_arrived`, had a disk even if nobody has said anything of it.
pub fn note_taken(guest: &mut Instance, node: &str, has_arrived: bool) {
    if !guest.spec.boot_volume.is_empty() {
        return;
    }
    match said(&guest.status) {
        Said::Id(of_a_move) if !of_a_move.contains('.') => {
            let taken = taken(of_a_move, node);
            return note(guest, &taken);
        }
        Said::Id(_) | Said::Unclear => return,
        Said::Nothing => {}
    }
    let (status, reason) = match condition(&guest.status.conditions, ROOT_DISK) {
        Some(c) if [NOT_MADE, LEFT_THERE].contains(&c.reason.as_str()) => return,
        Some(c) => (c.status, CAME),
        None if guest.status.observed_generation == 0 && !has_arrived => {
            (ConditionStatus::Unknown, NOT_MADE)
        }
        None => (ConditionStatus::False, CAME),
    };
    let now = Condition::new(ROOT_DISK, status, reason, "", guest.meta.generation);
    set_condition(&mut guest.status.conditions, now);
}

/// Note that what is here is not known to be the disk of the guest. Whether it ever had one
/// stays as it was said before.
pub fn note_another(guest: &mut Instance) {
    if said(&guest.status) != Said::Nothing {
        return;
    }
    let at = guest.meta.generation;
    let now = match condition(&guest.status.conditions, ROOT_DISK) {
        Some(c) if ![NOT_MADE, LEFT_THERE].contains(&c.reason.as_str()) => {
            Condition::new(ROOT_DISK, c.status, NOT_ITS, "", at)
        }
        _ => Condition::new(ROOT_DISK, ConditionStatus::Unknown, LEFT_THERE, "", at),
    };
    set_condition(&mut guest.status.conditions, now);
}

/// The id of a disk that this node makes for the guest, or takes for its own when it has
/// none yet. Another node gives another one.
pub fn given_by(guest: &Instance, node: &str) -> String {
    format!("{}.{node}", guest.meta.uid)
}

/// Of a disk that the move with this uid has copied. The uid alone has no dot in it, and
/// every other id has.
fn taken(of_a_move: &str, node: &str) -> String {
    format!("{of_a_move}.{node}")
}

/// What a node knows of a file called like the root disk of a guest that is its own.
#[derive(Clone, Copy, Debug, Default)]
pub struct Found<'a> {
    /// The id beside it, if one can be made out.
    pub id: Option<&'a str>,
    /// The open move that has brought the guest and has copied this file here to its end.
    pub copied_by: Option<&'a str>,
    /// The moves that have copied this file from here since it was last written to.
    pub sent_by: &'a [String],
    /// Whether the guest runs here, or may.
    pub may_run: bool,
    /// Whether a record says that a move has brought the guest here.
    pub has_arrived: bool,
    /// Whether the directory is the one the other nodes have as well.
    pub is_shared: bool,
}

/// Whose the file is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Whose {
    /// The guest's. The id to write down beside it and to say of the guest.
    Its(String),
    /// Not known to be the guest's. It starts from it only once somebody has said so, by
    /// writing this id beside it.
    NotIts(String),
}

/// Whether this file is the disk of the guest.
pub fn whose(guest: &Instance, node: &str, found: Found<'_>) -> Whose {
    let given = given_by(guest, node);
    match said(&guest.status) {
        Said::Id(its) if found.id == Some(its) || is_either_of_a_move(its, node, found) => {
            Whose::Its(its.to_string())
        }
        Said::Id(its) => match copied_by_an_older_agent(found) {
            Some(by) => Whose::Its(taken(by, node)),
            None => Whose::NotIts(its.to_string()),
        },
        // No node writes this one. An old copy can have the other.
        Said::Unclear => {
            let chosen = format!("{given}.chosen");
            match found.id == Some(chosen.as_str()) {
                true => Whose::Its(chosen),
                false => Whose::NotIts(chosen),
            }
        }
        Said::Nothing => match copied_by_an_older_agent(found) {
            Some(by) => Whose::Its(taken(by, node)),
            None if found.may_run || is_known_to_be_its(guest, node, found) => {
                Whose::Its(found.id.map_or(given, str::to_string))
            }
            None => Whose::NotIts(given),
        },
    }
}

/// Whether the guest was taken here out of a move, and this is the copy the move has made,
/// or the disk it was made from. That one has not been written to since.
fn is_either_of_a_move(its: &str, node: &str, found: Found<'_>) -> bool {
    let by = its.strip_suffix(node).and_then(|by| by.strip_suffix('.'));
    by.is_some_and(|by| found.id == Some(by) || found.sent_by.iter().any(|sent| sent == by))
}

/// The move that has brought this file, if the node it comes from gives no ids. One that
/// does writes the id of the move beside the copy, and says it of the guest when it lets it
/// go: if only the first is so, the guest was never let go with this copy.
fn copied_by_an_older_agent(found: Found<'_>) -> Option<&str> {
    found.copied_by.filter(|by| found.id != Some(by))
}

/// Of a guest that no node has given an id yet.
fn is_known_to_be_its(guest: &Instance, node: &str, found: Found<'_>) -> bool {
    if let Some(id) = found.id {
        // Made or taken for this very guest, and that was not stored any more.
        let by = id
            .strip_prefix(guest.meta.uid.as_str())
            .and_then(|rest| rest.strip_prefix('.'));
        return by.is_some_and(|by| by == node || found.is_shared);
    }
    // From before nodes gave ids.
    match condition(&guest.status.conditions, ROOT_DISK).map(|c| c.reason.as_str()) {
        // This node has had the guest with this disk: one that takes it notes that first.
        None => guest.status.observed_generation > 0,
        Some("Made") => true,
        Some(NOT_MADE | LEFT_THERE | NOT_ITS) => false,
        // It was had elsewhere. A move has brought it, or there is one directory for all.
        Some(_) => found.has_arrived || found.is_shared,
    }
}

/// What `node` says of a guest when the file at `path` is not known to be its disk.
pub fn what_is_wrong(guest: &Instance, node: &str, path: &str, id: &str, may_run: bool) -> String {
    let name = &guest.meta.name;
    if may_run {
        return format!(
            "{name} runs, and {path} on {node} is not known to be its root disk: do not stop or \
             move it before an operator has looked. Once it is down, it starts only if {FILE} \
             beside that file holds {id}"
        );
    }
    format!(
        "{path} on {node} is not known to be the root disk of {name}, so the guest stays down \
         until an operator decides. The file may be an old copy, or of another guest. If it is \
         the right one, write {id} to {FILE} beside it; if not, move it away. Nothing is changed \
         or deleted here. See \"When a root disk is not known to be the guest's\" in \
         docs/operating.md"
    )
}

#[cfg(test)]
#[path = "disk_id_tests.rs"]
mod tests;
