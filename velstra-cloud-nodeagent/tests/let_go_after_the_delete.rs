//! A node lets go of a deleted guest once what it had of it is deleted, and not when only
//! the process is gone. Until then the guest is there and says where its disk is.

mod common;

use std::sync::Arc;

use common::*;
use velstra_cloud_model::{
    letting_go::{DISK_NOT_DELETED, NOT_TAKEN_DOWN},
    meta::{Condition, ConditionStatus},
    resources::DesiredState,
};
use velstra_cloud_nodeagent::{Agent, AgentConfig, FakeDatapath, FakeVmm, Vmm, fake::Fault};

const NODE: &str = "node-a";
const GUEST: &str = "projects/p1/instances/i1";

struct Cell {
    store: Arc<dyn velstra_cloud_store::Store>,
    vmm: FakeVmm,
    agent: Agent,
    dir: tempfile::TempDir,
}

impl Cell {
    /// With a guest that has run here, and whose process is gone or not.
    async fn new(has_a_process: bool) -> Self {
        let store = store();
        create_instance(&store, GUEST, Some(NODE), None, &[]).await;
        create_node(&store, NODE).await;
        let vmm = FakeVmm::new();
        let config = AgentConfig::new(NODE, REGION, CELL);
        let wires = Arc::new(FakeDatapath::new());
        let agent = Agent::new(store.clone(), config, Arc::new(vmm.clone()), wires);
        let agent = agent.pretend_no_networks();
        let dir = tempfile::tempdir().unwrap();
        vmm.with_disk_file(GUEST, dir.path().join("root.raw"));
        let cell = Self {
            store,
            vmm,
            agent,
            dir,
        };
        cell.passes().await;
        assert!(cell.vmm.is_running(GUEST));
        if !has_a_process {
            edit_instance(&cell.store, GUEST, |s| {
                s.desired_state = DesiredState::Stopped
            })
            .await;
            cell.passes().await;
            cell.vmm.vanish(GUEST);
        }
        cell
    }

    async fn passes(&self) {
        for _ in 0..3 {
            self.agent.resync().await;
        }
    }

    async fn says(&self) -> Condition {
        let guest = read_instance(&self.store, GUEST).await;
        condition(&guest.status.conditions, "Released").clone()
    }

    async fn has_let_go(&self) -> bool {
        self.says().await.status == ConditionStatus::True
    }
}

#[tokio::test]
async fn a_delete_that_fails_is_not_over() {
    for has_a_process in [true, false] {
        let cell = Cell::new(has_a_process).await;
        cell.vmm.fail(Fault::Delete, GUEST, "read-only file system");
        request_delete_instance(&cell.store, GUEST).await;
        cell.passes().await;
        let said = cell.says().await;
        let case = format!("process: {has_a_process}, {said:?}");
        assert_eq!(said.reason, DISK_NOT_DELETED, "{case}");
        assert_ne!(said.status, ConditionStatus::True, "{case}");
        let at = cell.dir.path().display().to_string();
        for part in [
            NODE,
            at.as_str(),
            "read-only file system",
            "docs/operating.md",
        ] {
            assert!(said.message.contains(part), "{part}: {case}");
        }

        // It is tried again by itself.
        cell.vmm.heal(Fault::Delete, GUEST);
        cell.passes().await;
        assert!(cell.has_let_go().await, "{case}");
        assert_eq!(cell.vmm.root_disk_gib(GUEST).await.unwrap(), None);
    }
}

/// Storage that does not answer is no word that the disk is gone.
#[tokio::test]
async fn a_disk_that_cannot_be_looked_at_is_still_there() {
    for has_a_process in [true, false] {
        let cell = Cell::new(has_a_process).await;
        cell.vmm.disk_answers(GUEST, false);
        request_delete_instance(&cell.store, GUEST).await;
        cell.passes().await;
        let said = cell.says().await;
        assert_ne!(said.status, ConditionStatus::True, "{said:?}");
        assert!(said.message.contains("does not answer"), "{said:?}");
        // It is ended all the same, and what is left is only its files.
        assert!(!cell.vmm.is_running(GUEST));
        assert_eq!(said.reason, DISK_NOT_DELETED);
        cell.vmm.disk_answers(GUEST, true);
        cell.passes().await;
        assert!(cell.has_let_go().await);
        assert_eq!(cell.vmm.root_disk_gib(GUEST).await.unwrap(), None);
    }
}

/// Once it has let go it stays so, and asks nothing more of the machine.
#[tokio::test]
async fn a_node_that_has_let_go_does_nothing_more() {
    let cell = Cell::new(true).await;
    request_delete_instance(&cell.store, GUEST).await;
    cell.passes().await;
    assert!(cell.has_let_go().await);
    let deleted = cell.vmm.count(Fault::Delete, GUEST);
    cell.vmm.fail(Fault::Delete, GUEST, "busy");
    cell.passes().await;
    assert!(cell.has_let_go().await);
    assert_eq!(cell.vmm.count(Fault::Delete, GUEST), deleted);
}

/// What is not known to be its disk is left, and does not hold it up.
#[tokio::test]
async fn a_file_that_may_be_anothers_does_not_keep_the_guest() {
    let cell = Cell::new(false).await;
    cell.vmm.has_the_id(GUEST, Some("another-guest.node-a"));
    request_delete_instance(&cell.store, GUEST).await;
    cell.passes().await;
    assert!(cell.has_let_go().await);
    assert!(cell.vmm.root_disk_gib(GUEST).await.unwrap().is_some());
}

/// As long as it can still run, it is not only files that are left.
#[tokio::test]
async fn a_guest_that_cannot_be_ended_says_so() {
    let cell = Cell::new(true).await;
    for fault in [Fault::Delete, Fault::Stop] {
        cell.vmm.fail(fault, GUEST, "the unit does not end");
    }
    request_delete_instance(&cell.store, GUEST).await;
    cell.passes().await;
    let said = cell.says().await;
    assert_eq!(said.reason, NOT_TAKEN_DOWN, "{said:?}");
    assert!(said.message.contains("the unit does not end"), "{said:?}");
}
