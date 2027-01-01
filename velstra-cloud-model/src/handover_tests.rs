//! The handover as a table. That it holds when everybody runs at once and
//! anybody may fail is `velstra-cloud-e2e/tests/handover.rs`.

use super::*;
use crate::{
    meta::{Condition, Placement, ResourceName},
    migration::{MigrationSpec, MigrationStatus, arrived, migration_condition, should_reassign},
    resources::{DesiredState, InstanceSpec, InstanceStatus, Resource},
};

const NOW: Timestamp = Timestamp(1_800_000_000_000);
const RUNNING: SourceView = SourceView {
    running: true,
    sending: false,
    unclear: false,
};
const SENDING: SourceView = SourceView {
    running: true,
    sending: true,
    unclear: false,
};
const EMPTY: SourceView = SourceView {
    running: false,
    sending: false,
    unclear: false,
};
const SILENT: SourceView = SourceView {
    running: false,
    sending: false,
    unclear: true,
};

fn instance() -> Instance {
    Resource::new(
        Meta::new(
            ResourceName::parse("projects/p1/instances/i1").unwrap(),
            Placement::new("eu", "cell-1"),
        ),
        InstanceSpec {
            node: Some("node-a".into()),
            ..Default::default()
        },
        InstanceStatus {
            state: InstanceState::Running,
            node: Some("node-a".into()),
            ..Default::default()
        },
    )
}

fn migration(state: ReceiverState) -> Migration {
    let mut m = Resource::new(
        Meta::new(
            ResourceName::parse("projects/p1/migrations/m1").unwrap(),
            Placement::new("eu", "cell-1"),
        ),
        MigrationSpec {
            instance: "projects/p1/instances/i1".into(),
            from_node: "node-a".into(),
            to_node: "node-b".into(),
            ..Default::default()
        },
        MigrationStatus {
            node: Some("node-b".into()),
            receiver_url: Some("tcp:node-b:4900".into()),
            receiver_ready: state == ReceiverState::Waiting,
            receiver_state: state,
            ..Default::default()
        },
    );
    m.meta.created_at = Timestamp(NOW.0 - 1000);
    m.meta.add_finalizer(MIGRATION_FINALIZER);
    m
}

fn said(m: &Migration, state: TransferState) -> Instance {
    let mut i = instance();
    i.status.transfer = Some(GuestTransfer {
        migration: m.meta.uid.clone(),
        state,
        since: Timestamp(NOW.0 - 500),
    });
    i
}

fn deleted(mut m: Migration) -> Migration {
    m.meta.deleted_at = Some(NOW);
    m
}

fn listening(phase: ReceiverPhase) -> DestinationView {
    DestinationView {
        running: false,
        receiver: Some(phase),
        absent: false,
        asked_for_ms: 0,
    }
}

const NOTHING_HERE: DestinationView = DestinationView {
    running: false,
    receiver: None,
    absent: true,
    asked_for_ms: 0,
};
const ARRIVED: DestinationView = DestinationView {
    running: true,
    receiver: None,
    absent: false,
    asked_for_ms: 0,
};

#[test]
fn a_guest_is_sent_only_once_that_is_written_down() {
    let m = migration(ReceiverState::Waiting);
    assert_eq!(
        source_step(&m, &instance(), RUNNING, NOW),
        SourceStep::Announce
    );
    let i = said(&m, TransferState::Sending);
    assert_eq!(source_step(&m, &i, RUNNING, NOW), SourceStep::Send);
    assert_eq!(source_step(&m, &i, SENDING, NOW), SourceStep::Watch);
}

#[test]
fn nothing_is_sent_to_a_node_that_could_not_answer_afterwards() {
    for state in [
        ReceiverState::Unreported,
        ReceiverState::Preparing,
        ReceiverState::Receiving,
        ReceiverState::Closed,
    ] {
        let mut m = migration(state);
        m.status.receiver_ready = true;
        assert_eq!(
            source_step(&m, &instance(), RUNNING, NOW),
            SourceStep::Nothing,
            "{state:?}"
        );
    }
    let mut unguarded = migration(ReceiverState::Waiting);
    unguarded.meta.remove_finalizer(MIGRATION_FINALIZER);
    assert_eq!(
        source_step(&unguarded, &instance(), RUNNING, NOW),
        SourceStep::Nothing,
        "it could be deleted under the guest"
    );
}

#[test]
fn a_guest_that_was_never_sent_is_an_ordinary_guest_of_its_node() {
    // It crashed while the destination was still getting ready. There is no
    // second copy to be afraid of, and nobody to wait for.
    for state in [
        ReceiverState::Unreported,
        ReceiverState::Preparing,
        ReceiverState::Waiting,
    ] {
        assert_eq!(
            source_step(&migration(state), &instance(), EMPTY, NOW),
            SourceStep::Nothing,
            "{state:?}"
        );
    }
}

