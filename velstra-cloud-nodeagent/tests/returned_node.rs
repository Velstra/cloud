//! A node that was away for so long that its guests may be another one's.
//!
//! Each test comes in with a guest running on the machine and a node object
//! that says how long ago the cell last heard from it. The question is always
//! the same: may this guest go on running, and may another one be started.

mod common;

use std::time::Duration;

use common::{scene::*, *};
use velstra_cloud_model::{
    access::Writer,
    ha::{self, OnNodeLoss},
    meta::{Condition, ConditionStatus, Timestamp, condition},
    migration::{MigrationMode, MigrationStatus},
    resources::{InstanceSpec, InstanceState},
};
use velstra_cloud_nodeagent::{
    Agent, Fault,
    clock::{Moment, pretend_time_of_day_is_ahead},
};

const ELSEWHERE: &str = "node-b";
const FENCE_AFTER_S: u32 = 60;

fn ago(seconds: u64) -> Timestamp {
    Timestamp(Timestamp::now().0 - seconds * 1000)
}

/// Write the node as the cell would have it: last heard from `seconds` ago.
async fn last_heard(cell: &Cell, seconds: u64) {
    let mut node = read_node(&cell.store, NODE).await;
    node.status.last_heartbeat = ago(seconds);
    nodes(&cell.store)
        .update(&node, &Writer::agent(NODE))
        .await
        .unwrap();
}

/// A cell whose node ran both guests until its agent went away, and was last
/// heard from `seconds` ago.
async fn away_for(seconds: u64) -> Cell {
    let cell = Cell::new().await;
    cell.add_second_guest().await;
    let mut node = read_node(&cell.store, NODE).await;
    node.spec.fence_after_s = FENCE_AFTER_S;
    node.meta.generation += 1;
    nodes(&cell.store)
        .update(&node, &Writer::controller("test"))
        .await
        .unwrap();
    let earlier = cell.agent();
    for _ in 0..3 {
        earlier.resync().await;
    }
    assert!(cell.vmm.is_running(GUEST) && cell.vmm.is_running(OTHER));
    last_heard(&cell, seconds).await;
    cell
}

async fn set_deadline(cell: &Cell, fence_after_s: u32) {
    let mut node = read_node(&cell.store, NODE).await;
    node.spec.fence_after_s = fence_after_s;
    node.meta.generation += 1;
    nodes(&cell.store)
        .update(&node, &Writer::controller("test"))
        .await
        .unwrap();
}

/// The guest is another node's from here on.
async fn give_away(cell: &Cell) {
    reassign_instance(&cell.store, GUEST, ELSEWHERE).await;
    let mut moved = read_instance(&cell.store, GUEST).await;
    moved.status.node = None;
    instances(&cell.store)
        .update(&moved, &Writer::agent(NODE))
        .await
        .unwrap();
}

async fn said(cell: &Cell) -> Option<Condition> {
    let node = read_node(&cell.store, NODE).await;
    condition(&node.status.conditions, ha::GUESTS_KNOWN).cloned()
}

fn is_in_doubt(said: &Option<Condition>) -> bool {
    said.as_ref()
        .is_some_and(|c| c.status == ConditionStatus::False && c.reason == ha::OWNERSHIP_UNKNOWN)
}

/// Let `seconds` pass for the doubt: an agent that is restarted goes on from
/// what is stored, and that is where the time can be moved.
async fn doubted_for(cell: &Cell, seconds: u64) -> Agent {
    let mut node = read_node(&cell.store, NODE).await;
    let doubt = node
        .status
        .conditions
        .iter_mut()
        .find(|c| c.kind == ha::GUESTS_KNOWN)
        .expect("the doubt is stored");
    doubt.last_transition = ago(seconds);
    nodes(&cell.store)
        .update(&node, &Writer::agent(NODE))
        .await
        .unwrap();
    cell.agent()
}

/// The gap this file is about. The heartbeat is accepted, and it used to be
/// enough: the guests ran on beside the copies that had been started elsewhere.
#[tokio::test]
async fn being_heard_again_is_not_enough_while_the_guests_cannot_be_read() {
    let cell = away_for(600).await;
    cell.flaky.stop_answering("instances");
    let agent = cell.agent();
    agent.resync().await;

    assert!(agent.quiet_for().as_secs() < 20);
    let doubt = said(&cell).await;
    assert!(is_in_doubt(&doubt), "{doubt:?}");
    let message = doubt.unwrap().message;
    assert!(
        message.contains(GUEST) && message.contains(OTHER),
        "{message}"
    );
    assert!(cell.vmm.is_running(GUEST), "stopped before the deadline");

    let agent = doubted_for(&cell, u64::from(FENCE_AFTER_S) + 1).await;
    agent.resync().await;
    assert!(!cell.vmm.is_running(GUEST) && !cell.vmm.is_running(OTHER));
}

/// The heartbeat hides the silence that came before it. An agent that is
/// restarted once more finds a node that was heard from a moment ago.
#[tokio::test]
async fn a_second_restart_does_not_forget_the_doubt_or_put_the_deadline_off() {
    let cell = away_for(600).await;
    cell.flaky.stop_answering("instances");
    cell.agent().resync().await;
    let since = said(&cell).await.unwrap().last_transition;

    for _ in 0..3 {
        cell.agent().resync().await;
        let doubt = said(&cell).await;
        assert!(is_in_doubt(&doubt), "{doubt:?}");
        assert_eq!(doubt.unwrap().last_transition, since);
    }
}

#[tokio::test]
async fn what_was_read_in_full_ends_the_doubt_and_the_guests_run_on() {
    let cell = away_for(600).await;
    let starts = cell.vmm.count(Fault::Start, GUEST);
    cell.flaky.stop_answering("migrations");
    let agent = cell.agent();
    agent.resync().await;
    assert!(is_in_doubt(&said(&cell).await));

    cell.flaky.answer_again();
    for _ in 0..3 {
        agent.resync().await;
    }
    assert_eq!(said(&cell).await.unwrap().status, ConditionStatus::True);
    assert!(cell.vmm.is_running(GUEST) && cell.vmm.is_running(OTHER));
    assert_eq!(cell.vmm.count(Fault::Start, GUEST), starts);
}

