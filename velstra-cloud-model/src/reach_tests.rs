use serde_json::json;

use super::*;
use crate::{
    Resource,
    meta::{Meta, Placement, ResourceName, Timestamp},
    resources::{AttachmentSpec, InstanceSpec, PoolSpec, VolumeSpec},
};

const GUEST: &str = "projects/p1/instances/i1";
const DATA: &str = "projects/p1/volumes/data";

fn meta(name: &str) -> Meta {
    let name = ResourceName::parse(name).unwrap();
    Meta::new(name, Placement::new("eu", "cell-1"))
}

fn pool(id: &str, node: &str) -> Pool {
    let spec = PoolSpec {
        node: node.into(),
        ..Default::default()
    };
    Resource::new(meta(&format!("pools/{id}")), spec, Default::default())
}

fn volume(name: &str, pool: &str) -> Volume {
    let spec = VolumeSpec {
        pool: pool.into(),
        ..Default::default()
    };
    Resource::new(meta(name), spec, Default::default())
}

fn attached(id: &str, volume: &str, guest: &str) -> Attachment {
    let spec = AttachmentSpec {
        volume: volume.into(),
        instance: guest.into(),
        ..Default::default()
    };
    let name = format!("projects/p1/attachments/{id}");
    Resource::new(meta(&name), spec, Default::default())
}

fn guest(boots_from: &str, lists: &[&str]) -> Instance {
    let spec = InstanceSpec {
        boot_volume: boots_from.into(),
        volumes: lists.iter().map(|v| v.to_string()).collect(),
        ..Default::default()
    };
    Resource::new(meta(GUEST), spec, Default::default())
}

fn all<T>(objects: &[T]) -> Read<'_, T> {
    Read {
        objects,
        unread: &[],
    }
}

fn unread<T>(unread: &[Unread]) -> Read<'_, T> {
    Read {
        objects: &[],
        unread,
    }
}

#[test]
fn a_pool_with_a_node_is_reached_by_that_node_only() {
    let pools = [pool("local", "node-a"), pool("shared", "")];
    for asked in ["local", "pools/local"] {
        let only_on = only_on(asked, all(&pools)).unwrap().unwrap();
        assert_eq!(only_on.pool, "pools/local");
        assert!(only_on.is_reached_by("node-a") && only_on.is_reached_by("nodes/node-a"));
        let why = only_on.may_be_opened_on(DATA, "node-b").unwrap_err();
        for name in [DATA, "pools/local", "node-a", "node-b"] {
            assert!(why.contains(name), "{why}");
        }
    }
    for everywhere in ["shared", "not-there", ""] {
        assert_eq!(only_on(everywhere, all(&pools)), Ok(None), "{everywhere}");
    }
}

#[test]
fn a_pool_nobody_can_read_is_asked_for_its_node_all_the_same() {
    let said = |node| Unread::document("pools/local", json!({"spec": {"node": node}}));
    let its_node = only_on("local", unread(&[said("node-a")]))
        .unwrap()
        .unwrap();
    assert_eq!(its_node.node, "node-a");
    assert_eq!(only_on("local", unread(&[said("")])), Ok(None));
    let silent = [Unread::named("pools/local")];
    assert_eq!(only_on("local", unread(&silent)), Err("pools/local".into()));
    assert_eq!(only_on("another", unread(&silent)), Ok(None));
    // As it is stored without a node, and with one that is not a text.
    for (spec, on_all) in [
        (json!({"scope": "Global"}), true),
        (json!({"scope": "Region"}), true),
        (json!({"scope": "Machine"}), false),
        (json!({"scope": "Rack"}), false),
        (json!({"scope": "Global", "node": 7}), false),
    ] {
        let pool = [Unread::document("pools/local", json!({ "spec": spec }))];
        let found = only_on("local", unread(&pool));
        assert_eq!(found.is_ok(), on_all, "{spec}");
        assert_eq!(found.unwrap_or_default(), None);
    }
}

/// What it boots from, what it lists and what somebody attached by hand.
#[test]
fn every_volume_of_a_guest_is_looked_at() {
    let pools = [pool("a", "node-a"), pool("b", "node-b"), pool("shared", "")];
    let names = ["root", "data", "hand", "free", "going", "foreign"];
    let its_pools = ["a", "pools/b", "a", "shared", "a", "a"];
    let volumes = names.map(|id| format!("projects/p1/volumes/{id}"));
    let volumes: Vec<Volume> = volumes
        .iter()
        .zip(its_pools)
        .map(|(name, pool)| volume(name, pool))
        .collect();
    let mut going = attached("going", "projects/p1/volumes/going", GUEST);
    going.meta.deleted_at = Some(Timestamp(1));
    let attachments = [
        attached("data", DATA, GUEST),
        attached("hand", "projects/p1/volumes/hand", GUEST),
        attached(
            "foreign",
            "projects/p1/volumes/foreign",
            "projects/p1/instances/i2",
        ),
        going,
    ];
    let guest = guest(
        "projects/p1/volumes/root",
        &[DATA, "projects/p1/volumes/free", "projects/p1/volumes/none"],
    );
    let tied = tied(&guest, all(&attachments), all(&volumes), all(&pools)).unwrap();
    let said: Vec<_> = tied
        .iter()
        .map(|t| {
            (
                t.volume.rsplit('/').next().unwrap(),
                t.only_on.node.as_str(),
            )
        })
        .collect();
    assert_eq!(
        said,
        [("data", "node-b"), ("hand", "node-a"), ("root", "node-a")]
    );
}

/// Not to know it is not to know that every node reaches it.
#[test]
fn what_cannot_be_read_is_named() {
    let pools = [pool("a", "node-a")];
    let volumes = [volume(DATA, "a")];
    let bare = guest("", &[]);
    let with_data = guest("", &[DATA]);
    let name = "projects/p1/attachments/x";

    let of = |spec| [Unread::document(name, json!({ "spec": spec }))];
    let its = of(json!({"instance": GUEST, "volume": DATA}));
    let found = tied(&bare, unread(&its), all(&volumes), all(&pools)).unwrap();
    assert_eq!(found[0].volume, DATA);
    let its = of(json!({"instance": GUEST}));
    let found = tied(&bare, unread(&its), all(&volumes), all(&pools));
    assert_eq!(found, Err(name.into()));
    let anothers = of(json!({"instance": "projects/p1/instances/i2"}));
    let found = tied(&bare, unread(&anothers), all(&volumes), all(&pools));
    assert_eq!(found, Ok(Vec::new()));

    let silent = [Unread::named(DATA)];
    let found = tied(&with_data, all(&[]), unread(&silent), all(&pools));
    assert_eq!(found, Err(DATA.into()));
    let silent = [Unread::named("pools/a")];
    let found = tied(&with_data, all(&[]), all(&volumes), unread(&silent));
    assert_eq!(found, Err("pools/a".into()));
}
