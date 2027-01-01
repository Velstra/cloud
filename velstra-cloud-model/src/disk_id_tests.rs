use super::*;
use crate::{
    meta::{Meta, Placement, ResourceName},
    resources::{InstanceSpec, InstanceStatus},
    root_disk::{Seen, has_none_yet, is_elsewhere, note as note_seen},
};

const A: &str = "node-a";
const B: &str = "node-b";
const MOVE: &str = "uid-of-the-move";

/// One that no node has reported on.
fn guest() -> Instance {
    let name = ResourceName::parse("projects/p1/instances/i1").unwrap();
    let meta = Meta::new(name, Placement::new("eu", "cell-1"));
    Instance::new(meta, InstanceSpec::default(), InstanceStatus::default())
}

/// One that `node` has, and has given an id.
fn held_by(node: &str) -> Instance {
    let mut guest = guest();
    guest.status.node = Some(node.into());
    let id = given_by(&guest, node);
    note(&mut guest, &id);
    guest
}

fn of_guest(guest: &Instance) -> Option<&str> {
    match said(&guest.status) {
        Said::Id(id) => Some(id),
        _ => None,
    }
}

/// As its new node stores it before it looks.
fn taken_by(node: &str, mut guest: Instance) -> Instance {
    guest.status.node = Some(node.into());
    note_taken(&mut guest, node, false);
    guest
}

fn with(id: &str) -> Found<'_> {
    Found {
        id: Some(id),
        ..Default::default()
    }
}

fn is_its(guest: &Instance, node: &str, found: Found<'_>) -> bool {
    matches!(whose(guest, node, found), Whose::Its(_))
}

#[test]
fn a_guest_has_the_disk_with_its_id_and_no_other() {
    let guest = held_by(A);
    let its = of_guest(&guest).unwrap();
    assert!(is_its(&guest, A, with(its)));
    for other in [with(MOVE), with(&given_by(&guest, B)), Found::default()] {
        for found in [
            other,
            Found {
                may_run: true,
                ..other
            },
            Found {
                has_arrived: true,
                ..other
            },
            Found {
                is_shared: true,
                ..other
            },
        ] {
            let said = Whose::NotIts(its.to_string());
            assert_eq!(whose(&guest, A, found), said, "{found:?}");
        }
    }
}

/// The move has given the copy an id, and the guest has it from the moment it was let go.
#[test]
fn the_disk_that_a_move_has_left_is_the_guests_no_more() {
    let mut guest = held_by(A);
    let old = of_guest(&guest).unwrap().to_string();
    // Until then a copy that is complete changes nothing.
    assert!(is_its(&guest, A, with(&old)));
    assert!(!is_its(&guest, B, with(MOVE)));
    note(&mut guest, MOVE);
    guest.status.node = None;
    assert!(is_its(&guest, B, with(MOVE)));
    for node in [A, B] {
        let found = Found {
            has_arrived: true,
            ..with(&old)
        };
        assert!(!is_its(&guest, node, found), "{node}");
    }
}

/// Let go and not yet taken, both are the same. The write that takes the guest decides.
#[test]
fn whoever_takes_a_guest_out_of_a_move_has_its_disk() {
    let old = given_by(&guest(), A);
    let sent = [MOVE.to_string()];
    let source = Found {
        sent_by: &sent,
        ..with(&old)
    };
    let mut let_go = held_by(A);
    note(&mut let_go, MOVE);

    let there = taken_by(B, let_go.clone());
    assert!(is_its(&there, B, with(MOVE)));
    let back = taken_by(A, let_go);
    assert!(is_its(&back, A, source));
    // It has written to it since it was copied, or another move has copied it.
    assert!(!is_its(&back, A, with(&old)));
    let another = ["another-move".to_string()];
    assert!(!is_its(
        &back,
        A,
        Found {
            sent_by: &another,
            ..source
        }
    ));

    // The other one is an old copy from then on, whoever gives the guest back.
    for (mut guest, node, found) in [(there, A, source), (back, B, with(MOVE))] {
        guest.status.node = None;
        assert!(!is_its(&taken_by(node, guest), node, found), "{node}");
    }
}

/// The copy came to its end, and the guest stayed where it was and went on writing.
#[test]
fn a_copy_that_the_guest_was_not_let_go_with_is_not_its_disk() {
    let copied = Found {
        copied_by: Some(MOVE),
        has_arrived: true,
        ..with(MOVE)
    };
    let mut before_ids = guest();
    note_seen(&mut before_ids, Seen::Here);
    before_ids.status.observed_generation = 1;
    for guest in [held_by(A), before_ids] {
        assert!(!is_its(&taken_by(B, guest), B, copied));
    }
}