#[test]
fn a_guest_that_is_gone_after_it_was_sent_is_asked_about_and_not_started() {
    for state in [
        ReceiverState::Preparing,
        ReceiverState::Waiting,
        ReceiverState::Receiving,
        ReceiverState::Unreported,
    ] {
        for deleting in [false, true] {
            let mut m = migration(state);
            if deleting {
                m = deleted(m);
            }
            for word in [TransferState::Sending, TransferState::Gone] {
                assert_eq!(
                    source_step(&m, &said(&m, word), EMPTY, NOW),
                    SourceStep::Ask,
                    "{state:?} {word:?} deleting={deleting}"
                );
            }
        }
    }
}

#[test]
fn only_the_destination_decides_what_became_of_it() {
    let there = migration(ReceiverState::Holding);
    let not_there = migration(ReceiverState::Closed);
    for seen in [EMPTY, RUNNING] {
        for word in [TransferState::Sending, TransferState::Gone] {
            // Running here as well: the last message was lost and the source's
            // hypervisor resumed its copy.
            assert_eq!(
                source_step(&there, &said(&there, word), seen, NOW),
                SourceStep::LetGo
            );
            assert_eq!(
                source_step(&not_there, &said(&not_there, word), seen, NOW),
                SourceStep::Stay
            );
        }
    }
    // Settled, and then it stays settled.
    let i = said(&not_there, TransferState::Stayed);
    for seen in [EMPTY, RUNNING] {
        assert_eq!(source_step(&not_there, &i, seen, NOW), SourceStep::Nothing);
    }
}

/// A migration of another project moves nothing. One that had begun is settled
/// like one that was cancelled, because the guest may be on its way.
#[test]
fn a_migration_of_another_project_begins_nothing_and_leaves_nothing_open() {
    let theirs = |state| {
        let mut m = migration(state);
        m.meta.name = ResourceName::parse("projects/p2/migrations/m1").unwrap();
        m
    };
    let m = theirs(ReceiverState::Waiting);
    assert_eq!(
        source_step(&m, &instance(), RUNNING, NOW),
        SourceStep::Nothing
    );
    let waiting = DestinationView {
        receiver: Some(ReceiverPhase::Waiting),
        ..Default::default()
    };
    assert_eq!(
        destination_step(&m, Some(&instance()), waiting, NOW),
        DestinationStep::Close
    );

    let i = said(&m, TransferState::Sending);
    assert_eq!(source_step(&m, &i, RUNNING, NOW), SourceStep::Watch);
    let m = theirs(ReceiverState::Receiving);
    let i = said(&m, TransferState::Sending);
    assert_eq!(source_step(&m, &i, SENDING, NOW), SourceStep::Cancel);
    assert_eq!(source_step(&m, &i, EMPTY, NOW), SourceStep::Ask);
    let arriving = DestinationView {
        receiver: Some(ReceiverPhase::Receiving),
        ..Default::default()
    };
    assert_eq!(
        destination_step(&m, Some(&i), arriving, NOW),
        DestinationStep::Nothing,
        "it may be about to run there"
    );
    let m = theirs(ReceiverState::Holding);
    let i = said(&m, TransferState::Sending);
    assert_eq!(source_step(&m, &i, EMPTY, NOW), SourceStep::LetGo);
}

#[test]
fn a_transfer_nobody_wants_is_cancelled_and_then_waited_for() {
    let m = deleted(migration(ReceiverState::Receiving));
    let i = said(&m, TransferState::Sending);
    assert_eq!(source_step(&m, &i, SENDING, NOW), SourceStep::Cancel);
    assert_eq!(source_step(&m, &i, RUNNING, NOW), SourceStep::Watch);

    let mut late = migration(ReceiverState::Waiting);
    late.meta.created_at = Timestamp(NOW.0 - 3_600_000);
    let i = said(&late, TransferState::Sending);
    assert_eq!(source_step(&late, &i, SENDING, NOW), SourceStep::Cancel);
    assert_eq!(source_step(&late, &i, RUNNING, NOW), SourceStep::Watch);

    let m = migration(ReceiverState::Receiving);
    let mut i = said(&m, TransferState::Sending);
    i.meta.deleted_at = Some(NOW);
    assert_eq!(source_step(&m, &i, SENDING, NOW), SourceStep::Cancel);
}

#[test]
fn an_open_transfer_is_not_written_over_by_another_one() {
    let first = migration(ReceiverState::Receiving);
    let i = said(&first, TransferState::Sending);
    let mut second = migration(ReceiverState::Waiting);
    second.meta.uid = "another".into();
    for m in [second.clone(), deleted(second)] {
        assert_eq!(source_step(&m, &i, RUNNING, NOW), SourceStep::Nothing);
    }
}

