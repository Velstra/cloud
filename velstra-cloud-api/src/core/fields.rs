//! Who writes each field of an object that is in a project.
//!
//! For every kind there is a list of what a member of the project may write. A
//! field that is not on it is the cell's, so a new one is closed until somebody
//! opens it here. An operator may write them all, and the controllers do not come
//! this way.
//!
//! What is judged is the value a document would leave behind and never that it
//! mentions a field, because a client may send an object back as it read it. The
//! exception is a field that names a machine: a tenant does not see those, and to
//! accept the right value would be to say which it is.

use serde_json::Value;
use velstra_cloud_model::{meta::ResourceName, resources::SHARED_WITH_EVERY_PROJECT};

use super::{Api, Identity, merge};
use crate::{
    collection::is_nothing,
    error::{ApiError, ApiResult},
};

/// Who writes a field.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Writer {
    /// Whoever may change the object. Other rules may bound the value.
    Project,
    /// Whoever makes the object, once. The sentence says what to do instead.
    Maker(&'static str),
    /// The cell. The project reads it, and the sentence says why it stops there.
    Cell(&'static str),
    /// The cell, and the project does not see it.
    Hidden(&'static str),
}

use Writer::{Cell, Hidden, Maker, Project};

type Fields = &'static [(&'static str, Writer)];

const WHICH_MACHINE: &str = "which machine runs a guest is the cell's decision — a tenant does not \
     see hosts and cannot pin to one";
const FROM_THE_VOLUME: &str = "where a disk is and what it may take follows from its volume and the \
     pool that holds it, and is kept here by the platform";
const ITS_POOL: &str = "a copy is in the pool that made it, and the platform writes down which";
const WHERE_IT_HANGS: &str = "what is above a project or a folder says who governs it, so it is \
     moved by a cell operator";
const LIFE_OF_AN_IMAGE: &str = "whether an image is still to be used is said by a cell operator";
const ANOTHER_VOLUME: &str = "a volume keeps the pool and the origin it was made with; make a new \
     volume from a snapshot or a backup of this one";
const ANOTHER_ATTACHMENT: &str = "an attachment joins one volume to one guest; delete it and make \
     another";
const ANOTHER_PORT: &str = "a port keeps its network, its subnet and its MAC address for as long as \
     it is there; make another port";
const ANOTHER_IMAGE: &str = "an image is the bytes it was made with; make another image";
const ANOTHER_COPY: &str = "a copy is of what it was made of; make another one";
const NOT_SAID: &str = "this field is set by a cell operator";