/// Nothing to doubt, nothing to say: a node that comes back and reads the cell
/// at once is an ordinary node.
#[tokio::test]
async fn a_node_that_reads_everything_at_once_says_nothing() {
    let cell = away_for(600).await;
    let agent = cell.agent();
    for _ in 0..3 {
        agent.resync().await;
    }
    assert_eq!(said(&cell).await, None);
    assert!(cell.vmm.is_running(GUEST));
}

/// Agents are restarted on every node of a cell that is upgraded, and that is
/// when an object is in a shape one side does not know.
#[tokio::test]
async fn an_agent_restarted_without_a_silence_has_nothing_to_doubt() {
    let cell = away_for(20).await;
    cell.garble("instances", GUEST).await;
    cell.flaky.stop_answering("migrations");
    let agent = cell.agent();
    for _ in 0..3 {
        agent.resync().await;
    }
    assert_eq!(said(&cell).await, None);
    assert!(cell.vmm.is_running(GUEST) && cell.vmm.is_running(OTHER));
}

/// The operator's confirmation is what lets the guests go, however short the
/// silence was and whatever this machine's clock says about it.
#[tokio::test]
async fn a_confirmed_fencing_is_a_reason_to_doubt_after_any_silence() {
    let cell = away_for(20).await;
    let mut node = read_node(&cell.store, NODE).await;
    let heartbeat = node.status.last_heartbeat.0.to_string();
    node.meta
        .labels
        .insert(ha::FENCED_HEARTBEAT_LABEL.into(), heartbeat);
    nodes(&cell.store)
        .update(&node, &Writer::controller("test"))
        .await
        .unwrap();
    cell.flaky.stop_answering("instances");
    cell.agent().resync().await;
    assert!(is_in_doubt(&said(&cell).await));
}

/// Only the guest nobody can read is in doubt, and only it is stopped.
#[tokio::test]
async fn one_unreadable_guest_keeps_only_itself_in_doubt() {
    let cell = away_for(600).await;
    cell.garble("instances", GUEST).await;
    cell.agent().resync().await;
    let message = said(&cell).await.unwrap().message;
    assert!(
        message.contains(GUEST) && !message.contains(OTHER),
        "{message}"
    );

    let agent = doubted_for(&cell, u64::from(FENCE_AFTER_S) + 1).await;
    for _ in 0..3 {
        agent.resync().await;
    }
    assert!(!cell.vmm.is_running(GUEST), "ran on past the deadline");
    assert!(cell.vmm.is_running(OTHER), "stopped over somebody else");
}

/// A migration says where a guest runs as much as the guest does.
#[tokio::test]
async fn an_unreadable_migration_keeps_the_guest_it_names_in_doubt() {
    let cell = away_for(600).await;
    let name = "projects/p1/migrations/m1";
    create_migration(
        &cell.store,
        name,
        GUEST,
        ELSEWHERE,
        NODE,
        MigrationMode::Live,
        MigrationStatus::default(),
    )
    .await;
    cell.spoil("migrations", name, serde_json::json!({"mode": "Teleport"}))
        .await;
    cell.agent().resync().await;
    let message = said(&cell).await.unwrap().message;
    assert!(
        message.contains(GUEST) && !message.contains(OTHER),
        "{message}"
    );
}

/// The machine was off, and the list is answered from a copy that still has the
/// guest as this node's. Starting it would be the second copy.
#[tokio::test]
async fn a_returning_node_starts_nothing_from_a_list_that_is_behind() {
    let cell = away_for(600).await;
    let starts = cell.vmm.count(Fault::Start, GUEST);
    cell.vmm.vanish(GUEST);
    cell.flaky.freeze("instances", GUEST).await;
    give_away(&cell).await;

    let agent = cell.agent();
    agent.resync().await;
    assert_eq!(cell.vmm.count(Fault::Start, GUEST), starts);
    assert!(is_in_doubt(&said(&cell).await));
    assert!(cell.vmm.is_running(OTHER));

    cell.flaky.catch_up();
    for _ in 0..3 {
        agent.resync().await;
    }
    assert_eq!(cell.vmm.count(Fault::Start, GUEST), starts);
    assert_eq!(said(&cell).await.unwrap().status, ConditionStatus::True);
}

/// The agent never stopped, only nobody heard it. Its guests are stopped by the
/// deadline then, and are started again once it has read that they are its own.
#[tokio::test]
async fn an_agent_that_was_cut_off_reads_before_it_starts_anything() {
    let cell = away_for(1).await;
    cell.may_be_recovered(GUEST).await;
    let agent = cell.agent();
    agent.resync().await;
    cell.flaky.cut();
    agent.pretend_last_report_was(Duration::from_secs(600));
    agent.resync().await;
    assert!(!cell.vmm.is_running(GUEST));

    // It reads everything all the while. Nobody hears it, so its guests can be
    // given away at any moment, and what it has read does not count.
    let starts = cell.vmm.count(Fault::Start, GUEST);
    agent.resync().await;
    assert_eq!(cell.vmm.count(Fault::Start, GUEST), starts);

    cell.flaky.restore();
    cell.flaky.stop_answering("migrations");
    agent.resync().await;
    assert!(is_in_doubt(&said(&cell).await));
    assert!(!cell.vmm.is_running(GUEST));

    cell.flaky.answer_again();
    for _ in 0..3 {
        agent.resync().await;
    }
    assert!(cell.vmm.is_running(GUEST));
}