#[test]
fn the_destination_listens_until_nobody_wants_it_to() {
    let i = instance();
    let m = migration(ReceiverState::Preparing);
    assert_eq!(
        destination_step(&m, Some(&i), NOTHING_HERE, NOW),
        DestinationStep::Listen
    );
    assert_eq!(
        destination_step(&m, Some(&i), listening(ReceiverPhase::Waiting), NOW),
        DestinationStep::Nothing
    );
    assert_eq!(
        destination_step(&m, Some(&i), listening(ReceiverPhase::Failed), NOW),
        DestinationStep::Close,
        "a receiver that failed was reported as ready for ever"
    );
    let gone = deleted(m);
    assert_eq!(
        destination_step(&gone, Some(&i), listening(ReceiverPhase::Waiting), NOW),
        DestinationStep::Close
    );
    assert_eq!(
        destination_step(&gone, Some(&i), NOTHING_HERE, NOW),
        DestinationStep::Nothing
    );
}

#[test]
fn a_guest_on_its_way_in_is_not_turned_away() {
    let arriving = listening(ReceiverPhase::Receiving);
    let m = deleted(migration(ReceiverState::Receiving));
    assert_eq!(
        destination_step(&m, Some(&instance()), arriving, NOW),
        DestinationStep::Nothing
    );
    // The source has lost it. What is still on the wire gets time to load, and
    // then there is nothing left to wait for.
    let mut i = said(&m, TransferState::Gone);
    // The time the source wrote is by the source's clock, and does not count.
    i.status.transfer.as_mut().unwrap().since = Timestamp(NOW.0 - 10 * LAST_BYTES_GRACE_MS);
    let after = |asked_for_ms| DestinationView {
        asked_for_ms,
        ..arriving
    };
    assert_eq!(
        destination_step(&m, Some(&i), after(LAST_BYTES_GRACE_MS - 1), NOW),
        DestinationStep::Nothing
    );
    assert_eq!(
        destination_step(&m, Some(&i), after(LAST_BYTES_GRACE_MS), NOW),
        DestinationStep::Abandon
    );
}

#[test]
fn closed_is_said_only_when_it_is_final() {
    let i = instance();
    let m = migration(ReceiverState::Preparing);
    let state = |m: &Migration, i: &Instance, seen| receiver_state(m, Some(i), seen, NOW);

    // Nothing here at the moment, and it will listen again.
    assert_eq!(state(&m, &i, NOTHING_HERE), ReceiverState::Preparing);
    // Asked, or called off.
    assert_eq!(
        state(&m, &said(&m, TransferState::Gone), NOTHING_HERE),
        ReceiverState::Closed
    );
    assert_eq!(
        state(&deleted(m.clone()), &i, NOTHING_HERE),
        ReceiverState::Closed
    );
    // A hypervisor that does not answer may be running it.
    let silent = DestinationView {
        absent: false,
        ..NOTHING_HERE
    };
    assert_eq!(
        state(&m, &said(&m, TransferState::Gone), silent),
        ReceiverState::Preparing
    );
    assert_eq!(
        destination_step(&m, Some(&said(&m, TransferState::Gone)), silent, NOW),
        DestinationStep::Close
    );
}

#[test]
fn the_two_final_words_are_never_taken_back() {
    let i = instance();
    for word in [ReceiverState::Holding, ReceiverState::Closed] {
        for m in [migration(word), deleted(migration(word))] {
            for seen in [
                NOTHING_HERE,
                ARRIVED,
                listening(ReceiverPhase::Waiting),
                listening(ReceiverPhase::Failed),
            ] {
                assert_eq!(receiver_state(&m, Some(&i), seen, NOW), word);
                assert_ne!(
                    destination_step(&m, Some(&i), seen, NOW),
                    DestinationStep::Listen
                );
            }
        }
    }
}

#[test]
fn a_guest_that_arrived_is_said_to_be_there_even_if_nobody_wants_it() {
    let m = deleted(migration(ReceiverState::Receiving));
    assert_eq!(
        receiver_state(&m, Some(&instance()), ARRIVED, NOW),
        ReceiverState::Holding
    );
    assert_eq!(
        destination_step(&m, Some(&instance()), ARRIVED, NOW),
        DestinationStep::Nothing
    );
}

