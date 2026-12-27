//! How one object names another, checked at the door.
//!
//! There are two spellings in this system and both are correct, for different
//! things:
//!
//! * **A node is a bare id** — `node-a`. This is not a preference. It is what
//!   [`velstra_cloud_model::reconcile::place`] returns, what a controller writes
//!   into `spec.node`, and what an agent calls itself; and since the model
//!   started letting a node claim an object a controller assigned to it, the
//!   agent's own name is compared against that field by string equality. An
//!   object carrying `nodes/node-a` would be assigned to a node that does not
//!   answer to that name — the agent would not be refused loudly, it would
//!   simply never be the owner, and nothing would ever start.
//! * **Everything else is a full resource name** — `projects/p1/images/…`.
//!   These are followed: something has to read them and go and fetch the
//!   object, and a bare id under an unstated parent is not enough to find one.
//!
//! Both spellings are checked here rather than written down somewhere, because
//! the failure they cause is silent on both sides: the console cannot tell that
//! its attachment is being ignored, and the agent cannot tell that an object
//! was meant for it.

use serde_json::Value;
use velstra_cloud_model::{
    meta::ResourceName,
    references::{self, Form, Reference},
    unread::{Told, Unread},
};

use crate::{
    error::{ApiError, ApiResult},
    json::to_camel,
};

/// The fields of a kind that keep what they name from being deleted. The table is
/// the model's.
fn fields(kind: &str) -> impl Iterator<Item = &'static Reference> {
    references::of(kind).filter(|reference| reference.is_held)
}

/// The collections that name other objects at all.
///
/// The same knowledge as the table, listed by kind, because a delete has to ask
/// the question in the other direction: not "is this reference well-formed" but
/// "does anything still hold this object". The test below keeps the two in
/// step — give a kind a held reference without adding it here and it fails.
pub const REFERRING_KINDS: &[&str] = &[
    "instances",
    "attachments",
    "migrations",
    "volumes",
    "ports",
    "subnets",
    "projects",
    "folders",
    "routers",
    "floatingips",
    "load-balancers",
    // Both grew a `pool`, which is a reference like any other: a pool with a
    // snapshot or a backup still in it is a pool whose deletion would leave
    // them naming nothing.
    "snapshots",
    "backups",
    "backup-schedules",
    "snapshot-schedules",
];

/// Every resource this spec names, in full-name form.
///
/// A bare id becomes `nodes/<id>` or `pools/<id>`, so a caller comparing against
/// a resource name does not have to know which spelling a field uses — the
/// distinction is the table's and should not leak into the question "who holds
/// this".
pub fn names_referenced(kind: &str, spec: &Value) -> Vec<String> {
    fields(kind)
        .flat_map(|reference| {
            let whole = |text: &str| match reference.form {
                Form::BareId => format!("{}/{text}", reference.into[0]),
                Form::Name => text.to_string(),
            };
            reference.named(spec).into_iter().map(whole)
        })
        .collect()
}

/// Whether an object nobody can read may name `target`.
///
/// It does if a field says so. A field that cannot be made out may say anything,
/// but only of what it can point at, and only inside its own project: one spoiled
/// object must not keep everybody's networks from being deleted.
///
/// A field that is not there cannot be made out either: it may have another name
/// in that document, or it was empty and not written down. When `target` cannot
/// be read itself (`target_unread`), only fields that are there count. Two such
/// objects that are silent about each other would otherwise each wait for the
/// other to go first.
pub fn may_reference(
    kind: &str,
    unread: &Unread,
    target: &ResourceName,
    target_unread: bool,
) -> bool {
    let name = target.to_string();
    let within_reach = !name.starts_with("projects/")
        || target.collection() == "projects"
        || unread.is_beside(&name);
    fields(kind)
        .filter(|reference| reference.into.contains(&target.collection()))
        .any(|reference| {
            let path = format!("spec/{}", reference.field);
            let wanted = match reference.form {
                Form::BareId => target.id(),
                Form::Name => name.as_str(),
            };
            match (unread.text(&path), unread.texts(&path)) {
                (Told::Is(one), _) => one == wanted,
                (_, Told::Is(many)) => many.contains(&wanted),
                (Told::Unknown, Told::Unknown) => {
                    within_reach && (unread.has(&path) || !target_unread)
                }
                _ => false,
            }
        })
}

