//! Where each kind of object lives, and who makes one.
//!
//! A name is a path, and a path can spell more than there is:
//! `projects/p1/nodes/hv-1` parses, and there is no such thing. A node is the
//! cell's. This is the one place that says so, for every kind, and everything
//! that takes a name asks here first: the API at its doors, the store when it
//! reads and writes, and through it the controllers and the agents.

use std::fmt;

use crate::meta::ResourceName;

/// The place a kind's objects have.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Place {
    /// The cell itself: `nodes/hv-1`.
    Cell,
    /// A project: `projects/p1/instances/web`.
    Project,
    /// Either of the two. What stands in the cell is there for every project.
    CellOrProject,
    /// A volume in a project: `projects/p1/volumes/data/snapshots/nightly`.
    Volume,
}

/// Who brings an object of a kind into being.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Maker {
    /// Whoever may write in its place asks for one.
    Clients,
    /// The platform writes it down when something happened. Nobody sends one.
    Platform,
}

/// One kind, where it lives and who makes it.
#[derive(Clone, Copy, Debug)]
pub struct Kind {
    pub name: &'static str,
    pub place: Place,
    pub maker: Maker,
}

const fn kind(name: &'static str, place: Place, maker: Maker) -> Kind {
    Kind { name, place, maker }
}

/// Every kind the API serves.
pub const KINDS: &[Kind] = {
    use Maker::*;
    use Place::*;
    &[
        kind("attachments", Project, Clients),
        kind("audit", Cell, Platform),
        kind("backup-schedules", Project, Clients),
        kind("backup-targets", Cell, Clients),
        kind("backups", Project, Clients),
        kind("bgp-peers", Cell, Clients),
        kind("captures", Project, Clients),
        kind("ceph-clusters", Cell, Clients),
        kind("console-sessions", Project, Platform),
        kind("device-classes", Cell, Clients),
        kind("enrollments", Cell, Clients),
        kind("flavors", Cell, Clients),
        kind("floatingips", Project, Clients),
        kind("folders", Cell, Clients),
        kind("image-sources", Cell, Clients),
        // The cell's are its catalogue.
        kind("images", CellOrProject, Clients),
        kind("instances", Project, Clients),
        kind("load-balancers", Project, Clients),
        kind("maintenance-windows", Cell, Clients),
        kind("migrations", Project, Clients),
        // The cell's are its public address pools, with their subnets.
        kind("networks", CellOrProject, Clients),
        kind("nodes", Cell, Clients),
        // Beside what each is about.
        kind("operations", CellOrProject, Platform),
        kind("pools", Cell, Clients),
        kind("ports", Project, Clients),
        kind("projects", Cell, Clients),
        kind("releases", Cell, Clients),
        // A project that defined its own could grant more than it was given.
        kind("roles", Cell, Clients),
        kind("rollouts", Cell, Clients),
        kind("routers", Project, Clients),
        kind("security-groups", Project, Clients),
        kind("snapshot-schedules", Project, Clients),
        kind("snapshots", Volume, Clients),
        kind("subnets", CellOrProject, Clients),
        kind("usage", Project, Platform),
        kind("users", Cell, Clients),
        kind("volumes", Project, Clients),
    ]
};

/// What is known of a kind, or `None` for one the API does not serve.
pub fn of(name: &str) -> Option<&'static Kind> {
    KINDS.iter().find(|k| k.name == name)
}

impl Place {
    /// Whether an object with this parent is in its place.
    fn takes(self, parent: &[&str]) -> bool {
        let in_a_project = matches!(parent, ["projects", _]);
        match self {
            Place::Cell => parent.is_empty(),
            Place::Project => in_a_project,
            Place::CellOrProject => parent.is_empty() || in_a_project,
            Place::Volume => matches!(parent, ["projects", _, "volumes", _]),
        }
    }

    /// Whether objects of this place can be found somewhere under `parent`.
    fn reaches(self, parent: &[&str]) -> bool {
        match (self, parent) {
            (_, []) => true,
            (Place::Cell, _) => false,
            (Place::Volume, ["projects", _]) => true,
            (place, parent) => place.takes(parent),
        }
    }

    /// Where that is, said to a person, for a kind.
    fn described(self, kind: &str) -> String {
        match self {
            Place::Cell => format!("belong to the cell and are named {kind}/<id>"),
            Place::Project => {
                format!("belong to a project and are named projects/<project>/{kind}/<id>")
            }
            Place::CellOrProject => format!(
                "belong to the cell or to a project and are named {kind}/<id> or \
                 projects/<project>/{kind}/<id>"
            ),
            Place::Volume => format!(
                "belong to a volume and are named projects/<project>/volumes/<volume>/{kind}/<id>"
            ),
        }
    }
}

/// A kind was named where it does not live.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutOfPlace {
    what: String,
    kind: &'static str,
    place: Place,
}

impl fmt::Display for OutOfPlace {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self { what, kind, place } = self;
        write!(
            f,
            "there are no {kind} at {what}: they {}",
            place.described(kind)
        )
    }
}

impl std::error::Error for OutOfPlace {}

fn segments(path: &str) -> Vec<&str> {
    path.split('/').filter(|s| !s.is_empty()).collect()
}