#[test]
fn a_deleted_migration_goes_when_both_sides_have_said_where_the_guest_is() {
    let waits = |state, word: Option<TransferState>| {
        let m = deleted(migration(state));
        let i = word.map_or_else(instance, |w| said(&m, w));
        (
            waiting_for(&m, &i).map(str::to_string),
            may_forget(&m, Some(&i)),
        )
    };
    let a = Some("node-a".to_string());
    let b = Some("node-b".to_string());
    use ReceiverState::*;
    assert_eq!(waits(Waiting, None), (b.clone(), false));
    assert_eq!(waits(Receiving, Some(TransferState::Sending)), (b, false));
    assert_eq!(waits(Closed, None), (a.clone(), false));
    assert_eq!(waits(Closed, Some(TransferState::Gone)), (a.clone(), false));
    assert_eq!(waits(Holding, Some(TransferState::Stayed)), (a, false));
    assert_eq!(waits(Closed, Some(TransferState::Stayed)), (None, true));

    // Nothing was sent, so what does not answer there is not this guest. While the
    // source has not said so, or with a receiver that answers, it is waited for.
    let b = Some("node-b".to_string());
    assert_eq!(waits(Receiving, Some(TransferState::Stayed)), (None, true));
    assert_eq!(waits(Receiving, None), (b.clone(), false));
    assert_eq!(
        waits(Receiving, Some(TransferState::Gone)),
        (b.clone(), false)
    );
    assert_eq!(waits(Waiting, Some(TransferState::Stayed)), (b, false));

    // A source that is down and had begun is told when it comes back.
    let mut m = deleted(migration(Closed));
    m.meta.labels.insert(SOURCE_FENCED_LABEL.into(), "1".into());
    assert!(!may_forget(&m, Some(&said(&m, TransferState::Sending))));
    assert!(may_forget(&m, Some(&instance())), "it never began");
    let mut elsewhere = said(&m, TransferState::Sending);
    elsewhere.spec.node = Some("node-c".into());
    elsewhere.status.node = None;
    assert!(may_forget(&m, Some(&elsewhere)), "it was recovered");

    // Handed over: the ordinary record says where it is.
    let m = deleted(migration(Holding));
    let mut i = instance();
    i.status.node = None;
    assert!(!may_forget(&m, Some(&i)), "nobody has been given it yet");
    assert!(should_reassign(&m, &i));
    i.spec.node = Some("node-b".into());
    assert!(may_forget(&m, Some(&i)));
    assert!(may_forget(&m, None), "the instance is gone");

    // Never taken up by the destination.
    let mut m = deleted(migration(Unreported));
    m.status.node = None;
    assert!(!may_forget(&m, Some(&instance())));
    assert!(may_forget(&m, Some(&said(&m, TransferState::Stayed))));
}

#[test]
fn a_fenced_destination_counts_as_an_answer() {
    let mut m = migration(ReceiverState::Receiving);
    m.meta
        .labels
        .insert(DESTINATION_FENCED_LABEL.into(), "17".into());
    let i = said(&m, TransferState::Gone);
    assert_eq!(source_step(&m, &i, EMPTY, NOW), SourceStep::Stay);
    // It comes back. What it was told then is still true.
    assert_eq!(
        destination_step(&m, Some(&i), ARRIVED, NOW),
        DestinationStep::Kill
    );
    assert_ne!(
        receiver_state(&m, Some(&i), ARRIVED, NOW),
        ReceiverState::Holding
    );
    assert_eq!(
        receiver_state(&m, Some(&i), NOTHING_HERE, NOW),
        ReceiverState::Closed
    );
}

#[test]
fn a_guest_that_died_with_its_destination_is_started_from_its_disk() {
    let mut m = migration(ReceiverState::Holding);
    let i = said(&m, TransferState::Gone);
    assert_eq!(source_step(&m, &i, EMPTY, NOW), SourceStep::LetGo);

    m.meta
        .labels
        .insert(DESTINATION_FENCED_LABEL.into(), "17".into());
    // What the source has left of it is older than the disk.
    assert_eq!(source_step(&m, &i, RUNNING, NOW), SourceStep::End);
    assert_eq!(source_step(&m, &i, EMPTY, NOW), SourceStep::Stay);
    // Started here again, it is an ordinary guest.
    let i = said(&m, TransferState::Stayed);
    assert_eq!(source_step(&m, &i, RUNNING, NOW), SourceStep::Nothing);
    assert_eq!(
        source_step(&m, &instance(), RUNNING, NOW),
        SourceStep::Nothing
    );

    // Let go already, and then the destination died: nobody hands it over.
    let mut i = instance();
    i.status.node = None;
    assert!(!should_reassign(&m, &i));

    // The destination returns. A copy there is ended, unless the guest was left
    // assigned to it.
    assert_eq!(
        destination_step(&m, Some(&i), ARRIVED, NOW),
        DestinationStep::Kill
    );
    i.spec.node = Some("node-b".into());
    assert_eq!(
        destination_step(&m, Some(&i), ARRIVED, NOW),
        DestinationStep::Nothing
    );
}

#[test]
fn a_fenced_source_gives_the_guest_to_the_destination_only_if_it_is_there() {
    for (state, taken, held_back) in [
        (ReceiverState::Holding, true, true),
        (ReceiverState::Receiving, false, true),
        (ReceiverState::Closed, false, false),
    ] {
        let mut m = migration(state);
        assert!(!taken_from_a_dead_source(&m, &instance()), "not proven");
        m.meta
            .labels
            .insert(SOURCE_FENCED_LABEL.into(), "17".into());
        assert_eq!(taken_from_a_dead_source(&m, &instance()), taken);
        assert_eq!(holds_back_recovery(&m), held_back);
    }
    let mut m = migration(ReceiverState::Receiving);
    m.meta
        .labels
        .insert(SOURCE_FENCED_LABEL.into(), "17".into());
    assert_eq!(
        destination_step(
            &m,
            Some(&instance()),
            listening(ReceiverPhase::Receiving),
            NOW
        ),
        DestinationStep::Abandon
    );
}