/// It writes down that the copy is complete, and knows nothing of ids: neither beside the
/// disk nor on the guest is the one of this copy.
#[test]
fn an_older_source_brings_a_guest_with_its_copy_or_not_at_all() {
    let mut guest = held_by(A);
    guest.status.node = None;
    let old = given_by(&guest, B);
    let copied = Found {
        copied_by: Some(MOVE),
        has_arrived: true,
        ..with(&old)
    };
    let its = format!("{MOVE}.{B}");
    assert_eq!(whose(&guest, B, copied), Whose::Its(its.clone()));
    // It has written that down, and was stopped before it could say it of the guest.
    let again = Found {
        id: Some(&its),
        ..copied
    };
    assert_eq!(whose(&guest, B, again), Whose::Its(its.clone()));
    let without = Found {
        copied_by: None,
        ..copied
    };
    assert!(!is_its(&guest, B, without));
    assert!(!is_its(
        &guest,
        B,
        Found {
            id: None,
            ..without
        }
    ));
}

/// From an agent before ids, which has said nothing of them.
#[test]
fn a_disk_from_before_ids_is_taken_where_the_guest_is_known_to_have_it() {
    let arrived = Found {
        has_arrived: true,
        ..Default::default()
    };
    let shared = Found {
        is_shared: true,
        ..Default::default()
    };
    let runs = Found {
        may_run: true,
        ..Default::default()
    };
    for is_seen in [false, true] {
        let mut guest = guest();
        if is_seen {
            note_seen(&mut guest, Seen::Here);
        }
        guest.status.observed_generation = 1;
        guest.status.node = Some(A.into());
        for found in [runs, arrived, shared, Found::default()] {
            let its = Whose::Its(given_by(&guest, A));
            assert_eq!(whose(&guest, A, found), its, "{found:?}");
        }
        let guest = taken_by(B, guest);
        for found in [runs, arrived, shared] {
            assert!(is_its(&guest, B, found), "{found:?}");
        }
        // On a node that it was neither on nor moved to.
        assert!(!is_its(&guest, B, Found::default()), "{is_seen}");
        assert!(is_elsewhere(&guest, false), "it had one");
    }
}

/// Of an earlier one with the same name, or of nobody knows whom.
#[test]
fn a_new_guest_does_not_take_a_disk_that_is_there() {
    let found = [
        Found::default(),
        with("uid-of-another.node-a"),
        Found {
            is_shared: true,
            ..Default::default()
        },
        Found {
            is_shared: true,
            ..with("uid-of-another.node-a")
        },
    ];
    // Also when its node has reported on it, and could not look at the disk.
    for observed in [0, 1] {
        for is_taken in [false, true] {
            if observed == 1 && !is_taken {
                continue;
            }
            let mut guest = guest();
            if is_taken {
                guest = taken_by(A, guest);
            }
            guest.status.observed_generation = observed;
            for found in found {
                let given = given_by(&guest, A);
                assert_eq!(whose(&guest, A, found), Whose::NotIts(given), "{found:?}");
            }
            note_another(&mut guest);
            guest.status.observed_generation = 1;
            for found in found {
                assert!(!is_its(&guest, A, found), "{found:?}");
            }
            // None is made beside it. Without that file the guest gets its own.
            assert!(is_elsewhere(&guest, false));
            note_seen(&mut guest, Seen::Not);
            assert!(has_none_yet(&guest) && !is_elsewhere(&guest, false));
        }
    }
}

/// The id is written down before the disk has its name, and said after that.
#[test]
fn a_disk_that_was_just_made_is_the_guests_though_nobody_has_said_so() {
    for is_said_to_have_none in [false, true] {
        let mut guest = guest();
        if is_said_to_have_none {
            guest = taken_by(A, guest);
        }
        let made = given_by(&guest, A);
        assert_eq!(whose(&guest, A, with(&made)), Whose::Its(made.clone()));
        // Another node finds it only in a directory that both have.
        assert!(!is_its(&guest, B, with(&made)));
        let shared = Found {
            is_shared: true,
            ..with(&made)
        };
        assert_eq!(whose(&guest, B, shared), Whose::Its(made));
    }
}

/// What the node says to write beside it is what it goes by.
#[test]
fn somebody_who_writes_the_id_down_decides() {
    let mut left = guest();
    note_another(&mut left);
    let mut without_id = guest();
    note_seen(&mut without_id, Seen::Here);
    note_another(&mut without_id);
    for guest in [left, without_id, held_by(A)] {
        let Whose::NotIts(id) = whose(&guest, B, Found::default()) else {
            panic!("it takes any disk: {guest:?}");
        };
        assert_eq!(whose(&guest, B, with(&id)), Whose::Its(id));
    }
}

