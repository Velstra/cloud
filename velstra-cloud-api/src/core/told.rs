//! What a project reads of its objects, and what stays with the operators.
//!
//! The status of an object is written for whoever runs the cell: it names machines,
//! repeats what a tool said and quotes a maintenance note. A project reads the same
//! status and why, and none of that. It is taken off when the object is read, so it
//! holds for what is stored already.
//!
//! A sentence is handed on when its reason is on the list of those that speak of
//! nothing but the project's own objects ([`OWN_WORDS`]). For the others there is a
//! sentence here. A reason that nobody has put into either place says that the
//! operators can read why.

use std::collections::BTreeMap;

use serde_json::Value;
use velstra_cloud_model::{
    assignment::Assignee,
    authz::Verb,
    ha::NotRecoverable,
    handover::is_kept_by_the_cell,
    letting_go::{DISK_NOT_DELETED, NOT_TAKEN_DOWN},
    meta::ResourceName,
    reconcile::kind_of,
};

use super::{Api, Filter, governing_project, is_local_source, joined, ranges};
use crate::{
    auth::Identity,
    collection::written_by_the_cell,
    error::{ApiError, ApiResult, Code},
};

/// Said where nothing else fits.
const ASK: &str = "the operators of this cell can read why";

/// Said of a guest that is neither placed nor recovered on a guess.
const WHERE_IS_UNKNOWN: &str = "it cannot be told at the moment where its volumes can be opened";

/// Said of a copy that was read back and found wanting.
const NOT_READ_BACK: &str = "the copy could not be read back as it was written; the operators of \
                             this cell can read why";

/// Said of a port that is not opened before its rules are in force, and of its guest.
const NOT_FILTERED: &str = "nothing passes a port before its rules are in force, and that is not \
                            confirmed yet; it goes on by itself";

/// The reasons whose sentence names the project's own objects and no machine.
const OWN_WORDS: &[&str] = &[
    // Of any object.
    "",
    "Done",
    "InUse",
    "NotOfThisProject",
    "NumberTaken",
    "Ready",
    "Released",
    "TearingDown",
    "Working",
    // Guests, their disks and their ports.
    "AddressNotAllowed",
    "Addressed",
    "Converging",
    "Detaching",
    "Filtered",
    "Fits",
    "InPlace",
    "ModuleMissing",
    "NoReport",
    "NoRules",
    "NoSuchSubnet",
    "NotOpen",
    "OverQuota",
    "Starting",
    "Stopped",
    "Stopping",
    "SubnetFull",
    "SubnetNotAddressable",
    "Unused",
    "VmFailed",
    "WaitingForVolumes",
    "WrongPlace",
    // Volumes and their copies.
    "Destroying",
    "Growing",
    "InvalidSource",
    "NoDisk",
    "NoSource",
    "OwnerMissing",
    "Preparing",
    "Provisioning",
    "SnapshotsDependOnIt",
    "SourceMissing",
    "SourceUnavailable",
    "Taking",
    "Unverifiable",
    "Vanished",
    "WillNotShrink",
    // Images.
    "InvalidDigest",
    "NotCaptured",
    "VerificationFailed",
    "Verifying",
    // Networks and what is on them.
    "Allocated",
    "CleanupFailed",
    "CleanupUnavailable",
    "ForwardingUnverified",
    "Held",
    "InForce",
    "Incomplete",
    "Invalid",
    "MembersNotAllowed",
    "Mirrored",
    "NoDataPlane",
    "NoFabric",
    "NoSuchPort",
    "NodeNetwork",
    "PortUnreadable",
    "PortsPending",
    "Reserved",
    "Unmirrorable",
];

/// Part of a stored sentence, and what a project reads instead. The first one that is
/// found counts. Nothing of the stored sentence is handed on.
type Phrases = &'static [(&'static str, &'static str)];

/// Why no machine takes a guest: see `Rejected` in the model.
const NOT_PLACED: Phrases = &[
    ("no node exists", "it has none"),
    ("draining", "out of service"),
    ("not ready", "out of service"),
    ("silent for ", "out of service"),
    ("out of service for ", "out of service"),
    (
        "its hypervisor starts no guests",
        "not able to start guests",
    ),
    (
        "it cannot put its firewall in force",
        "not able to start guests",
    ),
    (
        "it cannot apply security-group rules",
        "not able to apply security groups",
    ),
    (" vcpus free, ", "not enough processors free"),
    (" MiB free, ", "not enough memory free"),
    (
        "no single NUMA node holds ",
        "not enough memory in one piece",
    ),
    ("missing label ", "without a label the guest asks for"),
    (
        "already runs a member of ",
        "one of the guest's anti-affinity group is there",
    ),
    (
        ", and this guest asked to be with it",
        "the others of the guest's group are elsewhere",
    ),
    ("cpu is ", "another processor than the guest needs"),
    ("cpu unknown", "another processor than the guest needs"),
    ("the guest is ", "another processor than the guest needs"),
    (
        "cannot present a CPU other than its own",
        "another processor than the guest needs",
    ),
    (
        "it presents a different cpu",
        "another processor than the guest needs",
    ),
    ("there is no device class ", "no such device class"),
    ("no free ", "no device of the class free"),
    ("no further ", "no device of the class free"),
    (" here", "no device of the class free"),
    (
        "overlaps a network ",
        "the range of the guest's subnet is in use there",
    ),
    (
        ", which only ",
        "a volume of the guest is in a pool that is not reached from there",
    ),
];

const MOVES: &str = "it is being moved to another machine, and nothing is done until it is clear \
                     where it runs";