#[test]
fn a_node_that_is_waited_for_is_named() {
    let m = migration(ReceiverState::Receiving);
    let c = migration_condition(&m, Some(&said(&m, TransferState::Gone)), 1);
    assert_eq!(c.reason, "WaitingForDestination");
    assert!(c.message.contains("node-b"), "{}", c.message);
    assert!(c.message.contains(crate::ha::FENCED_HEARTBEAT_LABEL));
    // Also after its time is up: waiting longer does not answer it.
    let c = migration_condition(&m, Some(&said(&m, TransferState::Gone)), 1_000_000);
    assert_eq!(c.reason, "WaitingForDestination");

    let gone = deleted(migration(ReceiverState::Waiting));
    let c = migration_condition(&gone, Some(&instance()), 1);
    assert_eq!(c.reason, "Cancelling");
    assert!(c.message.contains("node-b"), "{}", c.message);

    let m = migration(ReceiverState::Closed);
    let c = migration_condition(&m, Some(&said(&m, TransferState::Stayed)), 1);
    assert_eq!(c.reason, "NotMoved");
    assert_eq!(c.status, crate::meta::ConditionStatus::False);
}

/// Every pair of things the two sides can see and say: the source never starts
/// the guest while the destination could still be running it.
#[test]
fn the_source_never_starts_a_guest_that_could_be_running_elsewhere() {
    use ReceiverState::*;
    for receiver in [Unreported, Preparing, Waiting, Receiving, Holding, Closed] {
        for word in [TransferState::Sending, TransferState::Gone] {
            for deleting in [false, true] {
                for late in [false, true] {
                    let mut m = migration(receiver);
                    if deleting {
                        m = deleted(m);
                    }
                    if late {
                        m.meta.created_at = Timestamp(0);
                    }
                    let step = source_step(&m, &said(&m, word), EMPTY, NOW);
                    assert!(
                        step != SourceStep::Nothing
                            && (step != SourceStep::Stay || receiver == Closed),
                        "{receiver:?} {word:?} deleting={deleting} late={late}: {step:?}"
                    );
                }
            }
        }
    }
}

#[test]
fn a_hypervisor_that_does_not_answer_has_said_nothing() {
    for state in [
        ReceiverState::Waiting,
        ReceiverState::Receiving,
        ReceiverState::Preparing,
    ] {
        let m = migration(state);
        let i = said(&m, TransferState::Sending);
        assert_eq!(source_step(&m, &i, SILENT, NOW), SourceStep::Watch);
        assert_eq!(
            source_step(&m, &instance(), SILENT, NOW),
            SourceStep::Nothing
        );
        let m = deleted(m);
        assert_eq!(source_step(&m, &i, SILENT, NOW), SourceStep::Watch);
    }
    // What the destination says does not depend on it.
    let m = migration(ReceiverState::Holding);
    let i = said(&m, TransferState::Sending);
    assert_eq!(source_step(&m, &i, SILENT, NOW), SourceStep::LetGo);
}

/// A source says nothing for a moment, and for the final copy it is paused. In
/// the middle of a transfer both are no reason to end it.
#[test]
fn a_silent_or_a_paused_source_is_not_ended_before_the_guest_has_arrived() {
    use ReceiverState::*;
    let paused = SourceView {
        running: false,
        ..SENDING
    };
    for receiver in [Unreported, Preparing, Waiting, Receiving, Closed] {
        for word in [TransferState::Sending, TransferState::Gone] {
            // The last one does not say that it is sending.
            for seen in [SILENT, paused, EMPTY] {
                for m in [migration(receiver), deleted(migration(receiver))] {
                    let step = source_step(&m, &said(&m, word), seen, NOW);
                    assert!(
                        !matches!(step, SourceStep::End | SourceStep::LetGo),
                        "{receiver:?} {word:?} {seen:?}: {step:?}"
                    );
                }
            }
        }
    }
}

#[test]
fn post_copy_keeps_the_source_until_its_hypervisor_is_done() {
    let mut m = migration(ReceiverState::Holding);
    m.spec.mode = MigrationMode::PostCopy;
    let i = said(&m, TransferState::Sending);
    let paused = SourceView {
        running: false,
        ..SENDING
    };
    assert_eq!(source_step(&m, &i, paused, NOW), SourceStep::Watch);
    assert_eq!(source_step(&m, &i, SILENT, NOW), SourceStep::Watch);
    assert_eq!(source_step(&m, &i, EMPTY, NOW), SourceStep::LetGo);
    // And it is not cancelled: from the switch on that loses the guest.
    let mut m = deleted(m);
    m.status.receiver_state = ReceiverState::Receiving;
    assert_eq!(source_step(&m, &i, paused, NOW), SourceStep::Watch);
}