/// What recovery writes, and then what the new node does.
async fn fenced_and_given_away(cell: &Cell, guest: &str, claimed: bool) {
    let mut given = read_instance(&cell.store, guest).await;
    given.spec.node = Some(ELSEWHERE.into());
    given.meta.generation += 1;
    given
        .meta
        .labels
        .insert(ha::FENCED_FROM_LABEL.into(), NODE.into());
    instances(&cell.store)
        .update(&given, &Writer::controller("test"))
        .await
        .unwrap();
    if claimed {
        let mut held = read_instance(&cell.store, guest).await;
        held.status.node = Some(ELSEWHERE.into());
        instances(&cell.store)
            .update(&held, &Writer::agent(ELSEWHERE))
            .await
            .unwrap();
    }
}

/// The whole of it: the fencing was confirmed and did not work. Recovery has
/// given the guest away, and the record still names this node as the holder; or
/// the other node has claimed it already, and this one is not shown it any more.
#[tokio::test]
async fn a_fenced_node_that_still_runs_a_guest_given_away_ends_it() {
    for claimed in [false, true] {
        for through_the_api in [false, true] {
            let what = format!("claimed: {claimed}, through the API: {through_the_api}");
            let cell = away_for(600).await;
            fenced_and_given_away(&cell, GUEST, claimed).await;
            let starts = cell.vmm.count(Fault::Start, GUEST);
            let agent = match through_the_api {
                true => api_shaped_agent(cell.flaky.clone(), NODE, &cell.vmm, &cell.datapath),
                false => cell.agent(),
            };
            for _ in 0..3 {
                agent.resync().await;
            }
            assert!(!cell.vmm.is_running(GUEST), "two copies; {what}");
            assert_eq!(cell.vmm.count(Fault::Start, GUEST), starts, "{what}");
            assert!(cell.vmm.is_running(OTHER), "{what}");
        }
    }
}

/// Ending it can fail, and then it is tried again for as long as it runs: also
/// when the guest has long been known to be another node's.
#[tokio::test]
async fn a_guest_given_away_is_ended_however_long_that_takes() {
    let cell = away_for(600).await;
    fenced_and_given_away(&cell, GUEST, true).await;
    let agent = api_shaped_agent(cell.flaky.clone(), NODE, &cell.vmm, &cell.datapath);
    cell.vmm.fail(Fault::Stop, GUEST, "it does not die");
    agent.resync().await;
    agent.pretend_doubts_are_over();
    agent.resync().await;
    assert!(cell.vmm.is_running(GUEST));

    cell.vmm.heal(Fault::Stop, GUEST);
    agent.resync().await;
    assert!(
        !cell.vmm.is_running(GUEST),
        "two copies, and nobody ends one"
    );
}

/// A migration that nobody can read may say anything about the guest, so nothing
/// is ended because of what the rest says. Once it can be read, the copy goes.
#[tokio::test]
async fn an_unreadable_migration_ends_no_guest() {
    for claimed in [false, true] {
        let cell = away_for(600).await;
        set_deadline(&cell, 0).await;
        moved_once(&cell).await;
        fenced_and_given_away(&cell, GUEST, claimed).await;
        let was = cell.garble("migrations", MOVED_ONCE).await;
        let agent = cell.agent();
        for _ in 0..3 {
            agent.resync().await;
        }
        assert!(cell.vmm.is_running(GUEST), "claimed: {claimed}");
        cell.overwrite("migrations", MOVED_ONCE, was).await;
        for _ in 0..3 {
            agent.resync().await;
        }
        assert!(
            !cell.vmm.is_running(GUEST),
            "two copies; claimed: {claimed}"
        );
        assert!(cell.vmm.is_running(OTHER), "claimed: {claimed}");
    }
}

/// It ended by itself, and nobody can read whether it was moved away. It is not
/// started, and it does not go on being called running.
#[tokio::test]
async fn a_guest_that_ended_and_may_not_be_started_says_why() {
    let cell = away_for(1).await;
    moved_once(&cell).await;
    let agent = cell.agent();
    for _ in 0..2 {
        agent.resync().await;
    }
    let was = cell.garble("migrations", MOVED_ONCE).await;
    let agent = cell.agent();
    agent.resync().await;
    let running = read_instance(&cell.store, GUEST).await;
    assert_eq!(running.status.state, InstanceState::Running);

    let starts = cell.vmm.count(Fault::Start, GUEST);
    cell.vmm.vanish(GUEST);
    for _ in 0..2 {
        agent.resync().await;
    }
    assert_eq!(cell.vmm.count(Fault::Start, GUEST), starts);
    let guest = read_instance(&cell.store, GUEST).await;
    assert_eq!(guest.status.state, InstanceState::Unknown);
    let ready = condition(&guest.status.conditions, "Ready").unwrap();
    assert_eq!(ready.status, ConditionStatus::False);
    assert!(ready.message.contains(MOVED_ONCE), "{}", ready.message);

    cell.overwrite("migrations", MOVED_ONCE, was).await;
    for _ in 0..3 {
        agent.resync().await;
    }
    assert!(cell.vmm.is_running(GUEST));
}

/// What is known of the guest from before says nothing: it may be this node's
/// again.
#[tokio::test]
async fn a_guest_is_not_ended_for_what_was_once_read_about_it() {
    let cell = away_for(600).await;
    fenced_and_given_away(&cell, GUEST, false).await;
    cell.vmm.fail(Fault::Stop, GUEST, "it does not die");
    let agent = cell.agent();
    agent.resync().await;
    assert!(cell.vmm.is_running(GUEST));

    cell.garble("instances", GUEST).await;
    cell.vmm.heal(Fault::Stop, GUEST);
    agent.resync().await;
    assert!(cell.vmm.is_running(GUEST));
}

const MOVED_ONCE: &str = "projects/p1/migrations/moved-once";

/// The guest came here by a migration that is long over.
async fn moved_once(cell: &Cell) {
    create_migration(
        &cell.store,
        MOVED_ONCE,
        GUEST,
        ELSEWHERE,
        NODE,
        MigrationMode::Live,
        MigrationStatus {
            node: Some(NODE.into()),
            completed_at: Some(ago(86_400)),
            ..Default::default()
        },
    )
    .await;
}

// ---- a second silence, and one read that fails ------------------------------

