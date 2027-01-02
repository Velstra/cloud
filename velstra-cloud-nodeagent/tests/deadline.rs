//! A node that is cut off ends its guests in time, whatever else hangs.

mod common;

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use common::{scene::*, *};
use velstra_cloud_model::{
    access::Writer,
    ha::GUESTS_CAN_BE_ENDED,
    meta::{ConditionStatus, condition},
};
use velstra_cloud_nodeagent::{Agent, AgentConfig, Deadline, FakeVmm, Fault, clock::Moment};

const FENCE_AFTER_S: u32 = 2;

/// A cell whose node runs both guests, of which only the first may be started on
/// another node, and an agent whose deadline is being watched.
async fn watched() -> (Cell, Agent) {
    let cell = Cell::new().await;
    cell.add_second_guest().await;
    cell.may_be_recovered(GUEST).await;
    let mut node = read_node(&cell.store, NODE).await;
    node.spec.fence_after_s = FENCE_AFTER_S;
    node.meta.generation += 1;
    nodes(&cell.store)
        .update(&node, &Writer::controller("test"))
        .await
        .unwrap();
    let deadline = deadline(&cell);
    let mut config = AgentConfig::new(NODE, REGION, CELL);
    config.shared_state = true;
    config.stuck_after = Duration::from_secs(u64::from(FENCE_AFTER_S) / 2);
    let (vmm, datapath) = (cell.vmm.clone(), cell.datapath.clone());
    let agent = Agent::new(
        cell.flaky.clone(),
        config,
        Arc::new(vmm),
        Arc::new(datapath),
    )
    .with_deadline(deadline.clone());
    deadline.watch(Arc::new(cell.vmm.clone())).unwrap();
    for _ in 0..3 {
        agent.resync().await;
    }
    assert!(cell.vmm.is_running(GUEST) && cell.vmm.is_running(OTHER));
    (cell, agent)
}

fn deadline(cell: &Cell) -> Arc<Deadline> {
    let file = cell.disk.path().join("guests.json");
    Arc::new(Deadline::open(Some(file), CELL, NODE))
}