/// Whether an object of `kind` can have this name.
///
/// A kind nobody serves is not judged: what the platform keeps for itself, a
/// session or a lease, has a place only its own code knows.
pub fn check(kind: &str, name: &str) -> Result<(), OutOfPlace> {
    let Some(kind) = of(kind) else {
        return Ok(());
    };
    let parts = segments(name);
    let is_in_place = match parts.as_slice() {
        [parent @ .., collection, _] => *collection == kind.name && kind.place.takes(parent),
        _ => false,
    };
    judged(is_in_place, kind, name)
}

/// Whether an object of `kind` can be made under `parent`, which may be empty.
pub fn check_new(kind: &str, parent: &str) -> Result<(), OutOfPlace> {
    let Some(kind) = of(kind) else {
        return Ok(());
    };
    let what = match parent {
        "" => "the cell",
        parent => parent,
    };
    judged(kind.place.takes(&segments(parent)), kind, what)
}

/// Whether anything of `kind` can be found under `parent`, which may be empty.
pub fn check_under(kind: &str, parent: &str) -> Result<(), OutOfPlace> {
    let Some(kind) = of(kind) else {
        return Ok(());
    };
    judged(kind.place.reaches(&segments(parent)), kind, parent)
}

fn judged(is_in_place: bool, kind: &Kind, what: &str) -> Result<(), OutOfPlace> {
    match is_in_place {
        true => Ok(()),
        false => Err(OutOfPlace {
            what: what.to_string(),
            kind: kind.name,
            place: kind.place,
        }),
    }
}

/// The name of something that belongs to the cell: a kind and an id, and no
/// parent.
///
/// What is kept for one of these, a password, a session, a machine's
/// credential, is kept under its bare id. So whatever makes or takes away such
/// a thing takes this and not a [`ResourceName`], of which the id says only
/// half.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CellName(ResourceName);

impl CellName {
    /// The name, if it is one of a `kind` in the cell.
    pub fn of(kind: &str, name: &ResourceName) -> Option<Self> {
        let is_one = name.parent().is_none() && name.collection() == kind;
        is_one.then(|| Self(name.clone()))
    }

    pub fn name(&self) -> &ResourceName {
        &self.0
    }

    pub fn id(&self) -> &str {
        self.0.id()
    }

    pub fn kind(&self) -> &str {
        self.0.collection()
    }
}

impl fmt::Display for CellName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every shape a parent can have here, by the place it is.
    const PLACES: [&str; 5] = [
        "",
        "projects/p1/",
        "projects/p1/volumes/data/",
        "projects/p1/nodes/hv-1/",
        "folders/eng/",
    ];

    fn taken(kind: &str) -> Vec<&'static str> {
        let fits = |p: &&str| check(kind, &format!("{p}{kind}/x")).is_ok();
        PLACES.into_iter().filter(fits).collect()
    }

    #[test]
    fn a_kind_has_its_place_and_no_other() {
        assert_eq!(taken("nodes"), [""]);
        assert_eq!(taken("roles"), [""]);
        assert_eq!(taken("instances"), ["projects/p1/"]);
        assert_eq!(taken("images"), ["", "projects/p1/"]);
        assert_eq!(taken("snapshots"), ["projects/p1/volumes/data/"]);
        // Not one of ours to judge.
        assert_eq!(taken("leases"), PLACES);
    }

    #[test]
    fn the_name_says_the_kind_it_was_asked_about() {
        assert!(check("nodes", "pools/x").is_err());
        assert!(check("nodes", "nodes").is_err());
        assert!(check("nodes", "").is_err());
    }

    #[test]
    fn a_new_object_is_asked_about_by_its_parent() {
        assert!(check_new("nodes", "").is_ok());
        assert!(check_new("nodes", "projects/p1").is_err());
        assert!(check_new("snapshots", "projects/p1").is_err());
        let why = check_new("instances", "").unwrap_err().to_string();
        assert!(
            why.starts_with("there are no instances at the cell: "),
            "{why}"
        );
    }

    #[test]
    fn a_list_asks_where_something_can_be_found() {
        for (kind, parent, found) in [
            ("nodes", "", true),
            ("nodes", "projects/p1", false),
            ("instances", "", true),
            ("instances", "projects/p1", true),
            ("instances", "projects/p1/volumes/data", false),
            ("snapshots", "projects/p1", true),
            ("snapshots", "projects/p1/volumes/data", true),
            ("snapshots", "projects/p1/instances/web", false),
        ] {
            assert_eq!(
                check_under(kind, parent).is_ok(),
                found,
                "{kind} in {parent}"
            );
        }
    }

    #[test]
    fn each_kind_is_listed_once_and_in_order() {
        assert!(KINDS.windows(2).all(|w| w[0].name < w[1].name));
    }

    #[test]
    fn a_name_with_a_parent_is_no_name_of_the_cell() {
        let name = |n: &str| ResourceName::parse(n).unwrap();
        let node = CellName::of("nodes", &name("nodes/hv-1")).unwrap();
        assert_eq!((node.kind(), node.id()), ("nodes", "hv-1"));
        assert_eq!(CellName::of("nodes", &name("projects/p1/nodes/hv-1")), None);
        assert_eq!(CellName::of("nodes", &name("pools/hv-1")), None);
    }

    #[test]
    fn the_refusal_says_where_it_belongs() {
        assert_eq!(
            check("nodes", "projects/p1/nodes/x")
                .unwrap_err()
                .to_string(),
            "there are no nodes at projects/p1/nodes/x: they belong to the cell and are named \
             nodes/<id>"
        );
    }
}