const VOLUMES_FOLLOW: &str = "the machine it moves to does not have its volumes ready yet, and it \
                              runs on where it is";

/// Why the machine of an object did not do what is asked of it.
const NOT_DONE: Phrases = &[
    (
        " is not known to be its root disk: do not stop or move it ",
        "its machine cannot tell whether it runs from its own root disk. Do not stop or move it \
         before an operator has looked",
    ),
    (
        " is not known to be the root disk of ",
        "its machine has a disk for it and cannot tell whether that is its own, so it stays \
         down. An operator has to decide",
    ),
    (
        ": do not stop or move it before ",
        "its root disk was removed from its machine while it runs. Save what is on it before it \
         is stopped or moved; it gets no new one",
    ),
    (
        " and a guest that had one gets no new one ",
        "its root disk is not on the machine it is on, so it stays down and gets no new one. An \
         operator has to bring the disk there",
    ),
    (" stays closed for now: ", NOT_FILTERED),
    ("there is no device class ", "there is no such device class"),
    (
        "is not an id of a device class",
        "it names a device class by something that is not an id",
    ),
    (
        "could not read the device class",
        "the device class it asks for cannot be read at the moment",
    ),
    (
        "wants a PCI device and this machine runs",
        "its machine gives guests no devices",
    ),
    (
        "which devices are free",
        "its machine cannot say at the moment which devices are free",
    ),
    ("this guest is being moved to ", MOVES),
    (" while it is being moved to ", MOVES),
    (" while it was being moved to ", MOVES),
    (" is on its way in; it is not started ", MOVES),
    (
        " could not be ended here: ",
        "it runs on another machine now, and an old copy of it has not ended yet",
    ),
    (
        " was fenced after this guest had arrived there; ",
        "an old copy of it has to end before it is started again",
    ),
    (
        " and no further one is begun; ",
        "it could not be moved to another machine, and that is not tried again by itself",
    ),
    (
        ", so no guest is given it: ",
        "a disk of the guest cannot be used on its machine at the moment",
    ),
    (
        " migration with the mode Reboot",
        "a volume that is attached to it cannot go along while it runs, and it runs on where it \
         is. Detach the volume, or move the guest with the mode Reboot",
    ),
    (
        " is being detached from this guest",
        "a volume is being detached from it, and it is not moved before that is done",
    ),
    (
        " is read-only was changed while it was attached",
        "whether a volume is read-only was changed while it was attached. Detach the volume and \
         attach it again",
    ),
    (" since its attachment was changed", VOLUMES_FOLLOW),
    (
        ", which only ",
        "a volume of this guest is in a pool that the other machine does not reach. An operator \
         has to say where the guest goes",
    ),
    ("the receiver on ", VOLUMES_FOLLOW),
    (" would not be the same device on ", VOLUMES_FOLLOW),
    ("of memory left", "its machine has not enough memory left"),
    (
        "nothing has attached it yet",
        "its boot volume is not attached yet. That is done once it is ready and no other guest \
         has it",
    ),
    (
        "so there is nothing to boot from",
        "its boot volume is not ready yet",
    ),
    (
        "has not been placed by its pool yet",
        "the volume is not ready yet",
    ),
    (
        "open at a place that is not the volume's own",
        "a disk of the guest is open at a place that is not the volume's own",
    ),
    (
        "carries no signature",
        "its image carries no signature, and its machine takes signed images only",
    ),
    (
        "carries a signature",
        "the signature of its image cannot be checked",
    ),
    ("is not fetched: ", "the signature of its image was refused"),
    (
        "is not in the cell any more",
        "its image is not there any more",
    ),
    (
        "carries a rule this node cannot program",
        "a rule of its security groups cannot be applied",
    ),
    ("gets no wire", "its port has no network yet"),
    (
        "already belongs to another port",
        "its port has no network yet",
    ),
    (
        "does not know the guest's CPU model",
        "its machine cannot present the processor the guest asks for",
    ),
    (
        "a disk of the guest could not be opened",
        "a disk of the guest could not be opened on its machine",
    ),
    (
        "does not have enough memory for the guest",
        "its machine has not enough memory left",
    ),
    (
        "a device the guest needs is not available",
        "a device the guest needs is not available on its machine",
    ),
    (
        "the hypervisor ended; the operator sees",
        "the guest ended as soon as it was started; the operators of this cell can read why",
    ),
];

/// The fields that are the cell's: a machine, a place on one or in Ceph, or what opens
/// it. `node` is one of them in both halves of every kind.
const OF_THE_CELL: &[(&str, &str, &[&str])] = &[
    ("attachments", "spec", &["at", "only_on"]),
    ("backups", "status", &["agent"]),
    // Every hypervisor reads it there, and it is a credential.
    ("ceph-clusters", "status", &["client_keyring"]),
    ("images", "status", &["cached_on", "fetching_on"]),
    // Which classes a guest asks for, and how many of each, is in its `spec`.
    ("instances", "status", &["devices", "vmm_pid"]),
    ("ports", "status", &["tap_device"]),
    ("volumes", "status", &["at"]),
];

/// Where an image comes from that is a file on the machines of the cell, for a project:
/// the file without its directory. Nothing for any other source.
pub(super) fn local_source(url: &str) -> Option<String> {
    let (_, file) = url.rsplit_once('/').unwrap_or_default();
    is_local_source(url).then(|| format!("file:///{file}"))
}