/// The list. Kinds that are not here are written by the cell only.
#[rustfmt::skip]
const FIELDS: &[(&str, Fields)] = &[
    ("attachments", &[
        ("volume", Maker(ANOTHER_ATTACHMENT)),
        ("instance", Maker(ANOTHER_ATTACHMENT)),
        ("read_only", Project),
        ("node", Hidden(WHICH_MACHINE)),
        ("at", Cell(FROM_THE_VOLUME)),
        ("limits", Cell(FROM_THE_VOLUME)),
    ]),
    ("backup-schedules", &[
        ("volume", Project),
        ("target", Project),
        ("every_hours", Project),
        ("keep", Project),
    ]),
    ("backups", &[
        ("volume", Maker(ANOTHER_COPY)),
        ("target", Maker(ANOTHER_COPY)),
        ("pool", Cell(ITS_POOL)),
        ("schedule", Cell("which schedule made a copy is written down by the schedule")),
    ]),
    ("captures", &[
        ("instance", Maker(ANOTHER_COPY)),
        ("target", Maker(ANOTHER_COPY)),
        ("label", Maker(ANOTHER_COPY)),
        ("node", Hidden(WHICH_MACHINE)),
    ]),
    ("floatingips", &[
        ("subnet", Project),
        ("instance", Maker("name the port the address should reach")),
        ("address", Project),
        ("port", Project),
        ("delivery", Project),
        ("announce", Project),
    ]),
    ("folders", &[
        ("display_name", Project),
        ("bindings", Project),
        ("parent", Cell(WHERE_IT_HANGS)),
    ]),
    ("images", &[
        ("family", Project),
        ("version", Project),
        ("format", Project),
        ("size_bytes", Project),
        ("source_url", Project),
        // With projects by name. All of them at once is the cell's to say.
        ("shared_with", Project),
        ("from", Maker(ANOTHER_IMAGE)),
        ("digest", Maker(ANOTHER_IMAGE)),
        ("signature", Maker(ANOTHER_IMAGE)),
        ("source_instance", Cell("which guest an image was made of is written down by the capture")),
        ("state", Cell(LIFE_OF_AN_IMAGE)),
        ("replacement", Cell(LIFE_OF_AN_IMAGE)),
    ]),
    ("instances", &[
        ("vcpus", Project),
        ("memory_mib", Project),
        ("flavor", Project),
        ("root_disk_gib", Project),
        ("image", Project),
        ("boot_volume", Maker("a guest keeps the disk it boots from; make another guest")),
        ("networks", Maker("a guest that is there has ports; change those")),
        ("desired_state", Project),
        ("ports", Project),
        ("volumes", Project),
        ("ssh_keys", Project),
        ("user_data", Project),
        ("placement_policy", Project),
        ("start_order", Project),
        ("start_delay_s", Project),
        ("on_node_loss", Project),
        ("console", Project),
        // Hardware is given to a project by its policy.
        ("devices", Project),
        ("node", Hidden(WHICH_MACHINE)),
    ]),
    ("load-balancers", &[
        ("network", Project),
        ("subnet", Project),
        ("vip", Project),
        ("listeners", Project),
        ("members", Project),
        ("draining", Project),
        ("session_affinity", Project),
    ]),
    ("networks", &[
        ("mtu", Project),
        // Bridges are given to a project by its policy.
        ("host_bridge", Project),
        ("vni", Cell("the number of a network is given out by the cell; leave it out")),
        ("external", Cell("only a cell operator may mark a network external. What the flag means \
             is that the prefixes on its subnets are real — routed to this cell by whoever is \
             above it — and that is not a claim a tenant can make about their own range.")),
        ("announce", Cell("how addresses are announced to the network above is the cell's answer")),
    ]),
    ("ports", &[
        ("network", Maker(ANOTHER_PORT)),
        ("subnet", Maker(ANOTHER_PORT)),
        ("mac", Maker(ANOTHER_PORT)),
        ("address", Project),
        ("security_groups", Project),
        ("node", Hidden(WHICH_MACHINE)),
        ("rate_limit_mbit", Cell("how much a port may carry is set by a cell operator")),
    ]),
    ("projects", &[
        ("display_name", Project),
        ("bindings", Project),
        ("parent", Cell(WHERE_IT_HANGS)),
        ("cell", Cell("which cell a project is at home in is a cell operator's decision")),
        ("quota", Cell("a project's quota is set by a cell operator; a project admin may not \
             change it")),
        ("policy", Cell("what a project may reach for is set by a cell operator; a project admin \
             works within it and may not widen it. Host bridges, hardware passthrough and public \
             addresses are the cell's to grant.")),
    ]),
    ("routers", &[("networks", Project)]),
    ("security-groups", &[("rules", Project)]),
    ("snapshot-schedules", &[
        ("volume", Project),
        ("every_hours", Project),
        ("keep", Project),
    ]),
    ("snapshots", &[
        ("pool", Cell(ITS_POOL)),
        ("schedule_uid", Cell("which schedule made a copy is written down by the schedule")),
    ]),
    ("subnets", &[
        ("network", Maker("a subnet stays in its network; make another subnet")),
        ("cidr", Project),
        ("gateway", Project),
        ("dns", Project),
        ("reserved", Project),
    ]),
    ("volumes", &[
        ("size_gib", Project),
        // What the volume asks for. The pool has the ceiling.
        ("limits", Project),
        ("pool", Maker(ANOTHER_VOLUME)),
        ("encryption_key", Maker(ANOTHER_VOLUME)),
        ("source_image", Maker(ANOTHER_VOLUME)),
        ("source_snapshot", Maker(ANOTHER_VOLUME)),
        ("source_backup", Maker(ANOTHER_VOLUME)),
    ]),
];

fn writer_of(kind: &str, field: &str) -> Writer {
    FIELDS
        .iter()
        .find(|(listed, _)| *listed == kind)
        .and_then(|(_, fields)| fields.iter().find(|(name, _)| *name == field))
        .map_or(Cell(NOT_SAID), |(_, writer)| *writer)
}

fn refused(writer: Writer, field: &str) -> ApiError {
    let error = match writer {
        Maker(instead) => ApiError::invalid(instead),
        Cell(why) | Hidden(why) => ApiError::forbidden(why),
        Project => ApiError::forbidden(NOT_SAID),
    };
    error.at(format!("spec.{}", crate::json::to_camel(field)))
}