#[test]
fn a_finished_migration_leaves_its_successor_alone() {
    // Closed and deleted, and its record still there while the next one brings
    // the same guest to the same node.
    let first = deleted(migration(ReceiverState::Closed));
    for seen in [
        ARRIVED,
        listening(ReceiverPhase::Waiting),
        listening(ReceiverPhase::Receiving),
        listening(ReceiverPhase::Failed),
    ] {
        assert_eq!(
            destination_step(&first, Some(&instance()), seen, NOW),
            DestinationStep::Nothing
        );
    }

    // The next one does not write over what the first one is waiting for.
    let mut second = migration(ReceiverState::Waiting);
    second.meta.uid = "second".into();
    let i = said(&first, TransferState::Stayed);
    let both = [first.clone(), second.clone()];
    assert_eq!(
        owed_to(&second, &i, &both).map(|m| &m.meta.uid),
        Some(&first.meta.uid)
    );
    assert_eq!(owed_to(&first, &i, &both), None);
    assert_eq!(owed_to(&second, &i, &both[1..]), None);

    // Nor does it take the first one's transfer for its own.
    let i = said(&first, TransferState::Sending);
    assert_eq!(source_step(&second, &i, SENDING, NOW), SourceStep::Nothing);
}

/// From the moment a destination has taken a migration up, it is what it was
/// then, and says so when its spec says something else.
#[test]
fn a_migration_is_what_was_taken_up() {
    let mut m = migration(ReceiverState::Holding);
    m.status.taken_up = Some(m.as_taken_up());
    let plain = migration_condition(&m, Some(&instance()), 1);
    let (guest, source, destination, mode) = (
        m.guest().to_string(),
        m.source().to_string(),
        m.destination().to_string(),
        m.mode(),
    );
    m.spec.instance = "projects/p1/instances/other".into();
    m.spec.from_node = "node-x".into();
    m.spec.to_node = "node-y".into();
    m.spec.mode = MigrationMode::PostCopy;
    assert_eq!(m.guest(), guest);
    assert_eq!(m.source(), source);
    assert_eq!(m.destination(), destination);
    assert_eq!(m.mode(), mode);
    let said = migration_condition(&m, Some(&instance()), 1);
    assert_eq!((said.reason, said.status), (plain.reason, plain.status));
    assert!(said.message.starts_with(&plain.message), "{}", said.message);
    assert!(said.message.contains("changed after"), "{}", said.message);

    // An agent from before the record: the node that claimed it is the one.
    m.status.taken_up = None;
    m.status.node = Some("node-b".into());
    assert_eq!(m.destination(), "node-b");
    m.status.node = None;
    assert_eq!(m.destination(), "node-y");
}

/// The guest was once taken from the node it is to be moved to. Until that mark
/// is gone, the same things mean something else there.
#[test]
fn nothing_is_sent_to_a_node_the_guest_was_taken_from_before_the_mark_is_gone() {
    let mut i = instance();
    let listening_there = listening(ReceiverPhase::Waiting);
    let m = migration(ReceiverState::Waiting);
    assert_eq!(source_step(&m, &i, RUNNING, NOW), SourceStep::Announce);

    crate::ha::mark_fenced_from(&mut i.meta.labels, "node-c");
    crate::ha::mark_fenced_from(&mut i.meta.labels, "node-b");
    assert_eq!(source_step(&m, &i, RUNNING, NOW), SourceStep::Nothing);
    assert_eq!(
        migration_condition(&m, Some(&i), 0).reason,
        "WaitingForController"
    );
    let sending = said(&m, TransferState::Sending);
    let marked = Instance {
        status: sending.status,
        ..i.clone()
    };
    assert_eq!(source_step(&m, &marked, RUNNING, NOW), SourceStep::Watch);

    // What runs there is the old copy, whether or not its hypervisor answers.
    for old in [
        ARRIVED,
        DestinationView {
            absent: false,
            ..NOTHING_HERE
        },
    ] {
        let m = migration(ReceiverState::Preparing);
        assert_eq!(
            destination_step(&m, Some(&i), old, NOW),
            DestinationStep::Kill
        );
        assert_ne!(
            receiver_state(&m, Some(&i), old, NOW),
            ReceiverState::Holding
        );
    }
    assert_eq!(
        destination_step(&m, Some(&i), NOTHING_HERE, NOW),
        DestinationStep::Listen
    );
    assert_eq!(
        destination_step(&m, Some(&i), listening_there, NOW),
        DestinationStep::Nothing
    );
    assert_eq!(
        receiver_state(&m, Some(&i), listening_there, NOW),
        ReceiverState::Waiting
    );
}