/// Every resource this spec names that a caller can be asked a permission
/// question about.
///
/// The difference from [`names_referenced`] is the node, and it is not a
/// detail. That one rewrites a bare `node-a` into `nodes/node-a` so a caller
/// asking "who holds this" does not have to know which spelling each field
/// uses — but a node lives outside every project, so its governing project is
/// `None` and the only subject who may read one is a cell operator. Asking the
/// authorisation question about a node reference would therefore refuse every
/// tenant who sets `spec.node`, which is every tenant who pins a machine to a
/// host. Only a reference that names an object *inside a project* is a
/// permission question at all, so only those come back here.
pub fn names_to_authorize(kind: &str, spec: &Value) -> Vec<String> {
    fields(kind)
        .filter(|reference| reference.form == Form::Name)
        .flat_map(|reference| reference.named(spec))
        .map(str::to_string)
        .collect()
}

/// The fields of a kind whose spelling is checked: those that hold what they name,
/// and everything that is named by its id alone. Others follow such an id by putting
/// it into a name, and into the path of a request.
///
/// A flavor is the exception. It may be written either way, and whoever puts its
/// numbers into the spec reads it.
fn spelled(kind: &str) -> impl Iterator<Item = &'static Reference> {
    references::of(kind).filter(|reference| {
        let is_an_id = reference.form == Form::BareId && reference.into != ["flavors"];
        reference.is_held || is_an_id
    })
}

/// Check every reference in a spec — whole or partial, since a change carries
/// only what it changes and that is exactly what needs checking.
pub fn check(kind: &str, spec: &Value) -> ApiResult<()> {
    spelled(kind).try_for_each(|reference| {
        let at = format!("spec.{}", to_camel(&reference.field.replace('/', ".")));
        match spec.get(reference.field) {
            Some(Value::String(one)) => one_of(one, reference, &at),
            Some(Value::Array(many)) => {
                many.iter()
                    .enumerate()
                    .try_for_each(|(i, item)| match item.as_str() {
                        Some(one) => one_of(one, reference, &format!("{at}[{i}]")),
                        None => Ok(()),
                    })
            }
            _ => {
                let mut deeper = reference.named(spec).into_iter();
                deeper.try_for_each(|one| one_of(one, reference, &at))
            }
        }
    })
}

fn one_of(value: &str, reference: &Reference, field: &str) -> ApiResult<()> {
    // An empty reference is an unset one. A machine with no image yet is a
    // perfectly ordinary thing to create.
    if value.is_empty() {
        return Ok(());
    }
    let why = match reference.form {
        Form::BareId => match ResourceName::of_the_cell(reference.into[0], value) {
            Ok(_) => return Ok(()),
            Err(_) => wrong_id(value, reference.into[0]),
        },
        Form::Name => match ResourceName::parse(value) {
            Ok(_) => return Ok(()),
            Err(_) => format!(
                "`{value}` is not a resource name: give the whole thing, like \
                 `projects/p1/images/sha256-3f9a2b`, because something has to follow it"
            ),
        },
    };
    Err(ApiError::invalid(why).at(field))
}