async fn ends(vmm: &FakeVmm, guest: &str) {
    let began = Instant::now();
    while vmm.is_running(guest) {
        assert!(began.elapsed() < Duration::from_secs(20), "{guest} runs on");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// Nothing of the agent runs any more after the last heartbeat, as when a pass
/// waits for storage that does not answer. And the hypervisor would not end by
/// being asked.
#[tokio::test]
async fn a_guest_is_ended_by_the_deadline_although_no_pass_comes_to_its_end() {
    let (cell, agent) = watched().await;
    cell.vmm.ending_takes(Duration::from_secs(3600));
    ends(&cell.vmm, GUEST).await;
    let after = agent.quiet_for().as_millis() as u64;
    let deadline = u64::from(FENCE_AFTER_S) * 1000;
    assert!((deadline..deadline + 500).contains(&after), "{after} ms");
    assert!(cell.vmm.is_running(OTHER), "nobody starts it elsewhere");
}

/// The step that starts a guest can have been begun in time.
#[tokio::test]
async fn a_guest_that_appears_after_the_deadline_is_ended_too() {
    let (cell, _agent) = watched().await;
    ends(&cell.vmm, GUEST).await;
    cell.vmm.start_detached(GUEST);
    assert!(cell.vmm.is_running(GUEST));
    ends(&cell.vmm, GUEST).await;
}

/// The kernel ended the process, and its unit and its sockets are still there.
#[tokio::test]
async fn the_next_pass_clears_up_after_it() {
    let (cell, agent) = watched().await;
    ends(&cell.vmm, GUEST).await;
    let ended = || cell.vmm.count(Fault::Stop, GUEST);
    assert_eq!(ended(), 1);
    cell.flaky.cut();
    agent.resync().await;
    assert_eq!(ended(), 2);
    agent.resync().await;
    assert_eq!(ended(), 2);
}

/// It is started again and again because it finds no store, and never comes to
/// its first pass.
#[tokio::test]
async fn an_agent_that_does_not_get_to_a_pass_ends_guests_as_well() {
    let (cell, agent) = watched().await;
    drop(agent);
    // Held up for longer than a new agent gets to be heard.
    let vmm = FakeVmm::new();
    for guest in [GUEST, OTHER] {
        vmm.start_detached(guest);
    }
    let file = cell.disk.path().join("guests.json");
    let mut record: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    record["heard_at"] = serde_json::json!(Moment::now().earlier_by(60_000));
    std::fs::write(&file, record.to_string()).unwrap();
    deadline(&cell).watch(Arc::new(vmm.clone())).unwrap();
    assert!(!vmm.is_running(GUEST) && vmm.is_running(OTHER));
}

/// Ending guests for a silence of its own making would be an outage for nothing.
#[tokio::test]
async fn a_node_that_is_busy_for_longer_than_its_deadline_is_still_heard() {
    let (cell, agent) = watched().await;
    let new = "projects/p1/instances/new";
    let long = Duration::from_secs(u64::from(FENCE_AFTER_S) * 2);
    cell.vmm.making_a_disk_takes(long);
    create_instance(&cell.store, new, Some(NODE), Some(NODE), &[]).await;
    let began = Instant::now();
    agent.resync().await;
    assert!(began.elapsed() >= long, "it was not busy");
    assert!(cell.vmm.is_running(new));
    assert!(cell.vmm.is_running(GUEST));
}

/// The same before it knows what runs on it.
#[tokio::test]
async fn a_node_that_takes_long_to_look_at_itself_is_still_heard() {
    let (cell, agent) = watched().await;
    let long = Duration::from_secs(u64::from(FENCE_AFTER_S) * 2);
    cell.vmm.observing_takes(long);
    let began = Instant::now();
    agent.resync().await;
    assert!(began.elapsed() >= long, "it was not busy");
    assert!(cell.vmm.is_running(GUEST));
}

/// Storage that hangs holds up whoever asks it, with their thread. One thread is
/// all this test has for the agent.
#[tokio::test]
async fn a_pass_that_blocks_its_thread_does_not_make_the_node_silent() {
    let (cell, agent) = watched().await;
    let long = Duration::from_secs(u64::from(FENCE_AFTER_S) * 2);
    cell.vmm.observing_blocks(long);
    let began = Instant::now();
    let watching = async {
        tokio::time::sleep(long * 3 / 4).await;
        let after = began.elapsed();
        assert!(after < long, "the thread was held up: {after:?}");
        let node = read_node(&cell.store, NODE).await;
        let ready = condition(&node.status.conditions, "Ready").unwrap().clone();
        assert_eq!(ready.reason, "PassIsStuck");
        cell.vmm.observing_blocks(Duration::ZERO);
    };
    let (over, is_over) = tokio::sync::oneshot::channel::<()>();
    let running = Arc::new(agent).run(async {
        let _ = is_over.await;
    });
    tokio::join!(running, async {
        watching.await;
        drop(over);
    });
    assert!(began.elapsed() >= long, "the pass was not waited for");
    assert!(cell.vmm.is_running(GUEST));
}

/// A pass that hangs ends no guest, and nobody takes the node for a good one.
#[tokio::test]
async fn a_node_whose_pass_hangs_says_so_until_it_goes_on() {
    let (cell, agent) = watched().await;
    let ready = async || {
        let node = read_node(&cell.store, NODE).await;
        condition(&node.status.conditions, "Ready").unwrap().clone()
    };
    assert_eq!(ready().await.status, ConditionStatus::True);
    let new = "projects/p1/instances/new";
    create_instance(&cell.store, new, Some(NODE), Some(NODE), &[]).await;
    let long = Duration::from_secs(u64::from(FENCE_AFTER_S) * 2);
    cell.vmm.making_a_disk_takes(long);
    let pass = agent.resync();
    let watching = async {
        tokio::time::sleep(long * 3 / 4).await;
        ready().await
    };
    let (_, stuck) = tokio::join!(pass, watching);
    assert_eq!(stuck.status, ConditionStatus::False, "{}", stuck.message);
    assert_eq!(stuck.reason, "PassIsStuck");
    assert!(stuck.message.contains(new), "{}", stuck.message);
    assert!(cell.vmm.is_running(GUEST));
    assert_eq!(ready().await.status, ConditionStatus::True);
}

/// Each of these passes is over at once, and none has done anything.
#[tokio::test]
async fn a_node_whose_passes_all_give_up_says_so_until_one_goes_on() {
    let (cell, agent) = watched().await;
    let after = async |seconds: Duration| {
        let began = Instant::now();
        while began.elapsed() < seconds {
            agent.resync().await;
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let node = read_node(&cell.store, NODE).await;
        let ready = condition(&node.status.conditions, "Ready").unwrap();
        (ready.reason.clone(), ready.message.clone())
    };
    let long = Duration::from_secs(u64::from(FENCE_AFTER_S));
    type Break = fn(&Cell, bool);
    let breaks: [(Break, &str); 3] = [
        (|cell, is| cell.vmm.observing_fails(is), "this machine"),
        (
            |cell, is| match is {
                true => cell.datapath.fail_observe("no controller answers"),
                false => cell.datapath.heal_observe(),
            },
            "the datapath",
        ),
        (
            |cell, is| match is {
                true => cell.flaky.stop_answering("instances"),
                false => cell.flaky.answer_again(),
            },
            "the cell",
        ),
    ];
    for (broken, what) in breaks {
        broken(&cell, true);
        assert_eq!(after(long / 5).await.0, "Ready", "{what}");
        let (reason, message) = after(long).await;
        assert_eq!(reason, "PassIsStuck", "{what}");
        assert!(message.contains(what), "{message}");
        assert!(cell.vmm.is_running(GUEST));
        broken(&cell, false);
        assert_eq!(
            after(Duration::ZERO).await.0,
            "PassIsStuck",
            "nothing ran yet"
        );
        agent.resync().await;
        assert_eq!(after(Duration::ZERO).await.0, "Ready", "{what}");
    }
}

/// Nobody would notice before the day it counts.
#[tokio::test]
async fn a_node_that_would_not_find_its_guests_at_the_deadline_says_so() {
    let (cell, agent) = watched().await;
    let said = async || {
        let node = read_node(&cell.store, NODE).await;
        condition(&node.status.conditions, GUESTS_CAN_BE_ENDED).cloned()
    };
    assert_eq!(said().await, None);
    cell.vmm.hide_guests(true);
    agent.resync().await;
    assert_eq!(said().await, None, "it may have ended just now");
    agent.resync().await;
    let why = said().await.unwrap();
    assert_eq!(why.status, ConditionStatus::False);
    assert!(why.message.contains(GUEST), "{}", why.message);

    cell.vmm.hide_guests(false);
    agent.resync().await;
    assert_eq!(said().await.unwrap().status, ConditionStatus::True);

    // Found, and the kernel offers nothing to end it with.
    cell.vmm.has_an_old_kernel(true);
    agent.resync().await;
    agent.resync().await;
    let why = said().await.unwrap();
    assert_eq!(why.status, ConditionStatus::False);
    assert_eq!(why.reason, "CannotBeKilled");
    assert!(why.message.contains(GUEST), "{}", why.message);
}

/// However many of them there are.
#[tokio::test]
async fn many_disks_that_do_not_answer_hold_up_only_their_guests() {
    let (cell, agent) = watched().await;
    let hanging = Duration::from_millis(500);
    cell.vmm.a_stuck_disk_takes(hanging);
    for n in 0..20 {
        // Before and after it in every list.
        let guest = format!("projects/p1/instances/{n}-stuck");
        create_instance(&cell.store, &guest, Some(NODE), Some(NODE), &[]).await;
        cell.vmm.disk_answers(&guest, false);
    }
    let new = "projects/p1/instances/new";
    create_instance(&cell.store, new, Some(NODE), Some(NODE), &[]).await;
    let began = Instant::now();
    agent.resync().await;
    assert!(began.elapsed() < hanging * 4, "{:?}", began.elapsed());
    assert!(cell.vmm.is_running(new) && cell.vmm.is_running(GUEST));
}

/// The guests run on without the controller of the datapath, and the cell can
/// still be told so.
#[tokio::test]
async fn a_node_whose_datapath_cannot_be_read_is_still_heard() {
    let (cell, agent) = watched().await;
    cell.datapath.fail_observe("no controller answers");
    let began = Instant::now();
    while began.elapsed() < Duration::from_secs(u64::from(FENCE_AFTER_S) * 2) {
        agent.resync().await;
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(cell.vmm.is_running(GUEST));
}

/// The rest of this node is looked after, and it is not silent.
#[tokio::test]
async fn one_disk_that_does_not_answer_holds_up_only_its_guest() {
    let (cell, agent) = watched().await;
    let new = "projects/p1/instances/new";
    create_instance(&cell.store, new, Some(NODE), Some(NODE), &[]).await;
    cell.vmm.disk_answers(new, false);
    agent.resync().await;
    assert!(!cell.vmm.is_running(new));
    let said = read_instance(&cell.store, new).await.status.conditions;
    assert!(said.iter().any(|c| c.message.contains("does not answer")));
    assert!(cell.vmm.is_running(GUEST));

    cell.vmm.disk_answers(new, true);
    agent.resync().await;
    assert!(cell.vmm.is_running(new));
}

/// Another node's guest is not looked at. Its disk is what does not answer when
/// that node is lost.
#[tokio::test]
async fn another_nodes_disk_is_not_asked_about() {
    let (cell, agent) = watched().await;
    let foreign = "projects/p1/instances/foreign";
    create_instance(&cell.store, foreign, Some("node-b"), Some("node-b"), &[]).await;
    cell.vmm.disk_answers(foreign, false);
    let pass = agent.resync().await;
    assert_eq!(pass.failures, 0);
    assert!(cell.vmm.was_disk_looked_at(GUEST));
    assert!(!cell.vmm.was_disk_looked_at(foreign));
}