#[test]
fn the_mark_goes_only_once_the_node_has_shown_that_nothing_is_left() {
    let mut i = instance();
    crate::ha::mark_fenced_from(&mut i.meta.labels, "node-b");
    let free = |state| is_free_of_the_old_copy(&migration(state), &i);
    assert!(free(ReceiverState::Waiting));
    for state in [
        ReceiverState::Unreported,
        ReceiverState::Preparing,
        ReceiverState::Receiving,
        ReceiverState::Holding,
        ReceiverState::Closed,
    ] {
        assert!(!free(state), "{state:?}");
    }

    let m = migration(ReceiverState::Waiting);
    // Fenced again since it said so.
    let mut out = m.clone();
    out.meta
        .labels
        .insert(DESTINATION_FENCED_LABEL.into(), "1".into());
    assert!(!is_free_of_the_old_copy(&out, &i));
    // It still stands in the record as the holder.
    let mut unclaimed = i.clone();
    unclaimed.status.node = Some("node-b".into());
    assert!(!is_free_of_the_old_copy(&m, &unclaimed));
    // Of another node, or none.
    assert!(!is_free_of_the_old_copy(&m, &instance()));
}

/// The agent of the destination is from before this record. It listens and does
/// not say what becomes of the guest, so nothing is sent, and waiting longer or
/// giving up does not change that.
#[test]
fn a_destination_that_is_too_old_is_named_with_what_to_do_about_it() {
    let mut m = migration(ReceiverState::Unreported);
    m.status.receiver_ready = true;
    assert_eq!(
        source_step(&m, &instance(), RUNNING, NOW),
        SourceStep::Nothing
    );
    for (age_s, reason) in [(0, "DestinationTooOld"), (1_000_000, "Timeout")] {
        let moved = migration_condition(&m, Some(&instance()), age_s);
        assert_eq!(moved.reason, reason);
        assert!(
            moved.message.contains("node-b") && moved.message.contains("Upgrade the agent"),
            "{}",
            moved.message
        );
    }
    // An older source sends all the same.
    m.status.transferred_mib = 1;
    let moved = migration_condition(&m, Some(&instance()), 0);
    assert_eq!(moved.reason, "Transferring");
    m.status.transferred_mib = 0;
    // The destination has only not begun.
    m.status.receiver_ready = false;
    let moved = migration_condition(&m, Some(&instance()), 0);
    assert_eq!(moved.reason, "PreparingReceiver");
}

const PORT: &str = "projects/p1/ports/a";

/// `m` after its destination has waited for the filter of `PORT` from `since` to `now`.
fn waiting_for_a_filter(mut m: Migration, since: Timestamp, now: Timestamp) -> Migration {
    for at in [since, now] {
        let said = filter_condition(&m, PORT, at);
        crate::meta::set_condition(&mut m.status.conditions, said);
    }
    m
}

#[test]
fn a_filter_nobody_confirms_ends_the_move_before_anything_is_sent() {
    let later = |ms| Timestamp(NOW.0 + ms);
    let step = |m: &Migration, now| destination_step(m, Some(&instance()), NOTHING_HERE, now);
    let state = |m: &Migration, now| receiver_state(m, Some(&instance()), NOTHING_HERE, now);
    let preparing = || migration(ReceiverState::Preparing);

    let almost = later(FILTER_CONFIRMED_WITHIN_MS - 1);
    let m = waiting_for_a_filter(preparing(), NOW, almost);
    assert_eq!(step(&m, almost), DestinationStep::Listen);
    assert_eq!(state(&m, almost), ReceiverState::Preparing);
    // Nothing listens there, so the source does not even say that it will send.
    assert_eq!(
        source_step(&m, &instance(), RUNNING, almost),
        SourceStep::Nothing
    );

    let end = later(FILTER_CONFIRMED_WITHIN_MS);
    let mut m = waiting_for_a_filter(preparing(), NOW, end);
    assert_eq!(step(&m, end), DestinationStep::Nothing);
    assert_eq!(state(&m, end), ReceiverState::Closed);
    m.status.receiver_state = ReceiverState::Closed;
    assert_eq!(
        source_step(&m, &instance(), RUNNING, end),
        SourceStep::Nothing
    );
    // For good, also when the agent answers a moment later.
    assert_eq!(step(&m, later(3_000_000)), DestinationStep::Nothing);
}

/// Another port that is not confirmed either does not begin the wait anew.
#[test]
fn the_wait_for_the_filters_is_one_wait_for_all_ports() {
    let end = Timestamp(NOW.0 + FILTER_CONFIRMED_WITHIN_MS);
    let mut m = waiting_for_a_filter(migration(ReceiverState::Preparing), NOW, NOW);
    let other = filter_condition(&m, "projects/p1/ports/b", Timestamp(end.0 - 1));
    assert_eq!(other.status, crate::ConditionStatus::Unknown);
    crate::meta::set_condition(&mut m.status.conditions, other);
    let said = filter_condition(&m, "projects/p1/ports/b", end);
    assert_eq!(said.status, crate::ConditionStatus::False);
}