/// Shorten the sources of an image, and answer with the directories.
fn take_the_directories(image: &mut Value) -> Vec<String> {
    let mut taken = Vec::new();
    for field in ["/spec/source_url", "/status/verified_source_url"] {
        let Some(url) = image.pointer_mut(field) else {
            continue;
        };
        let source = url.as_str().unwrap_or_default();
        let Some(told) = local_source(source) else {
            continue;
        };
        let path = source.trim_start().get(5..).unwrap_or_default();
        let path = path.strip_prefix("//").unwrap_or(path);
        let (directory, _) = path.rsplit_once('/').unwrap_or_default();
        taken.push(directory.to_string());
        *url = told.into();
    }
    taken.retain(|directory| !directory.is_empty());
    taken
}

/// Take off an object what is for the operators of the cell.
pub(super) fn to_a_project(kind: &str, document: &mut Value) {
    let mut taken = take_what_is_the_cells(kind, document);
    if kind == "images" {
        taken.extend(take_the_directories(document));
    }
    let target = document["spec"]["target"].as_str().unwrap_or_default();
    let target = kind_of(target).to_string();
    let reader = Reader::of(document, taken);
    let Some(status) = document.get_mut("status") else {
        return;
    };
    let conditions = status.get_mut("conditions").and_then(Value::as_array_mut);
    for condition in conditions.into_iter().flatten() {
        let text = |field: &str| condition[field].as_str().unwrap_or_default();
        let (is_true, reason, message) =
            (text("status") == "True", text("reason"), text("message"));
        let said = match (kind, reason) {
            ("operations", "Failed") => reader.error(&target, message),
            _ => reader.message(kind, reason, message, is_true),
        };
        condition["message"] = said.into();
    }
    if kind == "operations"
        && let Some(error) = status["error"].as_str()
    {
        status["error"] = reader.error(&target, error).into();
    }
    if kind == "backups" && status["verify_error"].is_string() {
        status["verify_error"] = NOT_READ_BACK.into();
    }
}

/// Remove the fields that are the cell's, and answer with what was in them.
fn take_what_is_the_cells(kind: &str, document: &mut Value) -> Vec<String> {
    let mut taken = take_the_labels_of_the_cell(document);
    for half in ["spec", "status"] {
        let Some(part) = document.get_mut(half).and_then(Value::as_object_mut) else {
            continue;
        };
        let more = OF_THE_CELL.iter();
        let more = more.filter(|(of, its, _)| *of == kind && *its == half);
        let more = more.flat_map(|(_, _, fields)| fields.iter());
        for field in ["node"].iter().chain(more) {
            match part.remove(*field) {
                Some(Value::String(one)) => taken.push(one),
                Some(Value::Array(several)) => {
                    let several = several.iter().filter_map(Value::as_str);
                    taken.extend(several.map(str::to_string));
                }
                _ => {}
            }
        }
    }
    // A guest sees its own hardware, so the machine type stays. Which release the cell
    // runs is for those who upgrade it.
    let process = document.pointer_mut("/status/hypervisor");
    if let Some(process) = process.and_then(Value::as_object_mut) {
        process.remove("version");
    }
    taken.retain(|one| !one.is_empty());
    taken
}

/// The labels with which the cell notes on which machines a guest was.
fn take_the_labels_of_the_cell(document: &mut Value) -> Vec<String> {
    let mut taken = Vec::new();
    let labels = document.get_mut("meta").and_then(|m| m.get_mut("labels"));
    if let Some(labels) = labels.and_then(Value::as_object_mut) {
        labels.retain(|label, machines| {
            let is_kept = is_kept_by_the_cell(label);
            if is_kept {
                let machines = machines.as_str().unwrap_or_default().split(',');
                taken.extend(machines.map(str::to_string));
            }
            !is_kept
        });
    }
    taken
}

/// Whose object it is, what it names itself, and what was taken off it.
struct Reader {
    project: String,
    spec: String,
    taken: Vec<String>,
}

impl Reader {
    fn of(document: &Value, taken: Vec<String>) -> Self {
        let name = joined(&document["meta"]["name"]).unwrap_or_default();
        let mut parts = name.split('/');
        let project = match (parts.next(), parts.next()) {
            (Some("projects"), Some(id)) => format!("projects/{id}"),
            _ => String::new(),
        };
        Self {
            project,
            spec: document["spec"].to_string(),
            taken,
        }
    }

    /// What an operation says that failed: the reason of its target and the sentence.
    fn error(&self, target: &str, error: &str) -> String {
        match error.split_once(": ") {
            Some((reason, message)) => {
                format!("{reason}: {}", self.message(target, reason, message, false))
            }
            None => self.own(error),
        }
    }

