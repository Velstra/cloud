//! A guest recovery is certain to refuse goes on running when nobody hears its node.
//!
//! The node decides that alone, from what it was told while it was heard. So what it does
//! is held here against what recovery does with the same cell: the agent and the
//! controller are the real ones, and nothing in here knows the rule but [`Case::is_left`].

mod common;

use std::time::Duration;

use common::{scene::*, *};
use velstra_cloud_controller::{Reconciler, recovery::RecoveryController};
use velstra_cloud_model::{
    access::Writer,
    ha::{FENCED_HEARTBEAT_LABEL, RECOVERY_MARGIN_S},
    meta::{Condition, ConditionStatus, Timestamp},
    migration::{MigrationMode, MigrationStatus},
    root_disk::ROOT_DISK,
};
use velstra_cloud_nodeagent::Agent;

const ELSEWHERE: &str = "node-b";
const FENCE_AFTER_S: u32 = 60;
const MOVE: &str = "projects/p1/migrations/m1";
/// A guest that is being moved, and so ends at every deadline.
const MOVING: &str = "projects/p1/instances/moving";
const MOVING_PORT: &str = "projects/p1/ports/moving";
const VOLUME: &str = "projects/p1/volumes/root";

/// What the node has said of the directory of its guests, and how much of it has arrived.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Shares {
    Never,
    NotAnyMore,
    /// It was started so, and has not been heard since.
    NotAnyMoreUnheard,
    /// The cell has taken it, and the node has not heard that.
    NotAnyMoreUnanswered,
    SinceThen,
    SinceThenUnheard,
    SinceThenUnanswered,
    /// It was started with it, and without it again, and was not heard in between.
    ForAMomentUnheard,
    /// The same, and the cell has taken it.
    ForAMomentUnanswered,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Disk {
    Made,
    /// The cell knows that it was made, and the node has last read that nobody said so.
    MadeUnread,
    NotMade,
    LeftThere,
    NotSaid,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Move {
    Never,
    Ended,
    Open,
    Unreadable,
    /// It is asked for when the node is not heard any more.
    AfterTheCut,
}

#[derive(Clone, Copy, Debug)]
struct Case {
    shares: Shares,
    disk: Disk,
    moves: Move,
    boots_from_a_volume_since: bool,
    /// The agent is started again when the deadline is over, and can read nothing.
    is_restarted: bool,
}

impl Case {
    fn all() -> Vec<Case> {
        use Shares::*;
        let shares = [
            Never,
            NotAnyMore,
            NotAnyMoreUnheard,
            NotAnyMoreUnanswered,
            SinceThen,
            SinceThenUnheard,
            SinceThenUnanswered,
            ForAMomentUnheard,
            ForAMomentUnanswered,
        ];
        let disks = [
            Disk::Made,
            Disk::MadeUnread,
            Disk::NotMade,
            Disk::LeftThere,
            Disk::NotSaid,
        ];
        let moves = [
            Move::Never,
            Move::Ended,
            Move::Open,
            Move::Unreadable,
            Move::AfterTheCut,
        ];
        let mut all = Vec::new();
        for shares in shares {
            for disk in disks {
                for moves in moves {
                    for both in 0..4 {
                        all.push(Case {
                            shares,
                            disk,
                            moves,
                            boots_from_a_volume_since: both & 1 > 0,
                            is_restarted: both & 2 > 0,
                        });
                    }
                }
            }
        }
        all
    }

    fn is_left(&self) -> bool {
        // A node that can still read sees the move, and ends the guest for it.
        let knows_of_no_move = match self.moves {
            Move::Never | Move::Ended => true,
            Move::AfterTheCut => self.is_restarted,
            Move::Open | Move::Unreadable => false,
        };
        [Shares::Never, Shares::NotAnyMore].contains(&self.shares)
            && self.disk == Disk::Made
            && knows_of_no_move
    }

    async fn play(self) -> Outcome {
        let cell = a_node_with_guests().await;
        let shared_before = ![
            Shares::Never,
            Shares::SinceThen,
            Shares::SinceThenUnheard,
            Shares::SinceThenUnanswered,
            Shares::ForAMomentUnheard,
            Shares::ForAMomentUnanswered,
        ]
        .contains(&self.shares);
        let mut agent = heard(&cell, shared_before).await;
        if self.moves != Move::AfterTheCut {
            self.move_it(&cell).await;
        }
        self.say_of_the_disk(&cell).await;
        match self.shares {
            Shares::NotAnyMore => agent = restarted(agent, &cell, false),
            Shares::SinceThen => agent = restarted(agent, &cell, true),
            _ => {}
        }
        for _ in 0..3 {
            agent.resync().await;
        }
        // The agent has looked at the disk itself by now.
        self.say_of_the_disk(&cell).await;
        cell.flaky.cut();
        assert!(all_run(&cell), "before the restart: {self:?}");
        agent = self.start_again_unheard(agent, &cell).await;
        if self.moves == Move::AfterTheCut {
            self.move_it(&cell).await;
        }
        if self.boots_from_a_volume_since {
            edit_instance(&cell.store, GUEST, |spec| spec.boot_volume = VOLUME.into()).await;
        }
        assert!(all_run(&cell), "before the deadline: {self:?}");
        self.let_the_deadline_pass(agent, &cell).await;
        assert!(!cell.vmm.is_running(MOVING), "no deadline: {self:?}");
        let is_left = cell.vmm.is_running(GUEST);
        let is_recovered = is_recovered(&cell, GUEST).await;
        if is_left {
            // Nothing but the disk that only this node has keeps it from that.
            the_cell_takes(&cell, true).await;
            assert!(self::is_recovered(&cell, GUEST).await, "{self:?}");
        }
        Outcome {
            is_left,
            is_recovered,
        }
    }

    async fn move_it(&self, cell: &Cell) {
        let (from, to, status) = match self.moves {
            Move::Never => return,
            Move::Ended => {
                let ended = MigrationStatus {
                    node: Some(NODE.into()),
                    completed_at: Some(Timestamp(Timestamp::now().0 - 86_400_000)),
                    ..Default::default()
                };
                (ELSEWHERE, NODE, ended)
            }
            Move::Open | Move::Unreadable | Move::AfterTheCut => {
                (NODE, ELSEWHERE, MigrationStatus::default())
            }
        };
        let mode = MigrationMode::Live;
        create_migration(&cell.store, MOVE, GUEST, from, to, mode, status).await;
        if self.moves == Move::Unreadable {
            cell.garble("migrations", MOVE).await;
        }
    }

    /// Put in the cell what is said there of the disk, and for the node what it reads.
    async fn say_of_the_disk(&self, cell: &Cell) {
        let said = match self.disk {
            Disk::Made => return,
            Disk::MadeUnread | Disk::NotSaid => None,
            Disk::NotMade => Some("NotMade"),
            Disk::LeftThere => Some("LeftThere"),
        };
        let mut guest = read_instance(&cell.store, GUEST).await;
        let conditions = &mut guest.status.conditions;
        let was = conditions.clone();
        conditions.retain(|c| c.kind != ROOT_DISK);
        conditions.extend(
            said.map(|why| Condition::new(ROOT_DISK, ConditionStatus::Unknown, why, "", 1)),
        );
        let agent = Writer::agent(NODE);
        instances(&cell.store).update(&guest, &agent).await.unwrap();
        cell.flaky.freeze("instances", GUEST).await;
        if self.disk == Disk::MadeUnread {
            let mut guest = read_instance(&cell.store, GUEST).await;
            guest.status.conditions = was;
            instances(&cell.store).update(&guest, &agent).await.unwrap();
        }
    }

    async fn start_again_unheard(&self, agent: Agent, cell: &Cell) -> Agent {
        // How it is started, and what of it the cell takes although the node hears nothing.
        let (shares, taken): (&[bool], Option<bool>) = match self.shares {
            Shares::NotAnyMoreUnheard => (&[false], None),
            Shares::NotAnyMoreUnanswered => (&[false], Some(false)),
            Shares::SinceThenUnheard => (&[true], None),
            Shares::SinceThenUnanswered => (&[true], Some(true)),
            Shares::ForAMomentUnheard => (&[true, false], None),
            Shares::ForAMomentUnanswered => (&[true, false], Some(true)),
            Shares::Never | Shares::NotAnyMore | Shares::SinceThen => return agent,
        };
        let mut agent = agent;
        for is_shared in shares {
            agent = restarted(agent, cell, *is_shared);
            agent.resync().await;
            if taken == Some(*is_shared) {
                the_cell_takes(cell, *is_shared).await;
            }
        }
        agent
    }

    async fn let_the_deadline_pass(&self, agent: Agent, cell: &Cell) {
        let long = Duration::from_secs(600);
        if !self.is_restarted {
            agent.pretend_last_report_was(long);
            agent.resync().await;
            agent.resync().await;
            return;
        }
        let is_shared = match self.shares {
            Shares::SinceThen | Shares::SinceThenUnheard | Shares::SinceThenUnanswered => true,
            Shares::Never
            | Shares::NotAnyMore
            | Shares::NotAnyMoreUnheard
            | Shares::NotAnyMoreUnanswered
            | Shares::ForAMomentUnheard
            | Shares::ForAMomentUnanswered => false,
        };
        for kind in ["nodes", "instances", "migrations"] {
            cell.flaky.stop_answering(kind);
        }
        let agent = restarted(agent, cell, is_shared);
        agent.resync().await;
        assert!(all_run(cell), "before the deadline: {self:?}");
        agent.pretend_time_passed(long);
        agent.resync().await;
        agent.resync().await;
    }
}

struct Outcome {
    is_left: bool,
    is_recovered: bool,
}

fn all_run(cell: &Cell) -> bool {
    let mut guests = [GUEST, OTHER, MOVING].into_iter();
    guests.all(|guest| cell.vmm.is_running(guest))
}

/// A report of this node arrives, and the node is not told so.
async fn the_cell_takes(cell: &Cell, is_shared: bool) {
    let mut node = read_node(&cell.store, NODE).await;
    node.status.shared_state = is_shared;
    let writer = Writer::agent(NODE);
    nodes(&cell.store).update(&node, &writer).await.unwrap();
}

/// The guests are restarted elsewhere if this node is lost, as far as they can be, and one
/// of them is being moved.
async fn a_node_with_guests() -> Cell {
    let cell = Cell::new().await;
    cell.add_second_guest().await;
    create_port_in_groups(&cell.store, MOVING_PORT, "10.0.0.7/24", NODE, &[GROUP]).await;
    let on = Some(NODE);
    create_instance(&cell.store, MOVING, on, on, &[MOVING_PORT]).await;
    cell.may_be_recovered(MOVING).await;
    create_migration(
        &cell.store,
        "projects/p1/migrations/moving",
        MOVING,
        NODE,
        ELSEWHERE,
        MigrationMode::Live,
        MigrationStatus::default(),
    )
    .await;
    cell.may_be_recovered(GUEST).await;
    cell.may_be_recovered(OTHER).await;
    let mut node = read_node(&cell.store, NODE).await;
    node.spec.fence_after_s = FENCE_AFTER_S;
    node.meta.generation += 1;
    let writer = Writer::controller("test");
    nodes(&cell.store).update(&node, &writer).await.unwrap();
    cell
}

async fn heard(cell: &Cell, is_shared: bool) -> Agent {
    let agent = cell.agent_that_shares(is_shared);
    for _ in 0..4 {
        agent.resync().await;
    }
    assert!(all_run(cell));
    let node = read_node(&cell.store, NODE).await;
    assert_eq!(node.status.shared_state, is_shared);
    agent
}

fn restarted(agent: Agent, cell: &Cell, is_shared: bool) -> Agent {
    drop(agent);
    cell.agent_that_shares(is_shared)
}

/// What recovery does with this guest once an operator has confirmed that the machine is
/// off, and every wait is over.
async fn is_recovered(cell: &Cell, guest: &str) -> bool {
    let mut node = read_node(&cell.store, NODE).await;
    let heard = node.status.last_heartbeat.0;
    let label = FENCED_HEARTBEAT_LABEL.to_string();
    node.meta.labels.insert(label, heard.to_string());
    let writer = Writer::controller("test");
    nodes(&cell.store).update(&node, &writer).await.unwrap();

    let waits_s = u64::from(FENCE_AFTER_S + RECOVERY_MARGIN_S) + 3_600;
    let recovery = RecoveryController::new(
        instances(&cell.store),
        nodes(&cell.store),
        migrations(&cell.store),
    )
    .with_clock(move || Timestamp(heard + waits_s * 1000));
    let object = read_instance(&cell.store, guest).await;
    recovery.reconcile(guest, Some(&object)).await.unwrap();
    read_instance(&cell.store, guest).await.spec.node.is_none()
}

/// The one thing that has to hold, for every combination: a guest its node leaves running
/// is one recovery refuses.
#[tokio::test(flavor = "multi_thread")]
async fn a_guest_that_is_left_running_is_never_recovered() {
    let mut cases = tokio::task::JoinSet::new();
    for case in Case::all() {
        cases.spawn(async move { (case, case.play().await) });
    }
    let (mut left, mut recovered) = (0, 0);
    let mut wrong = Vec::new();
    while let Some(played) = cases.join_next().await {
        let (case, outcome) = played.unwrap();
        if outcome.is_left && outcome.is_recovered {
            wrong.push(format!("runs twice: {case:?}"));
        }
        if outcome.is_left != case.is_left() {
            wrong.push(format!("left: {}, {case:?}", outcome.is_left));
        }
        left += usize::from(outcome.is_left);
        recovered += usize::from(outcome.is_recovered);
    }
    assert!(wrong.is_empty(), "{}:\n{}", wrong.len(), wrong.join("\n"));
    // Neither side says the same whatever it is asked.
    assert!(left > 0 && recovered > 0, "{left} {recovered}");
}

/// An agent of before has kept nothing of it.
#[tokio::test]
async fn what_is_not_in_the_file_ends_the_guest() {
    for field in ["by_their_disk", "does_not_share", ""] {
        let cell = a_node_with_guests().await;
        drop(heard(&cell, false).await);
        cell.flaky.cut();
        for kind in ["nodes", "instances", "migrations"] {
            cell.flaky.stop_answering(kind);
        }
        let file = cell.disk.path().join("guests.json");
        let mut record: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        let is_there = record.as_object_mut().unwrap().remove(field).is_some();
        assert_eq!(is_there, !field.is_empty(), "{field}");
        std::fs::write(&file, record.to_string()).unwrap();

        let agent = cell.agent_that_shares(false);
        agent.resync().await;
        agent.pretend_time_passed(Duration::from_secs(600));
        agent.resync().await;
        agent.resync().await;
        assert_eq!(cell.vmm.is_running(GUEST), field.is_empty(), "{field}");
    }
}

/// An agent that was told that the storage is shared does not go by what the one before it
/// has kept, also if it can neither read nor say anything.
#[tokio::test]
async fn an_agent_that_shares_ends_the_guest_without_a_word_to_the_cell() {
    for is_shared in [false, true] {
        let cell = a_node_with_guests().await;
        drop(heard(&cell, false).await);
        cell.flaky.cut();
        for kind in ["nodes", "instances", "migrations"] {
            cell.flaky.stop_answering(kind);
        }
        let agent = cell.agent_that_shares(is_shared);
        agent.resync().await;
        agent.pretend_time_passed(Duration::from_secs(600));
        agent.resync().await;
        agent.resync().await;
        assert_eq!(cell.vmm.is_running(GUEST), !is_shared);
    }
}

/// It is not said that the storage is shared before that can be kept: the agent after this
/// one would leave guests running that recovery starts elsewhere.
#[tokio::test]
async fn a_node_that_cannot_keep_it_does_not_say_that_it_shares() {
    let cell = a_node_with_guests().await;
    drop(heard(&cell, false).await);
    // Something is in the way of the file that is written first.
    let next = cell.disk.path().join("guests.next");
    std::fs::create_dir(&next).unwrap();
    let agent = cell.agent_that_shares(true);
    let says_it_shares = async || read_node(&cell.store, NODE).await.status.shared_state;
    for _ in 0..2 {
        agent.resync().await;
    }
    assert!(!says_it_shares().await);
    std::fs::remove_dir(&next).unwrap();
    for _ in 0..2 {
        agent.resync().await;
    }
    assert!(says_it_shares().await);
}

/// The same when the node reads and reports through the API.
#[tokio::test]
async fn a_node_behind_the_api_leaves_it_running_as_well() {
    let cell = a_node_with_guests().await;
    let client = api::client(&(cell.flaky.clone() as _), NODE, false).await;
    let agent = api::agent(client, NODE, &cell.vmm, &cell.datapath).pretend_no_networks();
    for _ in 0..4 {
        agent.resync().await;
    }
    assert!(all_run(&cell));
    let was_made = |c: &Condition| c.kind == ROOT_DISK && c.status == ConditionStatus::True;
    let guest = read_instance(&cell.store, GUEST).await;
    assert!(guest.status.conditions.iter().any(was_made));

    cell.flaky.cut();
    agent.pretend_last_report_was(Duration::from_secs(600));
    agent.resync().await;
    agent.resync().await;
    assert!(cell.vmm.is_running(GUEST), "ended for nothing");
    assert!(
        !cell.vmm.is_running(MOVING),
        "may have arrived, and runs on"
    );
    assert!(!is_recovered(&cell, GUEST).await);
}