/// The operator confirms that the machine is off, at the heartbeat that is
/// stored now.
async fn confirm_fencing(cell: &Cell) {
    let mut node = read_node(&cell.store, NODE).await;
    let heartbeat = node.status.last_heartbeat.0.to_string();
    node.meta
        .labels
        .insert(ha::FENCED_HEARTBEAT_LABEL.into(), heartbeat);
    nodes(&cell.store)
        .update(&node, &Writer::controller("test"))
        .await
        .unwrap();
}

/// One guest cannot be read, so the node is in doubt about that one only. Then
/// it is away again, and loses another one.
#[tokio::test]
async fn a_second_silence_puts_every_guest_in_doubt_again() {
    for unreadable in [false, true] {
        let cell = away_for(600).await;
        cell.may_be_recovered(GUEST).await;
        if unreadable {
            cell.garble("instances", OTHER).await;
        }
        let agent = cell.agent();
        agent.resync().await;
        cell.flaky.cut();
        agent.pretend_last_report_was(Duration::from_secs(600));
        agent.resync().await;
        assert!(!cell.vmm.is_running(GUEST));

        let starts = cell.vmm.count(Fault::Start, GUEST);
        cell.flaky.freeze("instances", GUEST).await;
        give_away(&cell).await;
        last_heard(&cell, 600).await;
        cell.flaky.restore();
        for _ in 0..3 {
            agent.resync().await;
        }
        assert_eq!(
            cell.vmm.count(Fault::Start, GUEST),
            starts,
            "started beside its second copy (another guest unreadable: {unreadable})"
        );
        assert!(is_in_doubt(&said(&cell).await));
    }
}

/// The same with a new agent, which finds the old doubt on its disk: settled for
/// all but one, and from before it was away again.
#[tokio::test]
async fn an_old_doubt_does_not_hide_a_new_silence() {
    let cell = away_for(600).await;
    cell.garble("instances", OTHER).await;
    cell.agent_with_disk().resync().await;
    assert!(!said(&cell).await.unwrap().message.contains(GUEST));

    last_heard(&cell, 600).await;
    let starts = cell.vmm.count(Fault::Start, GUEST);
    cell.vmm.vanish(GUEST);
    cell.flaky.freeze("instances", GUEST).await;
    give_away(&cell).await;
    let agent = cell.agent_with_disk();
    for _ in 0..3 {
        agent.resync().await;
    }
    assert_eq!(cell.vmm.count(Fault::Start, GUEST), starts);
}

/// The same with a confirmation after a silence too short to be noticed.
#[tokio::test]
async fn a_second_confirmation_puts_every_guest_in_doubt_again() {
    let cell = away_for(600).await;
    cell.garble("instances", OTHER).await;
    let agent = cell.agent();
    agent.resync().await;
    assert!(!said(&cell).await.unwrap().message.contains(GUEST));

    last_heard(&cell, 20).await;
    confirm_fencing(&cell).await;
    let starts = cell.vmm.count(Fault::Start, GUEST);
    cell.vmm.vanish(GUEST);
    cell.flaky.freeze("instances", GUEST).await;
    give_away(&cell).await;
    for _ in 0..3 {
        agent.resync().await;
    }
    assert_eq!(cell.vmm.count(Fault::Start, GUEST), starts);
}

/// Everything but one guest was read, and then the node could not be heard for
/// a while longer. What was read before it was does not count.
#[tokio::test]
async fn what_was_read_before_the_heartbeat_does_not_count_after_it() {
    let cell = away_for(600).await;
    cell.garble("instances", OTHER).await;
    cell.flaky.cut();
    let agent = cell.agent();
    agent.resync().await;

    let starts = cell.vmm.count(Fault::Start, GUEST);
    cell.vmm.vanish(GUEST);
    cell.flaky.freeze("instances", GUEST).await;
    give_away(&cell).await;
    cell.flaky.restore();
    for _ in 0..3 {
        agent.resync().await;
    }
    assert_eq!(cell.vmm.count(Fault::Start, GUEST), starts);
}

/// The same within one pass: given away after it was read, and before the
/// heartbeat that ends the silence.
#[tokio::test]
async fn what_was_read_in_the_same_pass_before_the_heartbeat_does_not_count_either() {
    let cell = away_for(600).await;
    cell.garble("instances", OTHER).await;
    let mut moved = read_instance(&cell.store, GUEST).await;
    moved.spec.node = Some(ELSEWHERE.into());
    moved.status.node = None;
    cell.flaky
        .meanwhile("instances", GUEST, serde_json::to_vec(&moved).unwrap());
    let starts = cell.vmm.count(Fault::Start, GUEST);
    cell.vmm.vanish(GUEST);
    let agent = cell.agent();
    for _ in 0..3 {
        agent.resync().await;
    }
    assert_eq!(cell.vmm.count(Fault::Start, GUEST), starts);
}

#[tokio::test]
async fn one_failed_read_holds_up_one_guest() {
    let cell = away_for(600).await;
    cell.vmm.vanish(GUEST);
    cell.vmm.vanish(OTHER);
    let starts = |guest| cell.vmm.count(Fault::Start, guest);
    let before = (starts(GUEST), starts(OTHER));
    cell.flaky.refuse(GUEST);
    let agent = cell.agent();
    for _ in 0..3 {
        agent.resync().await;
    }
    assert!(cell.vmm.is_running(OTHER), "held up by somebody else");
    assert_eq!(starts(GUEST), before.0, "started though nobody said whose");

    cell.flaky.refuse_nothing();
    for _ in 0..3 {
        agent.resync().await;
    }
    assert!(cell.vmm.is_running(GUEST));
    assert_eq!(starts(OTHER), before.1 + 1);
}

/// A guest that is only missing from the lists, and does not answer by name.
/// It is not one without an owner.
#[tokio::test]
async fn a_guest_nobody_can_speak_for_goes_on_running() {
    let cell = away_for(600).await;
    cell.flaky.lag_behind_on(GUEST);
    cell.flaky.refuse(GUEST);
    let agent = cell.agent();
    for _ in 0..3 {
        agent.resync().await;
    }
    assert!(cell.vmm.is_running(GUEST) && cell.vmm.is_running(OTHER));
    assert!(said(&cell).await.unwrap().message.contains(GUEST));
}

