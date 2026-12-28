//! Which node reaches a volume.
//!
//! A pool that names a node is on that machine alone. Another one may well have a file
//! or a logical volume of the same name, left there by an earlier pool, and a node
//! cannot tell the two apart by the place. So it is told, on the attachment, and a
//! guest is not moved to where one of its volumes is not.

use serde::{Deserialize, Serialize};

use crate::{
    holdings::Read,
    resources::{Attachment, Instance, Pool, Volume},
    unread::{Told, Unread},
};

/// A pool that only one node reaches.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OnlyOn {
    pub pool: String,
    pub node: String,
}

impl OnlyOn {
    pub fn is_reached_by(&self, node: &str) -> bool {
        id_of(&self.node, "nodes/") == id_of(node, "nodes/")
    }

    /// `Ok` when `node` can open this volume. For an operator: it names all three.
    pub fn may_be_opened_on(&self, volume: &str, node: &str) -> Result<(), String> {
        if self.is_reached_by(node) {
            return Ok(());
        }
        let is_there = self.is_where(volume);
        Err(format!("{is_there}, so {node} cannot open it"))
    }

    fn is_where(&self, volume: &str) -> String {
        let Self { pool, node } = self;
        format!("{volume} is in {pool}, which only {node} reaches")
    }
}

/// A volume that only one node reaches.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Tied {
    pub volume: String,
    pub only_on: OnlyOn,
}

/// For an operator, as [`OnlyOn::may_be_opened_on`].
impl std::fmt::Display for Tied {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.only_on.is_where(&self.volume))
    }
}

fn id_of<'a>(name: &'a str, collection: &str) -> &'a str {
    let name = name.trim();
    name.strip_prefix(collection).unwrap_or(name)
}

/// Which node alone reaches this pool, or `None` when all of them do. That is also the
/// answer for a pool that does not exist or does not say. The error is the pool, when
/// it is there and cannot be read that far.
pub fn only_on(pool: &str, pools: Read<'_, Pool>) -> Result<Option<OnlyOn>, String> {
    let id = id_of(pool, "pools/");
    let is_it = |name: &str| id_of(name, "pools/") == id;
    let mut known = pools.objects.iter();
    let node = match known.find(|pool| is_it(&pool.meta.name.to_string())) {
        Some(pool) => pool.spec.node.as_str(),
        None => match pools.unread.iter().find(|pool| is_it(&pool.name)) {
            Some(pool) => match pool.text("spec/node") {
                Told::Is(node) => node,
                Told::Nothing => "",
                Told::Unknown if is_on_all(pool) => "",
                Told::Unknown => return Err(pool.name.clone()),
            },
            None => "",
        },
    };
    Ok((!node.trim().is_empty()).then(|| OnlyOn {
        pool: format!("pools/{id}"),
        node: id_of(node, "nodes/").to_string(),
    }))
}

/// A pool without a node is stored without that field, and its scope says that this is
/// what it means.
fn is_on_all(pool: &Unread) -> bool {
    let scope = pool.text("spec/scope");
    !pool.has("spec/node") && matches!(scope, Told::Is("Global" | "Region"))
}

/// The volumes of this guest that only one node reaches: what it boots from, what it
/// lists and what is attached to it. The error is the object that would say it and
/// cannot be read.
pub fn tied(
    guest: &Instance,
    attachments: Read<'_, Attachment>,
    volumes: Read<'_, Volume>,
    pools: Read<'_, Pool>,
) -> Result<Vec<Tied>, String> {
    let name = guest.meta.name.to_string();
    let mut its: Vec<String> = guest.spec.volumes.clone();
    its.push(guest.spec.boot_volume.clone());
    let attached = attachments.objects.iter();
    let attached = attached.filter(|a| a.spec.instance == name && !a.meta.is_deleting());
    its.extend(attached.map(|a| a.spec.volume.clone()));
    for unread in attachments.unread {
        if may_be_of(unread, &name) {
            match unread.text("spec/volume") {
                Told::Is(volume) => its.push(volume.to_string()),
                _ => return Err(unread.name.clone()),
            }
        }
    }
    its.retain(|volume| !volume.is_empty());
    its.sort();
    its.dedup();

    let mut tied = Vec::new();
    for volume in its {
        let mut known = volumes.objects.iter();
        let pool = match known.find(|v| v.meta.name.to_string() == volume) {
            Some(volume) => volume.spec.pool.as_str(),
            None => match volumes.unread.iter().find(|v| v.name == volume) {
                Some(unread) => match unread.text("spec/pool") {
                    Told::Is(pool) => pool,
                    Told::Nothing => continue,
                    Told::Unknown => return Err(unread.name.clone()),
                },
                None => continue,
            },
        };
        if let Some(only_on) = only_on(pool, pools)? {
            tied.push(Tied { volume, only_on });
        }
    }
    Ok(tied)
}

fn may_be_of(attachment: &Unread, guest: &str) -> bool {
    match attachment.text("spec/instance") {
        Told::Is(instance) => instance == guest,
        Told::Nothing => false,
        Told::Unknown => attachment.is_beside(guest),
    }
}

#[cfg(test)]
#[path = "reach_tests.rs"]
mod tests;