    fn message(&self, kind: &str, reason: &str, message: &str, is_true: bool) -> String {
        if message.is_empty() {
            return String::new();
        }
        let said = match (kind, reason) {
            ("ports", "Programmed") => "programmed and carried",
            ("ports", "NotProgrammed") => "the guest that uses it is not up yet",
            ("ports", "PortNotFiltered") => NOT_FILTERED,
            // The node's own networks, and what it reaches where.
            ("ports", "AddressRangeOnNode") => ranges::ON_NODE,
            ("ports", "AddressRangeReserved") => ranges::RESERVED,
            ("ports", "AddressRangeInUse") => ranges::IN_USE,
            ("ports", "NodeNetworksUnknown") => ranges::UNKNOWN,
            ("migrations", "GivenUp") => {
                "the machine it was to go to stopped answering, so it was given up and the guest \
                 stays where it was"
            }
            ("migrations", "RootDiskIsNotShared") => {
                "the guest stays where it is: its root disk cannot follow it to the other machine"
            }
            ("instances", "NoValidHost") => return not_placed(message),
            ("instances", "VolumesUnreadable") => WHERE_IS_UNKNOWN,
            ("instances", "Scheduled") => "placed, and its machine has not reported yet",
            (_, "ActionFailed") => {
                let first = NOT_DONE.iter().find(|(part, _)| message.contains(part));
                let known = short_of_devices(message).or(first.map(|(_, said)| *said));
                return known.map_or_else(
                    || format!("its machine could not do what is asked; {ASK}"),
                    str::to_string,
                );
            }
            ("instances", "HandedOver") => {
                "it was handed over to another machine, and is ready when that one has taken it \
                 over"
            }
            ("instances", "OwnershipUnknown") => {
                "its machine cannot tell at the moment whether it may run the guest"
            }
            ("instances", DISK_NOT_DELETED | NOT_TAKEN_DOWN) => {
                "its machine could not delete it yet, and tries again by itself. If that lasts, \
                 the operators of this cell can read why"
            }
            (_, "FetchingImage") => "the image is being fetched",
            (_, "CopyingDisk") => "the disk is being copied",
            (_, "TooLarge") => {
                "the network's MTU is larger than its machine can send, so large packets of this \
                 guest are dropped. Lower the network's MTU"
            }
            ("load-balancers", "Served") => return self.own(&served(message)),
            ("load-balancers", "MembersNotReady") | ("floatingips", "NoPort" | "PortNotReady") => {
                return self.own(&without_places(message));
            }
            ("load-balancers", "Programmed") | ("images", "Verified" | "Captured") => {
                return self.own(message);
            }
            ("backups", "Verified") => "read back, and it matches",
            (_, known) if OWN_WORDS.contains(&known) => return self.own(message),
            _ if is_true => "",
            _ => ASK,
        };
        said.to_string()
    }

    /// The sentence, unless it names what this project does not know of.
    fn own(&self, message: &str) -> String {
        let is_strange = |word: &str| {
            let word = word.trim_end_matches('.');
            let is_its_own = || {
                let rest = word.strip_prefix(&self.project);
                !self.project.is_empty()
                    && rest.is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
            };
            word.starts_with("nodes/")
                || self.taken.iter().any(|taken| taken == word)
                || (word.starts_with("projects/") && !is_its_own() && !self.spec.contains(word))
        };
        let between = |c: char| c.is_whitespace() || "\"'`,;:()[]".contains(c);
        // A place is more than one word.
        let is_place = |taken: &&String| taken.contains([':', '/']);
        let mut places = self.taken.iter().filter(is_place);
        let names_a_place = places.any(|place| message.contains(place.as_str()));
        match names_a_place || message.split(between).any(is_strange) {
            true => ASK.to_string(),
            false => message.to_string(),
        }
    }
}

/// What a `pci::Shortfall` says, if the sentence is one. Taken as a whole: each word of it
/// is in other sentences too.
fn short_of_devices(message: &str) -> Option<&'static str> {
    let (said, _which) = message.split_once(" — ").unwrap_or((message, ""));
    let what = said.strip_prefix("no ")?.strip_suffix(" here")?;
    match what.split(' ').collect::<Vec<_>>()[..] {
        ["free", _] => Some("no device of the class it asks for is free on its machine"),
        ["further", _] => Some("its machine has fewer devices of the class than it asks for"),
        [_] => Some("its machine has no device of the class it asks for"),
        _ => None,
    }
}

/// Why a guest is not started elsewhere, for whoever does not know the machines.
pub(super) fn not_recoverable(why: &NotRecoverable) -> String {
    let said = match why {
        NotRecoverable::PolicyIsLeave => "its policy is to leave it where it is",
        NotRecoverable::NotQuietLongEnough { .. } => {
            "its machine has not been silent for long enough"
        }
        NotRecoverable::NodeDoesNotFence { .. } => {
            "the operators of this cell bring guests of its machine back by hand"
        }
        NotRecoverable::HoldsDevices { .. } => {
            "it holds devices, which exist only on the machine it is on"
        }
        NotRecoverable::DiskOutOfPlace { .. } => {
            "it had a disk open at a place that is not its volume's own. Somebody has to look at \
             what is there first. It is recovered once its desired state is Stopped, and can be \
             started then"
        }
        NotRecoverable::RootDiskOutOfReach { .. } => {
            "its root disk is only on the machine it is on. It is started there once that is back"
        }
        NotRecoverable::NotRunning => "it is not running",
        NotRecoverable::FenceNotConfirmed { .. } => {
            "the operators of this cell have not confirmed yet that its machine is off"
        }
        NotRecoverable::MayRunAtTheDestination { .. }
        | NotRecoverable::MigrationNotSettled { .. }
        | NotRecoverable::MigrationUnreadable { .. } => return why.without_the_migration(),
        NotRecoverable::VolumeOutOfReach { .. } => {
            "it has a volume in a pool that only its machine reaches. It is started there once \
             that is back"
        }
        NotRecoverable::VolumesUnreadable { .. } => WHERE_IS_UNKNOWN,
    };
    said.to_string()
}

fn not_placed(message: &str) -> String {
    let mut why: Vec<&str> = Vec::new();
    for (part, said) in NOT_PLACED {
        if message.contains(part) && !why.contains(said) {
            why.push(said);
        }
    }
    let none = "no machine of this cell takes the guest now";
    match why.is_empty() {
        true => none.to_string(),
        false => format!("{none}: {}", why.join("; ")),
    }
}

/// `answered on <machines>. <the members that are left out>`
fn served(message: &str) -> String {
    match message.split_once(". ") {
        Some((_, rest)) => format!("answered. {rest}"),
        None => "answered".to_string(),
    }
}