// ---- which guests are stopped, and by which clock ---------------------------

/// Not heard and restarted: the cell counts from the last heartbeat, and so
/// does the node.
#[tokio::test]
async fn a_restart_does_not_put_the_deadline_off() {
    let cell = away_for(50).await;
    cell.flaky.cut();
    let agent = cell.agent();
    agent.resync().await;
    let age = agent.quiet_for().as_secs();
    assert!((50..60).contains(&age), "{age}");
    assert!(cell.vmm.is_running(GUEST));

    last_heard(&cell, 95).await;
    cell.agent().resync().await;
    assert!(!cell.vmm.is_running(GUEST), "a crash loop never fences");
}

/// The agent was away for a little longer than the deadline, as in an upgrade,
/// and the first thing it writes is refused. That is one write, and nobody may
/// have started anything elsewhere yet. It ends when somebody may.
#[tokio::test]
async fn one_refused_write_after_a_late_restart_stops_nothing() {
    let cell = away_for(1).await;
    cell.may_be_recovered(GUEST).await;
    cell.agent_with_disk().resync().await;
    cell.agent_with_disk().resync().await;
    last_heard(&cell, 70).await;
    cell.flaky.cut();
    let agent = cell.agent_with_disk();
    agent.resync().await;
    assert!(cell.vmm.is_running(GUEST), "stopped over one write");
    let starts = cell.vmm.count(Fault::Start, GUEST);
    cell.flaky.restore();
    for _ in 0..3 {
        agent.resync().await;
    }
    assert!(cell.vmm.is_running(GUEST));
    assert_eq!(cell.vmm.count(Fault::Start, GUEST), starts);

    cell.flaky.cut();
    last_heard(&cell, 91).await;
    cell.agent_with_disk().resync().await;
    assert!(!cell.vmm.is_running(GUEST), "somebody may act any moment");
}

/// Nobody hears the node. A guest that nobody would start on another one stays,
/// whether the agent ran all the time or was restarted into it.
#[tokio::test]
async fn an_outage_stops_only_what_can_run_elsewhere() {
    for restarted in [false, true] {
        let cell = away_for(1).await;
        cell.may_be_recovered(GUEST).await;
        let mut agent = cell.agent_with_disk();
        for _ in 0..2 {
            agent.resync().await;
        }
        cell.flaky.cut();
        if restarted {
            drop(agent);
            last_heard(&cell, 600).await;
            agent = cell.agent_with_disk();
        } else {
            agent.pretend_last_report_was(Duration::from_secs(600));
        }
        for _ in 0..3 {
            agent.resync().await;
        }
        assert!(!cell.vmm.is_running(GUEST), "restarted: {restarted}");
        assert!(cell.vmm.is_running(OTHER), "restarted: {restarted}");

        cell.flaky.restore();
        for _ in 0..3 {
            agent.resync().await;
        }
        assert!(cell.vmm.is_running(GUEST) && cell.vmm.is_running(OTHER));
    }
}

/// Ending a hypervisor that hangs takes a minute and a half. Recovery waits for
/// one minute longer than the deadline, however many guests there are.
#[tokio::test]
async fn guests_are_stopped_all_at_once() {
    let cell = away_for(1).await;
    let agent = cell.agent();
    agent.resync().await;
    cell.may_be_recovered(GUEST).await;
    cell.may_be_recovered(OTHER).await;
    agent.resync().await;
    cell.flaky.cut();
    agent.pretend_last_report_was(Duration::from_secs(600));
    let hangs = Duration::from_secs(1);
    cell.vmm.ending_takes(hangs);
    let began = std::time::Instant::now();
    agent.resync().await;
    assert!(!cell.vmm.is_running(GUEST) && !cell.vmm.is_running(OTHER));
    let took = began.elapsed();
    assert!(took >= hangs && took < hangs * 2, "{took:?}");
}

/// What the node has said is what it does, and not what it read last.
#[tokio::test]
async fn a_guest_is_left_alone_only_once_the_cell_knows_that() {
    let policy = |policy| move |spec: &mut InstanceSpec| spec.on_node_loss = policy;
    for told in [false, true] {
        let cell = away_for(1).await;
        cell.may_be_recovered(GUEST).await;
        let agent = cell.agent_with_disk();
        for _ in 0..2 {
            agent.resync().await;
        }
        let said = || async { read_instance(&cell.store, GUEST).await.status.on_node_loss };
        assert_eq!(said().await, Some(OnNodeLoss::Restart));

        edit_instance(&cell.store, GUEST, policy(OnNodeLoss::Leave)).await;
        agent.resync().await;
        assert_eq!(said().await, Some(OnNodeLoss::Leave));
        if told {
            agent.resync().await;
        }
        cell.flaky.cut();
        agent.pretend_last_report_was(Duration::from_secs(600));
        agent.resync().await;
        // It has written that, and does not know yet whether it was taken.
        assert_eq!(cell.vmm.is_running(GUEST), told);
    }
}

/// It has told the cell that it stops the guest, and then reads the guest as it
/// was before.
#[tokio::test]
async fn an_old_list_does_not_take_back_what_the_cell_was_told() {
    let cell = away_for(1).await;
    let agent = cell.agent_with_disk();
    for _ in 0..2 {
        agent.resync().await;
    }
    let key = velstra_cloud_store::key_for(CELL, "instances", GUEST);
    let earlier = cell.store.get(&key).await.unwrap().unwrap();
    cell.may_be_recovered(GUEST).await;
    agent.resync().await;
    let told = read_instance(&cell.store, GUEST).await.status.on_node_loss;
    assert_eq!(told, Some(OnNodeLoss::Restart));

    cell.flaky.list_as(earlier);
    agent.resync().await;
    cell.flaky.cut();
    agent.pretend_last_report_was(Duration::from_secs(600));
    agent.resync().await;
    assert!(!cell.vmm.is_running(GUEST), "may run twice, and runs on");
}