#[test]
fn a_move_that_waits_for_a_filter_names_the_node_and_the_port() {
    const CAUSE: &str =
        "Fabric's agent on node-b has not confirmed the filter of port projects/p1/ports/a";
    let end = Timestamp(NOW.0 + FILTER_CONFIRMED_WITHIN_MS);
    let mut m = waiting_for_a_filter(migration(ReceiverState::Preparing), NOW, NOW);
    let failed = crate::Condition::new(
        "HostActions",
        crate::ConditionStatus::False,
        "ActionFailed",
        "vt1 stays down",
        1,
    );
    crate::meta::set_condition(&mut m.status.conditions, failed);
    let c = crate::migration::migration_condition(&m, Some(&instance()), 1);
    assert_eq!(
        (c.status, c.reason.as_str()),
        (crate::ConditionStatus::Unknown, PORT_NOT_FILTERED)
    );
    assert!(c.message.contains(CAUSE), "{c:?}");

    let mut m = waiting_for_a_filter(m, NOW, end);
    m.status.receiver_state = ReceiverState::Closed;
    // Long after, it is still this that ended it and not the deadline.
    for age_s in [61, 1_000_000] {
        let c = crate::migration::migration_condition(&m, Some(&instance()), age_s);
        assert_eq!(
            (c.status, c.reason.as_str()),
            (crate::ConditionStatus::False, PORT_NOT_FILTERED)
        );
        assert!(c.message.contains(CAUSE), "{c:?}");
        assert!(c.message.contains("the guest stays on node-a"), "{c:?}");
        assert_eq!(c.last_transition, end);
    }
    // And one that is deleted goes like any other.
    let i = said(&m, TransferState::Stayed);
    assert_eq!(waiting_for(&deleted(m), &i), None);
}

/// A cold move whose destination has said this about its guest.
fn cold(said: Option<ConditionStatus>) -> Migration {
    let mut m = migration(ReceiverState::Unreported);
    m.spec.mode = MigrationMode::Reboot;
    m.status.node = Some(m.spec.to_node.clone());
    let said = said.map(|status| Condition::new(TAKES_THE_GUEST, status, "Said", "", 1));
    m.status.conditions = said.into_iter().collect();
    m
}

#[test]
fn only_a_yes_of_the_destination_itself_is_one() {
    assert!(is_accepted(&cold(Some(ConditionStatus::True))));
    for said in [
        None,
        Some(ConditionStatus::False),
        Some(ConditionStatus::Unknown),
    ] {
        assert!(!is_accepted(&cold(said)), "{said:?}");
    }
    let mut m = cold(Some(ConditionStatus::True));
    m.status.node = None;
    assert!(!is_accepted(&m), "nobody has taken it up");
}

/// Asked while the source has the guest. Once it is down there, a yes is kept.
#[test]
fn a_destination_answers_until_the_guest_is_down_on_its_yes() {
    let yes = cold(Some(ConditionStatus::True));
    let no = cold(Some(ConditionStatus::False));
    let mut guest = instance();
    guest.status.state = InstanceState::Running;
    assert!(has_to_answer(&yes, &guest) && has_to_answer(&no, &guest));
    guest.status.state = InstanceState::Stopped;
    assert!(!has_to_answer(&yes, &guest));
    assert!(has_to_answer(&no, &guest));

    guest.status.node = None;
    assert!(!has_to_answer(&no, &guest), "the source has let go");
    let guest = instance();
    let mut live = no.clone();
    live.spec.mode = MigrationMode::Live;
    assert!(!has_to_answer(&live, &guest));
    let mut gone = no;
    gone.meta.deleted_at = Some(Timestamp(1));
    assert!(!has_to_answer(&gone, &guest));
}

/// A guest that is wanted stopped arrives stopped, and only by a cold move.
#[test]
fn a_stopped_guest_arrives_stopped() {
    let mut guest = instance();
    let m = cold(Some(ConditionStatus::True));
    guest.status.node = Some(m.spec.to_node.clone());
    guest.status.state = InstanceState::Stopped;
    guest.spec.desired_state = DesiredState::Running;
    assert!(!arrived(&m, &guest), "it is still to be started");
    guest.spec.desired_state = DesiredState::Stopped;
    assert!(arrived(&m, &guest));
    let said = migration_condition(&m, Some(&guest), 1);
    assert_eq!(said.status, ConditionStatus::True);
    assert!(said.message.contains("and stopped"), "{}", said.message);
    assert!(!arrived(&migration(ReceiverState::Holding), &guest));
}
