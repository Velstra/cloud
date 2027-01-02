//! What a move finds in the place of the disk it copies: an old copy of the same guest is
//! replaced, and anything else is set aside with what says whose it is.

mod common;

use std::{collections::BTreeMap, path::PathBuf};

use common::transfer::{copies_to, stand_ins_once};
use velstra_cloud_nodeagent::hostfs::slug;

const NODE: &str = "node-b";
const NAME: &str = "projects/p1/instances/i1";
const GUEST: &str = "0190-guest";
const MOVE: &str = "0191-move";

type Files = BTreeMap<String, String>;

struct Place {
    root: tempfile::TempDir,
}

impl Place {
    /// With these files in the directory of the guest at the destination.
    fn with(files: &[(&str, &str)]) -> Self {
        stand_ins_once();
        let root = tempfile::tempdir().unwrap();
        let place = Self { root };
        std::fs::create_dir_all(place.dir()).unwrap();
        for (name, what) in files {
            std::fs::write(place.dir().join(name), what).unwrap();
        }
        std::fs::write(place.root.path().join("here.raw"), "new").unwrap();
        place
    }

    /// A quote and a space are part of a path like anything else.
    fn run_dir(&self) -> PathBuf {
        self.root.path().join("it's there")
    }

    fn dir(&self) -> PathBuf {
        self.run_dir().join(slug(NAME))
    }

    async fn copies(&self, by: &str) {
        let source = self.root.path().join("here.raw");
        let config = copies_to(NODE, self.run_dir());
        let copy = config.copy(NODE, NAME, GUEST, by, &source, 30);
        copy.await.unwrap();
        let files = self.files();
        assert_eq!(files["root.raw"], "new");
        assert_eq!(files["root.id"].trim(), by);
        assert_eq!(files[&format!("root.{by}.copied")].trim(), GUEST);
    }

    fn files(&self) -> Files {
        let files = std::fs::read_dir(self.dir()).unwrap();
        let read = |file: std::io::Result<std::fs::DirEntry>| {
            let file = file.unwrap();
            let what = std::fs::read_to_string(file.path()).unwrap();
            (file.file_name().into_string().unwrap(), what)
        };
        files.map(read).collect()
    }

    fn set_aside(&self) -> Files {
        let mut files = self.files();
        files.retain(|name, _| name.starts_with("set-aside."));
        files
    }
}

#[tokio::test]
async fn an_old_copy_of_this_guest_is_replaced() {
    let of_a_move = "root.0189-earlier.copied";
    for (id, mark) in [
        ("0190-guest.node-b", None),
        ("0190-guest.node-a.chosen", None),
        ("0191-move", None),
        ("0189-earlier", Some((of_a_move, GUEST))),
        ("0189-earlier.node-b\n", Some((of_a_move, "0190-guest\n"))),
    ] {
        let mut files = vec![("root.raw", "old"), ("root.id", id)];
        files.extend(mark);
        let place = Place::with(&files);
        place.copies(MOVE).await;
        assert!(place.set_aside().is_empty(), "{id}: {:?}", place.files());
    }
    // And there may be nothing.
    let place = Place::with(&[]);
    place.copies(MOVE).await;
    assert!(place.set_aside().is_empty());
}

#[tokio::test]
async fn any_other_file_is_kept_with_its_id() {
    let of_a_move = "root.0189-earlier.copied";
    for (id, mark) in [
        (None, None),
        (Some(""), None),
        (Some("two words"), None),
        (Some("../../x"), None),
        (Some("$(touch x)"), None),
        (Some("0180-another-guest.node-b"), None),
        // Of another guest, of one that is called alike, or nobody has said of which.
        (Some("0190-guest2.node-b"), None),
        (Some("0189-earlier.node-b"), None),
        (Some("0189-earlier.node-b"), Some((of_a_move, ""))),
        (
            Some("0189-earlier.node-b"),
            Some((of_a_move, "0180-another-guest")),
        ),
        // The mark of a move that has not brought this file.
        (Some("0188-one-more.node-b"), Some((of_a_move, GUEST))),
    ] {
        let mut files = vec![("root.raw", "old")];
        files.extend(id.map(|id| ("root.id", id)));
        files.extend(mark);
        let place = Place::with(&files);
        place.copies(MOVE).await;
        let kept = place.set_aside();
        assert_eq!(kept["set-aside.0191-move.0.raw"], "old", "{id:?}");
        let its = kept.get("set-aside.0191-move.0.id").map(String::as_str);
        assert_eq!(its, id, "{kept:?}");
    }
}

#[tokio::test]
async fn what_was_set_aside_before_is_not_replaced_either() {
    let place = Place::with(&[("root.raw", "first")]);
    place.copies(MOVE).await;
    std::fs::write(place.dir().join("root.raw"), "second").unwrap();
    std::fs::remove_file(place.dir().join("root.id")).unwrap();
    place.copies(MOVE).await;
    // The copy itself is replaced by the next one.
    place.copies(MOVE).await;
    place.copies("0192-next").await;
    let kept = place.set_aside();
    assert_eq!(kept["set-aside.0191-move.0.raw"], "first");
    assert_eq!(kept["set-aside.0191-move.1.raw"], "second");
    assert_eq!(kept.len(), 2, "{kept:?}");
}