/// The spec of a migration can be changed by an older API after it was taken up.
/// Which guest it moves is what it was then.
#[tokio::test]
async fn a_guest_being_moved_is_remembered_whatever_the_migration_says_later() {
    let cell = away_for(1).await;
    let name = "projects/p1/migrations/m1";
    create_migration(
        &cell.store,
        name,
        GUEST,
        NODE,
        ELSEWHERE,
        MigrationMode::Live,
        MigrationStatus::default(),
    )
    .await;
    let store = migrations(&cell.store);
    let mut taken = store.get(name).await.unwrap().unwrap();
    taken.status.node = Some(ELSEWHERE.into());
    taken.status.taken_up = Some(taken.as_taken_up());
    store
        .update(&taken, &Writer::agent(ELSEWHERE))
        .await
        .unwrap();
    let mut edited = store.get(name).await.unwrap().unwrap();
    edited.spec.instance = OTHER.into();
    edited.meta.generation += 1;
    store
        .update(&edited, &Writer::controller("an older api"))
        .await
        .unwrap();
    overdue(&cell).await;
    assert!(!cell.vmm.is_running(GUEST), "may have arrived, and runs on");
    assert!(cell.vmm.is_running(OTHER));
}

/// The time of day is put forward or back by an hour, as by the first answer of
/// a time server. A deadline counted by it would be over at once, or an hour late.
/// In the second round the agent is started again just after that.
#[tokio::test]
async fn a_clock_that_is_put_right_moves_no_deadline() {
    for ahead_ms in [3_600_000, -3_600_000] {
        for is_restarted in [false, true] {
            let cell = away_for(1).await;
            cell.may_be_recovered(GUEST).await;
            let mut agent = cell.agent_with_disk();
            for _ in 0..2 {
                agent.resync().await;
            }
            cell.flaky.cut();
            pretend_time_of_day_is_ahead(ahead_ms);
            if is_restarted {
                agent = cell.agent_with_disk();
            }
            agent.pretend_time_passed(Duration::from_secs(50));
            agent.resync().await;
            assert!(cell.vmm.is_running(GUEST), "{ahead_ms} {is_restarted}");

            agent.pretend_time_passed(Duration::from_secs(45));
            agent.resync().await;
            assert!(!cell.vmm.is_running(GUEST), "{ahead_ms} {is_restarted}");
            pretend_time_of_day_is_ahead(0);
        }
    }
}

/// And a node that is heard goes on being heard, and has no doubt about its
/// guests: it knows that it was not away.
#[tokio::test]
async fn a_node_that_is_heard_does_not_notice_that_its_clock_is_put_right() {
    for ahead_ms in [3_600_000, -3_600_000] {
        let cell = away_for(1).await;
        cell.may_be_recovered(GUEST).await;
        cell.agent_with_disk().resync().await;
        pretend_time_of_day_is_ahead(ahead_ms);
        // Started again, it finds a heartbeat that is an hour old, or from the
        // future.
        cell.flaky.stop_answering("instances");
        let agent = cell.agent_with_disk();
        for _ in 0..2 {
            agent.resync().await;
            agent.pretend_time_passed(Duration::from_secs(20));
        }
        assert!(cell.vmm.is_running(GUEST), "{ahead_ms}");
        assert!(!is_in_doubt(&said(&cell).await), "{ahead_ms}");
        assert!(agent.quiet_for() < Duration::from_secs(30), "{ahead_ms}");
        pretend_time_of_day_is_ahead(0);
    }
}

/// The state directory was copied from another machine, and with it what that
/// one knew about its guests.
#[tokio::test]
async fn what_another_node_remembered_is_not_believed() {
    let cell = away_for(1).await;
    cell.agent_with_disk().resync().await;
    let file = cell.disk.path().join("guests.json");
    let mut record: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    assert_eq!(record["node"], NODE);
    record["node"] = serde_json::json!(ELSEWHERE);
    std::fs::write(&file, record.to_string()).unwrap();

    cell.flaky.cut();
    last_heard(&cell, 600).await;
    cell.agent_with_disk().resync().await;
    assert!(
        !cell.vmm.is_running(GUEST) && !cell.vmm.is_running(OTHER),
        "one nothing is known about may run elsewhere"
    );
}

/// Everything fails, the node's own object included, and the agent is new. What
/// it needs is on its disk.
#[tokio::test]
async fn a_node_that_can_read_nothing_at_all_still_stops_its_guests() {
    let cell = away_for(1).await;
    for guest in [GUEST, OTHER] {
        cell.may_be_recovered(guest).await;
    }
    let agent = cell.agent_with_disk();
    agent.resync().await;
    for kind in ["nodes", "instances", "migrations", "ports"] {
        cell.flaky.stop_answering(kind);
    }
    cell.agent_with_disk().resync().await;
    assert!(cell.vmm.is_running(GUEST), "stopped for being restarted");

    let file = cell.disk.path().join("guests.json");
    let mut record: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    let heard: Moment = serde_json::from_value(record["heard_at"].take()).unwrap();
    record["heard_at"] = serde_json::json!(heard.earlier_by(91_000));
    std::fs::write(&file, record.to_string()).unwrap();
    let agent = cell.agent_with_disk();
    let starts = cell.vmm.count(Fault::Start, GUEST);
    for _ in 0..3 {
        agent.resync().await;
    }
    assert!(!cell.vmm.is_running(GUEST) && !cell.vmm.is_running(OTHER));
    assert_eq!(cell.vmm.count(Fault::Start, GUEST), starts);

    cell.flaky.answer_again();
    for _ in 0..3 {
        agent.resync().await;
    }
    assert!(cell.vmm.is_running(GUEST) && cell.vmm.is_running(OTHER));
}