/// Absent, `null`, empty and zero all say that nothing was chosen.
fn is_same(before: Option<&Value>, after: Option<&Value>) -> bool {
    let (before, after) = (
        before.unwrap_or(&Value::Null),
        after.unwrap_or(&Value::Null),
    );
    before == after || (is_nothing(before) && is_nothing(after))
}

/// A disk, or the guest that has one, that is named from outside.
struct Held {
    by: &'static str,
    field: &'static str,
    kind: &'static str,
    /// Whether an operator may name one of another project, as for a copy that is
    /// brought back somewhere else.
    is_moved_by_operators: bool,
}

const fn opened(by: &'static str, field: &'static str, kind: &'static str) -> Held {
    Held {
        by,
        field,
        kind,
        is_moved_by_operators: false,
    }
}

const fn copied(by: &'static str, field: &'static str, kind: &'static str) -> Held {
    Held {
        by,
        field,
        kind,
        is_moved_by_operators: true,
    }
}

/// What is opened or copied is of the same project: a disk is not somebody's to
/// use because they may read that it is there. An image is what is shared.
const HELD: &[Held] = &[
    opened("attachments", "instance", "instances"),
    opened("attachments", "volume", "volumes"),
    opened("captures", "instance", "instances"),
    opened("instances", "volumes", "volumes"),
    copied("backup-schedules", "volume", "volumes"),
    copied("backups", "volume", "volumes"),
    copied("snapshot-schedules", "volume", "volumes"),
    copied("volumes", "source_backup", "backups"),
    copied("volumes", "source_snapshot", "volumes"),
];

impl Api {
    /// Whether what this spec says is of its own project, where it has to be.
    pub(super) fn refuse_what_is_not_beside_it(
        &self,
        kind: &str,
        spec: &Value,
        project: Option<&str>,
        who: &Identity,
    ) -> ApiResult<()> {
        let project = project.unwrap_or_default();
        let is_operator = self.is_operator(who);
        for held in HELD.iter().filter(|held| held.by == kind) {
            if is_operator && held.is_moved_by_operators {
                continue;
            }
            let said = spec.get(held.field).unwrap_or(&Value::Null);
            let names = said
                .as_array()
                .map_or(std::slice::from_ref(said), Vec::as_slice);
            let its = format!("{project}/{}/", held.kind);
            let elsewhere = names
                .iter()
                .filter_map(Value::as_str)
                // What is no name of anything is said to be none by its shape.
                .filter(|name| ResourceName::parse(name).is_ok())
                .find(|name| !name.starts_with(&its));
            if let Some(name) = elsewhere {
                let why = format!("`{name}` is not one of the {} of {project}", held.kind);
                let at = format!("spec.{}", crate::json::to_camel(held.field));
                return Err(ApiError::invalid(why).at(at));
            }
        }
        Ok(())
    }

    /// Whether an image is offered to every project, by somebody who has one.
    pub(super) async fn refuse_to_share_with_everybody(
        &self,
        name: &ResourceName,
        spec: &Value,
        who: &Identity,
    ) -> ApiResult<()> {
        let is_for_all = |spec: &Value| {
            let shared = spec.get("shared_with").and_then(Value::as_array);
            shared.is_some_and(|with| with.iter().any(|p| p == SHARED_WITH_EVERY_PROJECT))
        };
        if self.is_operator(who) || !is_for_all(spec) {
            return Ok(());
        }
        let stored = self.collection("images")?.get(&name.to_string()).await?;
        if stored.is_some_and(|image| is_for_all(&image["spec"])) {
            return Ok(());
        }
        Err(ApiError::forbidden(
            "an image for every project is published by a cell operator; name the projects this \
             one is shared with",
        )
        .at("spec.sharedWith"))
    }

    /// For a new object: `spec` is what was sent, laid over what one begins with.
    pub(super) fn judge_the_fields_of_a_new_one(
        &self,
        kind: &str,
        spec: &Value,
        who: &Identity,
    ) -> ApiResult<()> {
        if self.is_operator(who) {
            return Ok(());
        }
        let collection = self.collection(kind)?;
        let (begins_with, spec) = (collection.empty_spec(), collection.settled(spec)?);
        for (field, value) in spec.as_object().into_iter().flatten() {
            let writer = writer_of(kind, field);
            let is_theirs = matches!(writer, Project | Maker(_));
            if !is_theirs && !is_same(begins_with.get(field), Some(value)) {
                return Err(refused(writer, field));
            }
        }
        Ok(())
    }