/// `<port> is placed on <machine> but ...`, as often as it is there.
fn without_places(message: &str) -> String {
    const PLACED: &str = " is placed on ";
    let mut parts = message.split(PLACED);
    let mut said = parts.next().unwrap_or_default().to_string();
    for part in parts {
        said.push_str(" is placed");
        let rest = part.split_once(' ').map_or("", |(_, rest)| rest);
        if !rest.is_empty() {
            said.push(' ');
            said.push_str(rest);
        }
    }
    said
}

/// The name of `other` for whoever has `mine`, and `else_said` when it is of another
/// project.
pub(super) fn name_or(other: &str, mine: &ResourceName, else_said: &str) -> String {
    let is_beside = ResourceName::parse(other)
        .is_ok_and(|other| governing_project(&other) == governing_project(mine));
    match is_beside {
        true => other.to_string(),
        false => else_said.to_string(),
    }
}

/// An object that names another one, or may.
pub(super) struct Holder {
    name: String,
    is_read: bool,
}

impl Holder {
    pub fn read(name: String) -> Self {
        Self {
            name,
            is_read: true,
        }
    }

    pub fn unread(name: &str) -> Self {
        Self {
            name: name.to_string(),
            is_read: false,
        }
    }
}

/// How many are named before the rest is a number.
const NAMED: usize = 5;

impl Api {
    /// Refuse a change that says anything of a label its sender is not told. The answer is
    /// the same for the right value, for another one and for none.
    pub(super) fn refuse_a_label_not_told(&self, labels: &Value, who: &Identity) -> ApiResult<()> {
        let mut said = labels.as_object().into_iter().flat_map(|l| l.keys());
        match said.find(|label| is_kept_by_the_cell(label)) {
            Some(label) if !self.may_see_machines(who) => Err(written_by_the_cell(label)),
            _ => Ok(()),
        }
    }

    /// The same for a list or a watch that is narrowed by one, or by a machine.
    pub(super) fn refuse_to_narrow_by_what_is_not_told(
        &self,
        filter: &Filter,
        who: &Identity,
    ) -> ApiResult<()> {
        if matches!(filter.assignee, Some(Assignee::Node(_))) && !self.may_see_machines(who) {
            return Err(ApiError::invalid(
                "node is for the operators of this cell, and narrows nothing for a project",
            )
            .at("node"));
        }
        let mut terms = filter.labels.iter().map(|term| &term.key);
        match terms.find(|label| is_kept_by_the_cell(label)) {
            Some(label) if !self.may_see_machines(who) => Err(ApiError::invalid(format!(
                "{label} is for the operators of this cell, and narrows nothing for a project"
            ))
            .at("labels")),
            _ => Ok(()),
        }
    }

    /// These objects for `who`: by name those that they may read, and the rest as a
    /// number.
    pub(super) async fn named_to(&self, who: &Identity, held_by: &[Holder]) -> ApiResult<String> {
        let mut said = Vec::new();
        let (mut more, mut hidden) = (0usize, 0usize);
        let mut judged: BTreeMap<(Option<String>, String), bool> = BTreeMap::new();
        for Holder { name, is_read } in held_by {
            match self.may_be_named(who, name, &mut judged).await? {
                false => hidden += 1,
                true if said.len() == NAMED => more += 1,
                true if *is_read => said.push(name.clone()),
                true => said.push(format!("{name} (which cannot be read)")),
            }
        }
        let mut said = said.join(", ");
        if more > 0 {
            said.push_str(&format!(" and {more} more"));
        }
        if hidden > 0 {
            let and = if said.is_empty() { "" } else { ", and by " };
            let objects = if hidden == 1 { "object" } else { "objects" };
            said.push_str(&format!("{and}{hidden} {objects} that you may not read"));
        }
        Ok(said)
    }