fn wrong_id(value: &str, collection: &str) -> String {
    match collection {
        "nodes" => format!(
            "a node is named by its id — `node-a`, not `{value}`: that is the name the \
             scheduler writes and the name an agent answers to"
        ),
        _ => format!(
            "`{value}` is not an id of {collection}: give the last part of the name alone, of \
             a-z, 0-9, `-` and `.`"
        ),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_field_nobody_can_read_may_name_what_it_can_point_at() {
        let named = |name: &str| ResourceName::parse(name).unwrap();
        let guest =
            |spec: Value| Unread::document("projects/p1/instances/i", json!({ "spec": spec }));
        let port = named("projects/p1/ports/a");
        let whole = json!({ "ports": ["projects/p1/ports/a"], "node": "n1", "image": null });
        assert!(may_reference(
            "instances",
            &guest(whole.clone()),
            &port,
            false
        ));
        assert!(may_reference(
            "instances",
            &guest(whole.clone()),
            &named("nodes/n1"),
            false
        ));
        for other in ["projects/p1/ports/b", "nodes/n2", "images/x"] {
            assert!(!may_reference(
                "instances",
                &guest(whole.clone()),
                &named(other),
                false
            ));
        }
        let spoiled = guest(json!({ "ports": 7, "node": "n1", "image": "images/x" }));
        assert!(may_reference("instances", &spoiled, &port, false));
        for other in ["projects/p2/ports/a", "projects/p1/networks/n", "images/y"] {
            assert!(!may_reference("instances", &spoiled, &named(other), false));
        }
        // A field that is not there says nothing beside another unreadable one.
        let silent = guest(json!({ "node": "n1", "image": "images/x" }));
        assert!(may_reference("instances", &silent, &port, false));
        assert!(!may_reference("instances", &silent, &port, true));
        assert!(may_reference("instances", &spoiled, &port, true));
    }

    #[test]
    fn a_node_is_a_bare_id_and_a_full_name_is_refused() {
        // The whole point: this refusal is loud, and the alternative is an
        // object assigned to a node that never answers to that name.
        let refused = check("instances", &json!({ "node": "nodes/node-a" })).unwrap_err();
        assert_eq!(refused.field.as_deref(), Some("spec.node"));
        assert!(refused.message.contains("node-a"));
        assert!(check("instances", &json!({ "node": "node-a" })).is_ok());
        assert!(check("attachments", &json!({ "node": "node-a" })).is_ok());
        for refused in ["node-a/instances/i", "..", "node-a?x=1", "Node"] {
            assert!(check("instances", &json!({ "node": refused })).is_err());
        }
    }

    /// Also where nothing has to stay for it, and further down in a spec.
    #[test]
    fn an_id_is_one_segment_of_a_name() {
        let good = json!({ "devices": ["gpu-a100", "nic.2"] });
        assert!(check("instances", &good).is_ok());
        for wrong in ["device-classes/gpu", "..", "gpu/x/y", "gpu?x=1", "GPU", " "] {
            let refused = check("instances", &json!({ "devices": ["gpu", wrong] })).unwrap_err();
            assert_eq!(refused.field.as_deref(), Some("spec.devices[1]"), "{wrong}");
            assert!(refused.message.contains("device-classes"), "{wrong}");
        }
        let osds = |node: &str| json!({ "osds": [{ "node": "node-a" }, { "node": node }] });
        assert!(check("ceph-clusters", &osds("node-b")).is_ok());
        let refused = check("ceph-clusters", &osds("../x")).unwrap_err();
        assert_eq!(refused.field.as_deref(), Some("spec.osds.node"));
        // Either spelling of a flavor is read where its numbers are taken over.
        assert!(check("instances", &json!({ "flavor": "flavors/small" })).is_ok());
    }

    #[test]
    fn everything_else_is_a_full_name_and_a_bare_id_is_refused() {
        let refused = check("instances", &json!({ "image": "sha256-3f9a2b" })).unwrap_err();
        assert_eq!(refused.field.as_deref(), Some("spec.image"));
        assert!(
            check(
                "instances",
                &json!({ "image": "projects/p1/images/sha256-3f9a2b" })
            )
            .is_ok()
        );
    }

    #[test]
    fn a_list_of_references_says_which_one_is_wrong() {
        // "one of your ports is wrong" is a refusal an operator has to bisect
        // by hand.
        let refused = check(
            "instances",
            &json!({ "ports": ["projects/p1/ports/port-a", "port-b"] }),
        )
        .unwrap_err();
        assert_eq!(refused.field.as_deref(), Some("spec.ports[1]"));
    }

    #[test]
    fn an_unset_reference_is_not_a_wrong_one() {
        // A machine with no image yet, or no node yet, is ordinary — and a
        // create that filled a spec from its defaults sends exactly that.
        assert!(
            check(
                "instances",
                &json!({ "node": "", "image": "", "ports": [] })
            )
            .is_ok()
        );
        assert!(check("instances", &json!({ "node": null })).is_ok());
        assert!(check("instances", &json!({})).is_ok());
    }

    #[test]
    fn a_collection_with_nothing_to_follow_is_left_alone() {
        assert!(check("networks", &json!({ "vni": 5001 })).is_ok());
        assert!(check("nodes", &json!({ "schedulable": true })).is_ok());
    }
}

#[cfg(test)]
mod referrer_tests {
    use super::*;

    /// The two directions of one table have to stay in step.
    ///
    /// The table says how to *check* a reference on the way in; `REFERRING_KINDS`
    /// says where to *look* for one on the way out. A kind added to the first
    /// and forgotten in the second is a resource that can be deleted while
    /// something still names it — silently, because the check simply never
    /// looks there.
    ///
    /// **The list walked here is the API's own.** It used to be a copy of it,
    /// and the copy went stale the first time a collection was added: `routers`
    /// named networks, was not searched on delete, and the test that exists to
    /// catch exactly that simply never looked at it. A hand-maintained list of
    /// everything is a list that is wrong as soon as somebody adds something.
    #[test]
    fn every_kind_that_names_something_is_searched_when_something_is_deleted() {
        for kind in crate::core::COLLECTIONS {
            let names = fields(kind).next().is_some();
            let searched = REFERRING_KINDS.contains(&kind);
            assert_eq!(
                names, searched,
                "{kind} names other objects: {names}, but is searched on delete: {searched}"
            );
        }
    }

    #[test]
    fn a_bare_node_id_comes_back_as_a_resource_name() {
        // So that "who holds nodes/node-a" does not have to know which of the
        // two spellings each field uses.
        let spec = serde_json::json!({"node": "node-a", "image": "projects/p1/images/i"});
        let mut found = names_referenced("instances", &spec);
        found.sort();
        assert_eq!(found, vec!["nodes/node-a", "projects/p1/images/i"]);
    }

    #[test]
    fn a_pool_comes_back_as_a_pool() {
        let spec = serde_json::json!({ "size_gib": 1, "pool": "local" });
        assert_eq!(names_referenced("volumes", &spec), vec!["pools/local"]);
    }

    #[test]
    fn an_unset_reference_names_nothing() {
        let spec = serde_json::json!({"node": "", "image": "", "ports": []});
        assert!(names_referenced("instances", &spec).is_empty());
    }

    #[test]
    fn every_element_of_a_list_counts() {
        // A port held by an instance's second NIC is as held as the first.
        let spec = serde_json::json!({"ports": ["projects/p1/ports/a", "projects/p1/ports/b"]});
        assert_eq!(names_referenced("instances", &spec).len(), 2);
    }

    #[test]
    fn a_node_is_not_a_permission_question() {
        // The one that would have broken every tenant: `nodes/node-a` has no
        // governing project, so authorising a caller against it asks whether
        // they are a cell operator — and pinning a machine to a host is an
        // ordinary thing for a tenant to do.
        let spec = serde_json::json!({"node": "node-a", "image": "projects/p1/images/i"});
        assert_eq!(
            names_to_authorize("instances", &spec),
            vec!["projects/p1/images/i"]
        );
    }

    #[test]
    fn every_full_name_in_a_list_is_a_permission_question() {
        // A group named by a port's second entry reaches into another project
        // exactly as far as the first does.
        let spec = serde_json::json!({
            "network": "projects/p1/networks/n",
            "security_groups": ["projects/p1/securitygroups/a", "projects/p2/securitygroups/b"],
        });
        assert_eq!(
            names_to_authorize("ports", &spec),
            vec![
                "projects/p1/networks/n",
                "projects/p1/securitygroups/a",
                "projects/p2/securitygroups/b"
            ]
        );
    }

    #[test]
    fn an_unset_reference_is_nobodys_permission_question() {
        let spec = serde_json::json!({"node": "", "image": "", "ports": []});
        assert!(names_to_authorize("instances", &spec).is_empty());
        assert!(names_to_authorize("networks", &serde_json::json!({"vni": 5001})).is_empty());
    }
}