    /// Asked before the change is read at all: the answer is the same for the
    /// machine it is on, for another one and for what is no name of any.
    pub(super) fn refuse_a_machine(
        &self,
        kind: &str,
        changes: &Value,
        who: &Identity,
    ) -> ApiResult<()> {
        let mut said = changes.as_object().into_iter().flat_map(|c| c.keys());
        let is_hidden = |field: &&String| matches!(writer_of(kind, field), Hidden(_));
        match said.find(is_hidden).filter(|_| !self.is_operator(who)) {
            Some(field) => Err(refused(writer_of(kind, field), field)),
            None => Ok(()),
        }
    }

    /// A message without a mask carries every field there is. A tenant is not
    /// shown which machine it is, so an empty one there is one nobody named.
    pub(crate) fn leave_out_a_machine_not_named(
        &self,
        kind: &str,
        spec: &mut Value,
        who: &Identity,
    ) {
        if let Some(spec) = spec.as_object_mut().filter(|_| !self.is_operator(who)) {
            spec.retain(|field, value| {
                !matches!(writer_of(kind, field), Hidden(_)) || !is_nothing(value)
            });
        }
    }

    /// For a change. Of the fields the project does not write, those that are
    /// sent back as they are, are taken out: written, they would undo what the
    /// cell decided in the meantime.
    pub(super) async fn judge_the_fields_of_a_change(
        &self,
        name: &ResourceName,
        changes: Value,
        who: &Identity,
    ) -> ApiResult<Value> {
        let kind = name.collection();
        let Value::Object(mut changes) = changes else {
            return Ok(changes);
        };
        if self.is_operator(who) {
            return Ok(Value::Object(changes));
        }
        let mut theirs = serde_json::Map::new();
        for field in changes.keys().cloned().collect::<Vec<_>>() {
            match writer_of(kind, &field) {
                Project => theirs.extend(changes.remove_entry(&field)),
                Maker(_) | Cell(_) | Hidden(_) => {}
            }
        }
        if changes.is_empty() {
            return Ok(Value::Object(theirs));
        }
        let collection = self.collection(kind)?;
        // One that is gone is said to be by the write.
        let Some(stored) = collection.get(&name.to_string()).await? else {
            return Ok(Value::Object(theirs));
        };
        let before = &stored["spec"];
        let mut after = before.clone();
        merge(&mut after, &Value::Object(changes.clone()));
        // Cleared is what an object begins with.
        let mut whole = collection.empty_spec();
        merge(&mut whole, &after);
        let after = collection.settled(&whole)?;
        match changes
            .keys()
            .find(|field| !is_same(before.get(field.as_str()), after.get(field.as_str())))
        {
            Some(field) => Err(refused(writer_of(kind, field), field)),
            None => Ok(Value::Object(theirs)),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use velstra_cloud_model::place::{KINDS, Maker as MadeBy, Place};
    use velstra_cloud_store::MemoryStore;

    use super::*;
    use crate::StaticTokenVerifier;

    /// Kinds no member of a project writes at all, which is judged by their place
    /// or for the kind as a whole.
    fn is_the_cells(kind: &velstra_cloud_model::place::Kind) -> bool {
        let is_governed = matches!(kind.name, "projects" | "folders");
        kind.maker == MadeBy::Platform
            || kind.name == "migrations"
            || (kind.place == Place::Cell && !is_governed)
    }

    /// A field that is new, or gone, is looked at here.
    #[test]
    fn every_field_a_project_could_write_has_its_writer() {
        let verifier = Arc::new(StaticTokenVerifier::single("t"));
        let api = Api::new(Arc::new(MemoryStore::new()), "eu", "cell-1", verifier);
        let mut wrong = Vec::new();
        for kind in KINDS {
            let listed: Vec<&str> = FIELDS
                .iter()
                .filter(|(name, _)| *name == kind.name)
                .flat_map(|(_, fields)| fields.iter().map(|(name, _)| *name))
                .collect();
            let has = match is_the_cells(kind) {
                true => Vec::new(),
                false => api.collection(kind.name).unwrap().spec_fields().to_vec(),
            };
            for field in has.iter().filter(|f| !listed.contains(f)) {
                wrong.push(format!("{}.{field} is not in the list", kind.name));
            }
            for field in listed.iter().filter(|f| !has.contains(f)) {
                wrong.push(format!("{}.{field} is in the list only", kind.name));
            }
        }
        assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
    }
}