    /// One answer for all of a kind in one project: a delete may be held by thousands.
    async fn may_be_named(
        &self,
        who: &Identity,
        name: &str,
        judged: &mut BTreeMap<(Option<String>, String), bool>,
    ) -> ApiResult<bool> {
        let Ok(name) = ResourceName::parse(name) else {
            return Ok(self.is_operator(who));
        };
        let project = governing_project(&name);
        let of = (project, name.collection().to_string());
        if let Some(known) = judged.get(&of).filter(|_| of.0.is_some()) {
            return Ok(*known);
        }
        let may = match self.judge(who, Verb::Read, &name, name.collection()).await {
            Ok(()) => true,
            Err(error) if error.code == Code::PermissionDenied => false,
            Err(error) => return Err(error),
        };
        judged.insert(of, may);
        Ok(may)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use velstra_cloud_model::{
        backup::BackupStatus,
        ceph::CephClusterStatus,
        cpu::{CpuLevel, CpuMismatch},
        filtering::CannotFilter,
        pci::{NotOfferable, Shortfall},
        reconcile::{Explanation, Rejected, unschedulable_condition},
        resources::{AttachmentSpec, InstanceStatus, PortStatus, VolumeStatus},
    };

    use super::*;

    const NODE: &str = "rack7-hv3";
    const NOTE: &str = "waiting for Miller of projects/p2";

    fn tied() -> velstra_cloud_model::reach::Tied {
        velstra_cloud_model::reach::Tied {
            volume: "projects/p1/volumes/data".into(),
            only_on: velstra_cloud_model::reach::OnlyOn {
                pool: "pools/rack7-local".into(),
                node: NODE.into(),
            },
        }
    }

    /// Every way a machine can refuse a guest. A new one does not compile until it is
    /// in the match, and then it belongs into the list and into [`NOT_PLACED`].
    fn every_refusal() -> Vec<Rejected> {
        let is_known = |why: &Rejected| match why {
            Rejected::Unschedulable
            | Rejected::NotReady
            | Rejected::StartsNoGuests
            | Rejected::Silent { .. }
            | Rejected::CannotFilter { .. }
            | Rejected::InsufficientVcpus { .. }
            | Rejected::InsufficientMemory { .. }
            | Rejected::NoNumaNodeFits { .. }
            | Rejected::MissingLabel { .. }
            | Rejected::AntiAffinity { .. }
            | Rejected::CpuLevelTooLow { .. }
            | Rejected::NoDevice { .. }
            | Rejected::CpuIncompatible { .. }
            | Rejected::NotWithGroup { .. }
            | Rejected::InMaintenance { .. }
            | Rejected::SubnetOverlapsOnNode { .. }
            | Rejected::SubnetOverlapsNodeNetwork { .. }
            | Rejected::VolumeOutOfReach { .. } => true,
        };
        let class = || "gpu".to_string();
        let subnet = || "projects/p1/subnets/s".to_string();
        let range = || "10.0.0.0/24".to_string();
        let no_device = |blocked, already_taken| Rejected::NoDevice {
            why: Shortfall::None {
                class: class(),
                blocked,
                already_taken,
            },
        };
        let all = vec![
            Rejected::Unschedulable,
            Rejected::NotReady,
            Rejected::StartsNoGuests,
            Rejected::Silent { quiet_ms: 90_000 },
            Rejected::CannotFilter {
                why: CannotFilter::NotGuarded,
            },
            Rejected::CannotFilter {
                why: CannotFilter::NotWritten,
            },
            Rejected::CannotFilter {
                why: CannotFilter::ModuleMissing,
            },
            Rejected::InsufficientVcpus { free: 1, want: 2 },
            Rejected::InsufficientMemory {
                free_mib: 1,
                want_mib: 2,
            },
            Rejected::NoNumaNodeFits { want_mib: 2 },
            Rejected::MissingLabel {
                label: "ssd".into(),
            },
            Rejected::AntiAffinity {
                group: "web".into(),
            },
            Rejected::CpuLevelTooLow {
                has: Some(CpuLevel::V1),
                want: CpuLevel::V2,
            },
            Rejected::CpuLevelTooLow {
                has: None,
                want: CpuLevel::V2,
            },
            Rejected::NoDevice {
                why: Shortfall::UnknownClass { class: class() },
            },
            no_device(Vec::new(), 0),
            no_device(Vec::new(), 1),
            no_device(vec![("0000:41:00.0".into(), NotOfferable::NoIommu)], 0),
            Rejected::CpuIncompatible {
                why: CpuMismatch::DifferentArch {
                    guest: "x86_64".into(),
                    node: "aarch64".into(),
                },
            },
            Rejected::CpuIncompatible {
                why: CpuMismatch::CannotMask {
                    node_model: "Xeon".into(),
                },
            },
            Rejected::CpuIncompatible {
                why: CpuMismatch::NotIdentical {
                    missing: vec!["avx2".into()],
                    extra: Vec::new(),
                },
            },
            Rejected::NotWithGroup {
                group: "cache".into(),
                elsewhere: vec![NODE.into()],
            },
            Rejected::InMaintenance {
                minutes_left: 5,
                note: NOTE.into(),
            },
            Rejected::InMaintenance {
                minutes_left: 5,
                note: String::new(),
            },
            Rejected::SubnetOverlapsOnNode {
                subnet: subnet(),
                range: range(),
            },
            Rejected::SubnetOverlapsNodeNetwork {
                subnet: subnet(),
                range: range(),
            },
            Rejected::VolumeOutOfReach { volume: tied() },
        ];
        assert!(all.iter().all(is_known));
        all
    }

    /// What a project reads of an instance with this condition.
    fn told(condition: &velstra_cloud_model::Condition) -> String {
        let mut document = json!({
            "meta": { "name": "projects/p1/instances/web" },
            "spec": {},
            "status": { "conditions": [condition] },
        });
        to_a_project("instances", &mut document);
        let said = &document["status"]["conditions"][0];
        assert_eq!(said["reason"], json!(condition.reason));
        said["message"].as_str().unwrap().to_string()
    }

    #[test]
    fn a_guest_without_its_root_disk_says_that_it_gets_no_new_one() {
        use velstra_cloud_model::{
            ConditionStatus,
            meta::{Meta, Placement, ResourceName},
            resources::Instance,
            root_disk,
        };

        let name = ResourceName::parse("projects/p1/instances/web").unwrap();
        let meta = Meta::new(name, Placement::new("", ""));
        let guest = Instance::new(meta, Default::default(), Default::default());
        for (is_running, expected) in [(false, "stays down"), (true, "Save what is on it")] {
            let why = root_disk::what_is_wrong(&guest, is_running);
            let (no, reason) = (ConditionStatus::False, "ActionFailed");
            let said = velstra_cloud_model::Condition::new("HostActions", no, reason, &why, 1);
            assert!(told(&said).contains(expected), "{}", told(&said));
        }
    }

    #[test]
    fn a_guest_whose_disk_is_in_doubt_says_who_decides() {
        use velstra_cloud_model::{
            Condition, ConditionStatus, disk_id,
            meta::{Meta, Placement, ResourceName},
            resources::Instance,
            root_disk::ROOT_DISK,
        };

        let name = ResourceName::parse("projects/p1/instances/web").unwrap();
        let meta = Meta::new(name, Placement::new("", ""));
        let mut guest = Instance::new(meta, Default::default(), Default::default());
        let id = disk_id::given_by(&guest, "node-7");
        for (may_run, expected) in [(false, "has to decide"), (true, "Do not stop or move")] {
            let path = "/var/lib/velstra/root.raw";
            let why = disk_id::what_is_wrong(&guest, "node-7", path, &id, may_run);
            let (no, reason) = (ConditionStatus::False, "ActionFailed");
            let said = told(&Condition::new("HostActions", no, reason, &why, 1));
            assert!(said.contains(expected), "{said}");
            assert!(
                !said.contains("node-7") && !said.contains("root.raw"),
                "{said}"
            );
        }
        // The id names the machine that gave it.
        disk_id::note(&mut guest, &id);
        let said = velstra_cloud_model::meta::condition(&guest.status.conditions, ROOT_DISK);
        assert_eq!(told(said.unwrap()), "");
    }

    /// Written with the types of the model: a field that gets another name there does
    /// not build here, or is still in what is told.
    #[test]
    fn what_stays_with_the_cell_goes_by_the_names_of_the_model() {
        const KEPT: &str = "kept-by-the-cell";
        const PID: u32 = 4_194_301;
        let kept = || KEPT.to_string();
        let of = |status: Value| json!({ "status": status });
        let ceph = CephClusterStatus {
            client_keyring: kept(),
            ..Default::default()
        };
        let volume = VolumeStatus {
            at: Some(kept()),
            ..Default::default()
        };
        let guest = InstanceStatus {
            devices: vec![kept()],
            vmm_pid: Some(PID),
            ..Default::default()
        };
        let port = PortStatus {
            tap_device: Some(kept()),
            ..Default::default()
        };
        let backup = BackupStatus {
            agent: Some(kept()),
            ..Default::default()
        };
        let disk = AttachmentSpec {
            at: kept(),
            only_on: Some(velstra_cloud_model::reach::OnlyOn {
                pool: kept(),
                node: kept(),
            }),
            ..Default::default()
        };
        for (kind, mut document) in [
            ("ceph-clusters", of(json!(ceph))),
            ("volumes", of(json!(volume))),
            ("instances", of(json!(guest))),
            ("ports", of(json!(port))),
            ("backups", of(json!(backup))),
            ("attachments", json!({ "spec": disk })),
        ] {
            assert!(document.to_string().contains(KEPT), "{kind}");
            to_a_project(kind, &mut document);
            for kept in [KEPT, &PID.to_string()] {
                assert!(!document.to_string().contains(kept), "{kind}: {document}");
            }
        }
    }

    #[test]
    fn a_sentence_that_repeats_a_place_is_not_told() {
        for (kind, status, message) in [
            (
                "volumes",
                json!({ "at": "rbd:pool-7/v-1" }),
                "rbd:pool-7/v-1 is there",
            ),
            (
                "instances",
                json!({ "devices": ["0000:41:00.0"] }),
                "holds 0000:41:00.0.",
            ),
        ] {
            let mut document = json!({ "status": status });
            document["status"]["conditions"] =
                json!([{ "status": "False", "reason": "Working", "message": message }]);
            to_a_project(kind, &mut document);
            assert_eq!(
                document["status"]["conditions"][0]["message"], ASK,
                "{kind}"
            );
        }
    }

    /// Asked of the type itself, so that another wording there is noticed here.
    #[test]
    fn every_shortfall_of_devices_is_told_apart() {
        let short = |blocked, already_taken| Shortfall::None {
            class: "gpu".into(),
            blocked,
            already_taken,
        };
        let taken = vec![("0000:41:00.0".to_string(), NotOfferable::NoIommu)];
        for (why, part) in [
            (short(vec![], 0), "has no device"),
            (short(vec![], 1), "fewer devices"),
            (short(taken, 0), "is free on"),
        ] {
            let said = short_of_devices(&why.to_string()).unwrap();
            assert!(said.contains(part), "{why}: {said}");
        }
        for other in [
            "no answer here at all",
            "no such unit is here",
            "it is here",
        ] {
            assert_eq!(short_of_devices(other), None);
        }
    }

    #[test]
    fn why_a_guest_is_not_recovered_names_no_machine_and_no_migration() {
        let node = || NODE.to_string();
        let migration = || "projects/p1/migrations/m".to_string();
        for why in [
            NotRecoverable::PolicyIsLeave,
            NotRecoverable::NotQuietLongEnough {
                node: node(),
                quiet_s: 1,
                need_s: 2,
            },
            NotRecoverable::NodeDoesNotFence { node: node() },
            NotRecoverable::HoldsDevices {
                node: node(),
                devices: "0000:41:00.0".into(),
            },
            NotRecoverable::DiskOutOfPlace { node: node() },
            NotRecoverable::NotRunning,
            NotRecoverable::FenceNotConfirmed { node: node() },
            NotRecoverable::RootDiskOutOfReach { node: node() },
            NotRecoverable::MayRunAtTheDestination {
                migration: migration(),
                destination: node(),
            },
            NotRecoverable::MigrationNotSettled {
                migration: migration(),
                node: node(),
            },
            NotRecoverable::MigrationUnreadable {
                migration: migration(),
            },
            NotRecoverable::VolumeOutOfReach { volume: tied() },
            NotRecoverable::VolumesUnreadable {
                object: "pools/rack7-local".into(),
            },
        ] {
            let said = not_recoverable(&why);
            assert!(!said.is_empty(), "{why:?}");
            for kept in [NODE, "migrations/", "0000:41", "rack7"] {
                assert!(!said.contains(kept), "{why:?}: {said}");
            }
        }
    }

    #[test]
    fn each_refusal_of_a_machine_says_why_without_the_machine() {
        let none = not_placed("");
        for why in every_refusal() {
            let text = format!("{why:?}");
            let node = NODE.to_string();
            let said = told(&unschedulable_condition(&[Explanation { node, why }], 1));
            assert!(said.starts_with(&none), "{text}: {said}");
            assert_ne!(said, none, "{text} says nothing of why");
            for kept in [NODE, "Miller", "p2", "Xeon", "0000:41", "rack7"] {
                assert!(!said.contains(kept), "{text}: {said}");
            }
        }
        assert_ne!(told(&unschedulable_condition(&[], 1)), none);
    }

    #[test]
    fn what_several_machines_say_is_said_once_each() {
        let of = |node: &str, why| Explanation {
            node: node.into(),
            why,
        };
        let said = told(&unschedulable_condition(
            &[
                of("a1", Rejected::NotReady),
                of("a2", Rejected::Unschedulable),
                of("a3", Rejected::InsufficientVcpus { free: 0, want: 1 }),
            ],
            1,
        ));
        assert_eq!(
            said,
            "no machine of this cell takes the guest now: out of service; \
             not enough processors free"
        );
    }

    /// Why a guest waits with its volumes, in the words the agents use.
    #[test]
    fn a_guest_that_waits_with_its_volumes_says_so_without_the_machine() {
        use velstra_cloud_model::{
            carried::{Held, may_send, to_open},
            meta::{Meta, Placement, Timestamp},
            resources::{Attachment, AttachmentStatus, Instance},
        };
        const DATA: &str = "projects/p1/volumes/data";
        let meta = |name: &str| {
            let name = ResourceName::parse(name).unwrap();
            Meta::new(name, Placement::new("eu", "cell-1"))
        };
        let web = "projects/p1/instances/web";
        let guest = Instance::new(meta(web), Default::default(), Default::default());
        let spec = AttachmentSpec {
            volume: DATA.into(),
            instance: web.into(),
            node: NODE.into(),
            ..Default::default()
        };
        let status = AttachmentStatus {
            attached: true,
            node: Some(NODE.into()),
            ..Default::default()
        };
        let data = Attachment::new(meta("projects/p1/attachments/data"), spec, status);
        let to_open = |change: fn(&mut Attachment)| {
            let mut data = data.clone();
            data.status.observed_generation = data.meta.generation;
            change(&mut data);
            to_open(&guest, NODE, "node-z", &[data], false).unwrap_err()
        };
        let said_of = |written: String| {
            told(&velstra_cloud_model::Condition::new(
                "HostActions",
                velstra_cloud_model::ConditionStatus::False,
                "ActionFailed",
                &written,
                1,
            ))
        };
        let held = [(DATA.to_string(), Held::default())].into();
        let send = |there| may_send(&guest, &held, &[], there, NODE, false).unwrap_err();
        for (written, expected) in [
            (send(None), "cannot go along"),
            (send(Some(&Default::default())), "ready yet"),
            (to_open(|_| ()), "cannot go along"),
            (to_open(|a| a.status.observed_generation += 1), "ready yet"),
            (
                to_open(|a| a.meta.deleted_at = Some(Timestamp::now())),
                "being detached",
            ),
            (
                to_open(|a| {
                    let read_only = velstra_cloud_model::carried::READ_ONLY;
                    a.status.device_options = [(read_only.into(), "true".into())].into();
                }),
                "attach it again",
            ),
            (
                to_open(|a| {
                    a.spec.only_on = Some(velstra_cloud_model::reach::OnlyOn {
                        pool: "pools/local".into(),
                        node: NODE.into(),
                    });
                }),
                "the other machine does not reach",
            ),
        ] {
            let said = said_of(written.clone());
            assert!(said.contains(expected), "{written}: {said}");
            for name in [NODE, "node-z", "pools/local"] {
                assert!(!said.contains(name), "{written}: {said}");
            }
        }
    }

    /// A phrase that nobody writes any more is a sentence nobody is told any more.
    #[test]
    fn what_is_looked_for_is_what_the_agent_writes() {
        let root = concat!(env!("CARGO_MANIFEST_DIR"), "/..");
        let mut written = String::new();
        for part in ["velstra-cloud-nodeagent/src", "velstra-cloud-model/src"] {
            read_all(&std::path::Path::new(root).join(part), &mut written);
        }
        // A literal over two lines is one sentence.
        let parts = written.split("\\\n");
        let written = parts.map(str::trim_start).collect::<String>();
        for (phrase, _) in NOT_DONE.iter().chain(NOT_PLACED) {
            assert!(written.contains(phrase), "nobody writes {phrase:?}");
        }
    }

    fn read_all(directory: &std::path::Path, into: &mut String) {
        for entry in std::fs::read_dir(directory).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                read_all(&path, into);
            } else if path.extension().is_some_and(|e| e == "rs") {
                into.push_str(&std::fs::read_to_string(&path).unwrap());
            }
        }
    }

    #[test]
    fn a_sentence_with_a_machine_in_the_middle_keeps_its_rest() {
        assert_eq!(
            served("answered on a, b. projects/p1/ports/x is left out"),
            "answered. projects/p1/ports/x is left out"
        );
        assert_eq!(served("answered on a"), "answered");
        assert_eq!(
            without_places("p is placed on a but the fabric waits; q is placed on b"),
            "p is placed but the fabric waits; q is placed"
        );
    }
}