/// Without its disk it knows neither deadline nor heartbeat. It starts nothing.
#[tokio::test]
async fn a_node_that_knows_nothing_starts_nothing() {
    let cell = away_for(600).await;
    cell.vmm.vanish(GUEST);
    let starts = cell.vmm.count(Fault::Start, GUEST);
    for kind in ["nodes", "instances", "migrations", "ports"] {
        cell.flaky.stop_answering(kind);
    }
    let agent = cell.agent();
    for _ in 0..3 {
        agent.resync().await;
    }
    assert_eq!(cell.vmm.count(Fault::Start, GUEST), starts);
}

/// In doubt for longer than the deadline, with a node that knew its guests.
async fn overdue(cell: &Cell) -> Agent {
    let agent = cell.agent_with_disk();
    for _ in 0..2 {
        agent.resync().await;
    }
    drop(agent);
    last_heard(cell, 600).await;
    cell.flaky.stop_answering("instances");
    let agent = cell.agent_with_disk();
    agent.resync().await;
    assert!(cell.vmm.is_running(GUEST) && cell.vmm.is_running(OTHER));
    agent.pretend_doubted_for(Duration::from_secs(u64::from(FENCE_AFTER_S) + 1));
    agent.resync().await;
    agent.resync().await;
    agent
}

/// A guest recovery leaves alone has no second copy, however long nobody can
/// read it.
#[tokio::test]
async fn only_a_guest_that_can_run_elsewhere_is_stopped() {
    let cell = away_for(1).await;
    cell.may_be_recovered(GUEST).await;
    let agent = overdue(&cell).await;
    assert!(!cell.vmm.is_running(GUEST), "may run twice, and runs on");
    assert!(cell.vmm.is_running(OTHER), "stopped for nothing");
    let message = said(&cell).await.unwrap().message;
    assert!(
        message.contains(&format!("may run twice: {OTHER}"))
            && message.contains(&format!("stopped because of it: {GUEST}")),
        "{message}"
    );

    cell.flaky.answer_again();
    for _ in 0..3 {
        agent.resync().await;
    }
    assert!(
        cell.vmm.is_running(GUEST),
        "it is still this node's and stays down"
    );
    assert_eq!(said(&cell).await.unwrap().status, ConditionStatus::True);
}

/// A guest that was being moved may have arrived, whatever recovery may do.
#[tokio::test]
async fn a_guest_that_was_being_moved_can_run_elsewhere() {
    let cell = away_for(1).await;
    create_migration(
        &cell.store,
        "projects/p1/migrations/m1",
        GUEST,
        NODE,
        ELSEWHERE,
        MigrationMode::Live,
        MigrationStatus::default(),
    )
    .await;
    overdue(&cell).await;
    assert!(!cell.vmm.is_running(GUEST));
    assert!(cell.vmm.is_running(OTHER));
}

#[tokio::test]
async fn without_a_deadline_nothing_is_stopped() {
    let cell = away_for(1).await;
    cell.may_be_recovered(GUEST).await;
    let mut node = read_node(&cell.store, NODE).await;
    node.spec.fence_after_s = 0;
    node.meta.generation += 1;
    nodes(&cell.store)
        .update(&node, &Writer::controller("test"))
        .await
        .unwrap();
    overdue(&cell).await;
    assert!(cell.vmm.is_running(GUEST) && cell.vmm.is_running(OTHER));
    assert!(is_in_doubt(&said(&cell).await));
}

/// The migration cannot be read and the guest can. So the reason is on the
/// guest.
#[tokio::test]
async fn a_guest_that_was_stopped_says_why() {
    let cell = away_for(1).await;
    let agent = cell.agent_with_disk();
    agent.resync().await;
    let name = "projects/p1/migrations/m1";
    create_migration(
        &cell.store,
        name,
        GUEST,
        ELSEWHERE,
        NODE,
        MigrationMode::Live,
        MigrationStatus::default(),
    )
    .await;
    agent.resync().await;
    cell.spoil("migrations", name, serde_json::json!({"mode": "Teleport"}))
        .await;
    drop(agent);
    last_heard(&cell, 600).await;
    let agent = cell.agent_with_disk();
    agent.resync().await;
    agent.pretend_doubted_for(Duration::from_secs(u64::from(FENCE_AFTER_S) + 1));
    for _ in 0..2 {
        agent.resync().await;
    }
    assert!(!cell.vmm.is_running(GUEST) && cell.vmm.is_running(OTHER));
    let guest = read_instance(&cell.store, GUEST).await;
    assert_eq!(
        guest.status.state,
        velstra_cloud_model::resources::InstanceState::Stopped
    );
    let why = common::condition(&guest.status.conditions, "HostActions");
    assert_eq!(why.reason, ha::OWNERSHIP_UNKNOWN, "{why:?}");
}

/// The node is in doubt about one guest, for days. Its agent is replaced, and
/// nothing can be read in that moment. The others were settled long ago.
#[tokio::test]
async fn a_restart_in_an_old_doubt_does_not_touch_the_others() {
    let cell = away_for(1).await;
    cell.may_be_recovered(OTHER).await;
    let agent = cell.agent_with_disk();
    agent.resync().await;
    drop(agent);
    last_heard(&cell, 600).await;
    cell.garble("instances", GUEST).await;
    let agent = cell.agent_with_disk();
    agent.resync().await;
    agent.pretend_doubted_for(Duration::from_secs(86_400));
    agent.resync().await;
    drop(agent);

    cell.flaky.stop_answering("instances");
    cell.agent_with_disk().resync().await;
    assert!(cell.vmm.is_running(OTHER), "stopped by a restart");
}

// ---- any order of events ----------------------------------------------------

/// The same numbers every time.
struct Dice(u64);

impl Dice {
    fn below(&mut self, n: u64) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (self.0 >> 33) % n
    }

    fn guest(&mut self) -> &'static str {
        [GUEST, OTHER][self.below(2) as usize]
    }
}

/// What one walk knows about the world, which the node has to find out.
struct Walk {
    cell: Cell,
    agent: Agent,
    /// Guests given to another node, and how often they had been started here.
    gone: std::collections::BTreeMap<&'static str, usize>,
    /// Guests in a shape nobody can read, and what they were.
    garbled: std::collections::BTreeMap<&'static str, Vec<u8>>,
    /// The same for the one migration there is.
    garbled_migration: Option<Vec<u8>>,
    /// Whether the node has been unheard since the last time it was away.
    cut: bool,
    said: Vec<String>,
}