#[test]
fn that_it_had_a_disk_is_not_forgotten() {
    for seen in [Seen::Here, Seen::NotAfterAMove, Seen::NotWhileItRuns] {
        let mut guest = guest();
        note_seen(&mut guest, seen);
        note_another(&mut guest);
        guest.status.node = Some(A.into());
        assert!(is_elsewhere(&guest, false), "{seen:?}");
        assert!(!is_its(&guest, A, Found::default()), "{seen:?}");
        note_another(&mut guest);
        assert!(is_elsewhere(&guest, false), "{seen:?}");
    }
    let mut guest = held_by(A);
    let id = of_guest(&guest).unwrap().to_string();
    note_another(&mut guest);
    assert_eq!(of_guest(&guest), Some(id.as_str()));
}

/// Nobody can tell what was said, so no file is taken for it: not one that is known to this
/// node, and not one that a move has brought.
#[test]
fn an_id_that_cannot_be_read_is_not_one_that_was_never_said() {
    for message in [
        "its id is ",
        "its id is a b",
        "something else",
        "its id is ../x",
    ] {
        let mut guest = held_by(A);
        guest.status.observed_generation = 1;
        let said_here = &mut guest.status.conditions[0];
        said_here.message = message.into();
        assert_eq!(said(&guest.status), Said::Unclear, "{message}");
        let given = given_by(&guest, A);
        let all = Found {
            copied_by: Some(MOVE),
            may_run: true,
            has_arrived: true,
            is_shared: true,
            ..with(&given)
        };
        for found in [all, with(&given), Found::default()] {
            assert!(!is_its(&guest, A, found), "{message}: {found:?}");
        }
        assert!(is_elsewhere(&guest, false));
        let Whose::NotIts(chosen) = whose(&guest, A, Found::default()) else {
            unreachable!()
        };
        assert!(is_its(&guest, A, with(&chosen)), "{message}");
    }
}

/// Nothing that is noted of the disk later takes the id away.
#[test]
fn only_another_id_takes_the_place_of_one() {
    let mut guest = held_by(A);
    let id = of_guest(&guest).unwrap().to_string();
    for seen in [
        Seen::Here,
        Seen::Not,
        Seen::NotAfterAMove,
        Seen::NotWhileItRuns,
    ] {
        note_seen(&mut guest, seen);
        note_another(&mut guest);
        note_taken(&mut guest, B, false);
        assert_eq!(of_guest(&guest), Some(id.as_str()), "{seen:?}");
    }
    note(&mut guest, MOVE);
    assert_eq!(of_guest(&guest), Some(MOVE));
}

#[test]
fn what_is_beside_a_disk_is_an_id_or_nothing() {
    assert_eq!(read(" a-b.node-1\n"), Some("a-b.node-1"));
    let long = "a".repeat(LONGEST + 1);
    for text in ["", "  \n", "a b", "a\nb", "\u{0}\u{0}", long.as_str()] {
        assert_eq!(read(text), None, "{text:?}");
    }
}

/// Its node was an older one that let it go without a word.
#[test]
fn a_guest_that_a_move_has_brought_had_a_disk() {
    let mut guest = guest();
    guest.status.node = Some(B.into());
    note_taken(&mut guest, B, true);
    note_seen(&mut guest, Seen::NotAfterAMove);
    assert!(is_elsewhere(&guest, false));
}

/// An agent, an API or a controller from before ids writes the object again with the fields
/// it knows. These are the ones of v0.1.0.
#[test]
fn a_write_back_by_v0_1_0_keeps_the_id() {
    use serde::{Deserialize, Serialize};
    use serde_json::{Value, from_value, to_value};

    #[derive(Serialize, Deserialize)]
    struct Status {
        observed_generation: u64,
        conditions: Vec<Said010>,
        state: Value,
        node: Option<String>,
        #[serde(default)]
        addresses: Vec<String>,
        vmm_pid: Option<u32>,
        started_at: Option<Value>,
    }
    #[derive(Serialize, Deserialize)]
    struct Said010 {
        kind: String,
        status: Value,
        reason: String,
        message: String,
        observed_generation: u64,
        last_transition: Value,
    }

    let mut guest = held_by(A);
    guest.status.on_node_loss = Some(Default::default());
    let written: Status = from_value(to_value(&guest.status).unwrap()).unwrap();
    let read: InstanceStatus = from_value(to_value(&written).unwrap()).unwrap();
    assert_eq!(read.on_node_loss, None, "a field that is newer is lost");
    guest.status = read;
    assert_eq!(of_guest(&guest), Some(given_by(&guest, A).as_str()));
}