impl Walk {
    async fn new() -> Self {
        let cell = away_for(1).await;
        cell.may_be_recovered(GUEST).await;
        cell.may_be_recovered(OTHER).await;
        moved_once(&cell).await;
        let agent = cell.agent_with_disk();
        agent.resync().await;
        Self {
            cell,
            agent,
            gone: Default::default(),
            garbled: Default::default(),
            garbled_migration: None,
            cut: false,
            said: Vec::new(),
        }
    }

    /// Recovery, or an operator: only after a confirmed fencing, and only what
    /// can be read.
    async fn give_away(&mut self, guest: &'static str, claimed: bool) {
        if !self.cut
            || self.gone.contains_key(guest)
            || self.garbled.contains_key(guest)
            || self.garbled_migration.is_some()
        {
            return;
        }
        self.said
            .push(format!("{guest} is given away, claimed: {claimed}"));
        confirm_fencing(&self.cell).await;
        let starts = self.cell.vmm.count(Fault::Start, guest);
        fenced_and_given_away(&self.cell, guest, claimed).await;
        self.gone.insert(guest, starts);
    }

    async fn step(&mut self, dice: &mut Dice) {
        let guest = dice.guest();
        let what = dice.below(16);
        self.said.push(format!("{what} {guest}"));
        match what {
            // Nobody hears it, for long or for a moment.
            0 | 1 => {
                self.cell.flaky.cut();
                self.cut = true;
                let seconds = if what == 0 { 600 } else { 20 };
                last_heard(&self.cell, seconds).await;
                self.agent
                    .pretend_last_report_was(Duration::from_secs(seconds));
            }
            2 | 3 => self.give_away(guest, what == 2).await,
            4 => {
                self.cell.flaky.restore();
                self.cut = false;
            }
            5 => {
                if !self.garbled.contains_key(guest) {
                    let was = self.cell.garble("instances", guest).await;
                    self.garbled.insert(guest, was);
                }
            }
            6 => {
                if let Some(was) = self.garbled.remove(guest) {
                    self.cell.overwrite("instances", guest, was).await;
                }
            }
            7 => self.cell.flaky.refuse(guest),
            8 => self.cell.flaky.refuse_nothing(),
            9 => self
                .cell
                .flaky
                .stop_answering(["nodes", "instances", "migrations"][dice.below(3) as usize]),
            10 => self.cell.flaky.answer_again(),
            11 => self.cell.flaky.freeze("instances", guest).await,
            12 => self.cell.flaky.catch_up(),
            13 => {
                if self.garbled_migration.is_none() {
                    let was = self.cell.garble("migrations", MOVED_ONCE).await;
                    self.garbled_migration = Some(was);
                }
            }
            14 => self.mend_the_migration().await,
            // The agent is replaced, or the whole machine was off.
            _ => {
                if dice.below(2) == 0 {
                    self.said.push("the machine was off".into());
                    self.cell.vmm.vanish(GUEST);
                    self.cell.vmm.vanish(OTHER);
                }
                self.agent = self.cell.agent_with_disk();
            }
        }
        // Not after every event: several can happen between two passes.
        if dice.below(3) > 0 {
            self.agent.resync().await;
            self.said.push("pass".into());
        }
        self.check();
    }

    async fn mend_the_migration(&mut self) {
        if let Some(was) = self.garbled_migration.take() {
            self.cell.overwrite("migrations", MOVED_ONCE, was).await;
        }
    }

    fn check(&self) {
        for (guest, starts) in &self.gone {
            assert_eq!(
                self.cell.vmm.count(Fault::Start, guest),
                *starts,
                "{guest} was started beside its second copy\n{}",
                self.said.join("\n")
            );
        }
    }

    async fn everything_is_well_again(&mut self) {
        self.cell.flaky.restore();
        self.cell.flaky.answer_again();
        self.cell.flaky.refuse_nothing();
        self.cell.flaky.catch_up();
        for (guest, was) in std::mem::take(&mut self.garbled) {
            self.cell.overwrite("instances", guest, was).await;
        }
        self.mend_the_migration().await;
        self.said.push("everything can be read again".into());
        for _ in 0..5 {
            self.agent.resync().await;
        }
        self.check();
        for guest in self.gone.keys() {
            assert!(
                !self.cell.vmm.is_running(guest),
                "{guest} was given away and still runs here\n{}",
                self.said.join("\n")
            );
        }
        for guest in [GUEST, OTHER] {
            if !self.gone.contains_key(guest) {
                assert!(
                    self.cell.vmm.is_running(guest),
                    "{guest} is still this node's and does not run\n{}",
                    self.said.join("\n")
                );
            }
        }
        let said = said(&self.cell).await;
        assert!(!is_in_doubt(&said), "{said:?}\n{}", self.said.join("\n"));
    }
}

async fn walk(seed: u64) -> usize {
    let mut dice = Dice(seed);
    let mut walk = Walk::new().await;
    walk.said.push(format!("walk {seed}"));
    for _ in 0..30 {
        walk.step(&mut dice).await;
    }
    walk.everything_is_well_again().await;
    walk.gone.len()
}

/// Whatever happens and in whichever order: a guest that was given away is never
/// started here and is ended once it can be read, and one that was not runs again.
#[tokio::test(flavor = "multi_thread")]
async fn no_order_of_events_starts_a_guest_that_was_given_away() {
    let mut walks = tokio::task::JoinSet::new();
    for seed in 0..WALKS {
        walks.spawn(walk(seed));
    }
    let mut given_away = 0;
    while let Some(gone) = walks.join_next().await {
        given_away += gone.unwrap();
    }
    assert!(
        given_away > WALKS as usize / 4,
        "only {given_away} were given away"
    );
}

const WALKS: u64 = 400;
