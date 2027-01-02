//! Moving a running guest between two nodes, as properties of the two agents.
//!
//! Both nodes here are real agents over real machines, running against the real
//! store and the real access rules; the only thing standing in for a hypervisor
//! is [`FakeVmm`], and it behaves like one — a receiver that can fail to bind, a
//! transfer that can fail half way and leave the guest where it was, and a wire
//! between two machines that a URL either leads to or does not.
//!
//! The order every test below depends on is not this codebase's invention: both
//! Cloud Hypervisor and QEMU require the receiving side to be listening before
//! the sending side may send. What is ours is that the model makes it
//! impossible to get wrong and these tests say so out loud.

mod common;

use common::*;
use velstra_cloud_model::{
    handover::{TAKES_THE_GUEST, is_accepted, may_forget},
    meta::ConditionStatus,
    migration::{MigrationMode, MigrationStatus, migration_condition},
    resources::{Capacity, DesiredState, InstanceState},
};
use velstra_cloud_nodeagent::{
    Agent, AgentConfig, FakeDatapath, FakeNetwork, FakeVmm, Fault, OpenDisk, Pass, VmRequest, Vmm,
};

const I1: &str = "projects/p1/instances/i1";
const PORT_A: &str = "projects/p1/ports/port-a";
const M1: &str = "projects/p1/migrations/m1";
const SOURCE: &str = "node-a";
const DESTINATION: &str = "node-b";
const I2: &str = "projects/p1/instances/i2";
const M2: &str = "projects/p1/migrations/m2";
/// What a guest of `create_instance` is given.
const GUEST_MIB: u64 = 2048;

fn machine_of(memory_mib: u64) -> Capacity {
    Capacity {
        vcpus: 32,
        memory_mib,
        disk_gib: 4096,
        ..Default::default()
    }
}

async fn has_disk(vmm: &FakeVmm, guest: &str) -> bool {
    vmm.root_disk_gib(guest).await.unwrap().is_some()
}

/// Two nodes on one wire, a guest running on the first of them, and a migration
/// asking for it to be on the second.
struct Cell {
    store: std::sync::Arc<dyn velstra_cloud_store::Store>,
    source: Agent,
    source_vmm: FakeVmm,
    destination: Agent,
    destination_vmm: FakeVmm,
    source_datapath: FakeDatapath,
    destination_datapath: FakeDatapath,
}

async fn two_nodes(status: MigrationStatus) -> Cell {
    two_nodes_in(MigrationMode::Live, status).await
}

/// The same cell, moved a named way.
async fn two_nodes_in(mode: MigrationMode, status: MigrationStatus) -> Cell {
    let store = store();
    create_port(&store, PORT_A, "10.0.0.5/24", SOURCE).await;
    create_instance(&store, I1, Some(SOURCE), Some(SOURCE), &[PORT_A]).await;

    // One network, so a URL one machine publishes is a URL the other can
    // actually send to. Two unconnected fakes would let every test pass by
    // never really moving anything.
    let wire = FakeNetwork::new();
    let source_vmm = wire.host(SOURCE);
    let destination_vmm = wire.host(DESTINATION);
    let source_datapath = FakeDatapath::new();
    let destination_datapath = FakeDatapath::new();

    let cell = Cell {
        source: node_agent(store.clone(), SOURCE, &source_vmm, &source_datapath),
        destination: node_agent(
            store.clone(),
            DESTINATION,
            &destination_vmm,
            &destination_datapath,
        ),
        source_vmm,
        destination_vmm,
        source_datapath,
        destination_datapath,
        store,
    };
    // The guest is up on the source before anything about the migration
    // happens, which is the only situation a live migration starts from.
    cell.source.resync().await;
    assert!(cell.source_vmm.is_running(I1), "the guest never started");
    // The migration is created *after* the guest is up, which is the only order
    // the platform allows: `may_migrate` refuses one for an instance that is not
    // running. Creating it first also asked the source to start a guest it was
    // simultaneously forbidden to start.
    create_migration(&cell.store, M1, I1, SOURCE, DESTINATION, mode, status).await;
    cell
}

impl Cell {
    /// The destination's two first passes: claim the object, then listen.
    ///
    /// Two passes and not one on purpose — claiming is a write and nothing on
    /// the machine happens until the cell knows which node is running this
    /// migration, exactly as for an instance.
    async fn destination_listens(&self) {
        self.destination.resync().await;
        self.destination.resync().await;
    }

    /// The source's two passes up to the transfer: write down that it begins,
    /// then begin. An agent replaced in between has to be able to find out.
    async fn source_sends(&self) -> Pass {
        self.source.resync().await;
        self.source.resync().await
    }

    /// And the end of it: the destination says that it has the guest, and only
    /// then does the source let go.
    async fn hand_over(&self) {
        self.destination.resync().await;
        self.source.resync().await;
    }
}

#[tokio::test]
async fn the_destination_publishes_a_url_before_the_source_does_anything_at_all() {
    let cell = two_nodes(MigrationStatus::default()).await;

    // The source, given a migration with nothing published on it, must do
    // nothing whatsoever — not begin, not "prepare", not touch the guest.
    let quiet = cell.source.resync().await;
    assert_eq!(quiet, Pass::default(), "the source acted first: {quiet:?}");
    assert_eq!(cell.source_vmm.count(Fault::Send, I1), 0);
    assert!(cell.source_vmm.is_running(I1));

    cell.destination_listens().await;

    let migration = read_migration(&cell.store, M1).await;
    assert_eq!(
        migration.status.node.as_deref(),
        Some(DESTINATION),
        "the destination did not take ownership of the migration"
    );
    let url = migration
        .status
        .receiver_url
        .as_deref()
        .expect("no receiver URL was published");
    assert!(url.starts_with("tcp:") || url.starts_with("unix:"), "{url}");
    assert!(migration.status.receiver_ready);
    assert!(cell.destination_vmm.is_receiving(I1));
    assert_eq!(
        migration.status.observed_generation,
        migration.meta.generation
    );

    // And the destination has everything the guest will need the moment it
    // lands: the transfer carries memory and device state, not the disk it
    // resumes into and not the tap its configuration names.
    assert!(
        has_disk(&cell.destination_vmm, I1).await,
        "the guest would arrive with no disk"
    );
    assert!(
        cell.destination_datapath.is_programmed(PORT_A),
        "the guest would resume onto a tap that does not exist"
    );
    assert!(
        !cell.destination_vmm.is_running(I1),
        "the destination started a second copy of the guest"
    );
}

#[tokio::test]
async fn the_source_waits_for_a_receiver_that_is_listening_not_merely_for_a_url() {
    // A URL that was published and is no longer being listened to is the exact
    // shape of a receiver whose process died: the field is still there, and
    // sending to it sends into nothing.
    let cell = two_nodes(MigrationStatus {
        node: Some(DESTINATION.to_string()),
        receiver_url: Some("tcp:node-b:4901".to_string()),
        receiver_ready: false,
        ..Default::default()
    })
    .await;

    let pass = cell.source.resync().await;

    assert_eq!(
        cell.source_vmm.count(Fault::Send, I1),
        0,
        "the source sent to a receiver that had not confirmed it was listening"
    );
    assert_eq!(pass, Pass::default(), "{pass:?}");
    assert!(cell.source_vmm.is_running(I1));
    assert_eq!(
        read_instance(&cell.store, I1).await.status.node.as_deref(),
        Some(SOURCE)
    );
}

#[tokio::test]
async fn a_failed_send_leaves_the_guest_running_where_it_was() {
    // Pre-copy's one great property, and the reason it is the default: until
    // the last pages are handed over the source still has a running guest, so a
    // transfer that dies costs the memory that was copied and nothing else.
    let cell = two_nodes(MigrationStatus::default()).await;
    cell.destination_listens().await;
    cell.source_vmm
        .fail(Fault::Send, I1, "the far end stopped answering");

    let pass = cell.source_sends().await;

    assert!(
        cell.source_vmm.is_running(I1),
        "a failed migration took the guest with it"
    );
    assert_eq!(pass.failures, 1, "{pass:?}");
    let instance = read_instance(&cell.store, I1).await;
    assert_eq!(
        instance.status.node.as_deref(),
        Some(SOURCE),
        "the source let go of a guest it still has"
    );
    assert_eq!(instance.status.state, InstanceState::Running);
    // And the reason is on the object an operator is already looking at,
    // because the source may not write the migration's own status.
    let host = condition(&instance.status.conditions, "HostActions");
    assert_eq!(host.status, ConditionStatus::False);
    assert!(host.message.contains("stopped answering"), "{host:?}");

    // The receiver took part of a guest and will not take another one. It is
    // closed, and a new one opened.
    cell.destination.resync().await;
    cell.destination.resync().await;
    let migration = read_migration(&cell.store, M1).await;
    assert!(migration.status.receiver_ready, "{:?}", migration.status);
    assert_eq!(cell.destination_vmm.count(Fault::PrepareReceiver, I1), 2);

    // The machine recovers and nobody has to intervene: the next pass sends
    // again.
    cell.source_vmm.heal(Fault::Send, I1);
    cell.source.resync().await;
    assert!(
        !cell.source_vmm.is_running(I1),
        "the retry did not move the guest"
    );
    assert!(cell.destination_vmm.is_running(I1));
}

#[tokio::test]
async fn a_failed_source_guest_repairs_itself_before_migration_continues() {
    let cell = two_nodes(MigrationStatus::default()).await;
    cell.destination_listens().await;
    cell.source_vmm.crash(I1);

    let repaired = cell.source.resync().await;

    assert_eq!(repaired.actions, 1, "{repaired:?}");
    assert!(cell.source_vmm.is_running(I1));
    assert!(!cell.destination_vmm.is_running(I1));
    assert_eq!(cell.source_vmm.count(Fault::Start, I1), 2);
    let instance = read_instance(&cell.store, I1).await;
    assert_eq!(instance.status.node.as_deref(), Some(SOURCE));
    assert_eq!(instance.status.state, InstanceState::Running);

    // The pending migration goes on without an operator having to cancel it,
    // restart the guest, or submit a second request.
    cell.source_sends().await;
    assert!(!cell.source_vmm.is_running(I1));
    assert!(cell.destination_vmm.is_running(I1));
}

#[tokio::test]
async fn a_finished_send_is_reported_by_letting_go_and_by_nothing_else() {
    let cell = two_nodes(MigrationStatus::default()).await;
    cell.destination_listens().await;
    let before = read_migration(&cell.store, M1).await.meta.revision;

    cell.source_sends().await;

    // The guest is on the other machine, and it is the same guest: the fake
    // carries its start time across, the way a live migration does.
    assert!(!cell.source_vmm.is_running(I1));
    assert!(cell.destination_vmm.is_running(I1));

    // That it is gone from here is not proof that it is there. The source says
    // what it sees and holds on.
    cell.source.resync().await;
    let instance = read_instance(&cell.store, I1).await;
    assert_eq!(instance.status.node.as_deref(), Some(SOURCE));
    assert_eq!(instance.status.state, InstanceState::Unknown);
    assert!(!cell.source_vmm.is_running(I1), "it was started again");

    // And the source wrote nothing at all on the migration. It is not its
    // object: two agents on one status is the failure this whole design
    // removes, and a source that reported progress would be the second one.
    let after = read_migration(&cell.store, M1).await;
    assert_eq!(
        after.meta.revision, before,
        "the source wrote the migration's status"
    );
    assert_eq!(after.status.node.as_deref(), Some(DESTINATION));

    cell.hand_over().await;
    let instance = read_instance(&cell.store, I1).await;
    assert_eq!(
        instance.status.node, None,
        "the source did not let go, so nothing can ever pick it up"
    );
    // `Unknown` and not `Stopped`: this node stopped nothing, it simply cannot
    // see the guest any more.
    assert_eq!(instance.status.state, InstanceState::Unknown);
    assert!(instance.status.vmm_pid.is_none());
    assert!(instance.status.addresses.is_empty());

    // Nothing has claimed the instance yet, and the source does not take it
    // back on the next pass even though the spec still names it.
    let again = cell.source.resync().await;
    assert_eq!(
        again,
        Pass::default(),
        "the source took the guest back: {again:?}"
    );
    assert!(!cell.source_vmm.is_running(I1));
}

#[tokio::test]
async fn a_migration_that_has_happened_costs_nothing_to_reconcile() {
    let cell = two_nodes(MigrationStatus::default()).await;
    cell.destination_listens().await;
    cell.source_sends().await;
    cell.hand_over().await;

    // The controller's one spec write, at the one moment the model allows it:
    // the source has reported that it no longer has the guest.
    let released = read_instance(&cell.store, I1).await;
    assert!(released.status.node.is_none());
    reassign_instance(&cell.store, I1, DESTINATION).await;

    cell.destination.resync().await; // claim
    cell.destination.resync().await; // report it running here

    let instance = read_instance(&cell.store, I1).await;
    assert_eq!(instance.status.node.as_deref(), Some(DESTINATION));
    assert_eq!(instance.status.state, InstanceState::Running);
    assert_eq!(instance.status.addresses, vec!["10.0.0.5/24".to_string()]);
    assert_eq!(
        condition(&instance.status.conditions, "Ready").status,
        ConditionStatus::True
    );
    // Nothing is left listening on the destination: the receiver was what took
    // delivery, and once it has, it is the guest's VMM and not a receiver.
    assert!(!cell.destination_vmm.is_receiving(I1));
    let migration = read_migration(&cell.store, M1).await;
    assert!(!migration.status.receiver_ready);
    assert!(migration.status.receiver_url.is_none());

    // The port controller follows the observed instance owner. The source
    // has released its address; give the destination permission to report it.
    let mut port = read_port(&cell.store, PORT_A).await;
    port.spec.node = Some(DESTINATION.into());
    port.meta.generation += 1;
    ports(&cell.store)
        .update(
            &port,
            &velstra_cloud_model::access::Writer::controller("test"),
        )
        .await
        .unwrap();
    cell.destination.resync().await;

    // The property that makes the resync interval a matter of taste, on both
    // sides of a finished migration.
    for round in 0..2 {
        let source = cell.source.resync().await;
        let destination = cell.destination.resync().await;
        assert_eq!(source, Pass::default(), "source, round {round}: {source:?}");
        assert_eq!(
            destination,
            Pass::default(),
            "destination, round {round}: {destination:?}"
        );
    }
    assert_eq!(
        cell.source_vmm.count(Fault::Send, I1),
        1,
        "the guest was sent more than once"
    );
    assert_eq!(cell.destination_vmm.count(Fault::Start, I1), 0);
}

#[tokio::test]
async fn a_receiver_that_outlived_its_transfer_is_taken_down() {
    // A receiver left listening holds this node's memory for a guest it is not
    // running. The trigger is not "the transfer ended" — nothing here would
    // know — it is that the instance is now running on this node, which is a
    // fact anybody can see.
    let store = store();
    create_port(&store, PORT_A, "10.0.0.5/24", DESTINATION).await;
    create_instance(&store, I1, Some(DESTINATION), Some(DESTINATION), &[PORT_A]).await;
    create_migration(
        &store,
        M1,
        I1,
        SOURCE,
        DESTINATION,
        MigrationMode::Live,
        MigrationStatus {
            node: Some(DESTINATION.to_string()),
            receiver_url: Some("tcp:node-b:4901".to_string()),
            receiver_ready: true,
            ..Default::default()
        },
    )
    .await;

    let vmm = FakeVmm::new();
    let datapath = FakeDatapath::new();
    let agent = node_agent(store.clone(), DESTINATION, &vmm, &datapath);
    vmm.cache_image(IMAGE);
    vmm.create_disk(
        I1,
        20,
        "projects/p1/images/sha256-abc",
        velstra_cloud_model::resources::ImageFormat::Raw,
    )
    .await
    .unwrap();
    let request = VmRequest {
        devices: Vec::new(),
        instance: I1.to_string(),
        vcpus: 2,
        memory_mib: 2048,
        image: IMAGE.to_string(),
        root_disk_gib: 20,
        boot_disk: None,
        boot_volume: None,
        nics: vec![],
        cpu_baseline: None,
        machine_type: None,
        cloud_init: None,
    };
    // A receive process that did not exit when its transfer did: the guest is
    // here and something is still listening for it.
    vmm.prepare_receiver(&request, &[], MigrationMode::Live)
        .await
        .unwrap();
    vmm.start(&request).await.unwrap();
    assert!(vmm.is_receiving(I1) && vmm.is_running(I1));

    agent.resync().await;

    assert!(
        !vmm.is_receiving(I1),
        "the receiver is still holding memory"
    );
    assert_eq!(vmm.count(Fault::TearDownReceiver, I1), 1);
    assert!(
        vmm.is_running(I1),
        "tearing down the receiver killed the guest"
    );
    let migration = read_migration(&store, M1).await;
    assert!(!migration.status.receiver_ready);
    assert!(migration.status.receiver_url.is_none());

    // …and a second pass over the same finished migration does nothing at all.
    assert_eq!(agent.resync().await, Pass::default());
}

#[tokio::test]
async fn a_transfer_that_is_under_way_is_not_started_a_second_time() {
    // `reconcile_source` asks for a send on every pass until the guest is gone,
    // and that is right — the ask has not changed. Obeying it twice would put a
    // second transfer of one guest on the wire while the first is still copying.
    let cell = two_nodes(MigrationStatus::default()).await;
    cell.destination_listens().await;
    cell.source_vmm.stall(I1);

    cell.source_sends().await;
    assert!(cell.source_vmm.is_sending(I1), "the transfer never started");
    assert!(
        cell.source_vmm.is_running(I1),
        "the guest stopped mid-transfer"
    );

    for _ in 0..3 {
        cell.source.resync().await;
    }
    assert_eq!(
        cell.source_vmm.count(Fault::Send, I1),
        1,
        "the source started the transfer again while it was still running"
    );

    cell.source_vmm.finish_transfer(I1).unwrap();
    cell.hand_over().await;
    assert_eq!(read_instance(&cell.store, I1).await.status.node, None);
    assert!(cell.destination_vmm.is_running(I1));
}

#[tokio::test]
async fn abandoning_a_migration_keeps_the_guest_and_stops_the_receiver() {
    let cell = two_nodes(MigrationStatus::default()).await;
    cell.destination_listens().await;
    cell.source_vmm.stall(I1);
    cell.source_sends().await;
    assert!(cell.source_vmm.is_sending(I1));

    request_delete_migration(&cell.store, M1).await;
    cell.source.resync().await;
    cell.destination.resync().await;

    assert!(
        !cell.source_vmm.is_sending(I1),
        "the transfer was not stopped"
    );
    assert!(
        cell.source_vmm.is_running(I1),
        "abandoning a pre-copy migration lost the guest"
    );
    assert_eq!(
        read_instance(&cell.store, I1).await.status.node.as_deref(),
        Some(SOURCE),
        "the source let go of a guest it still has"
    );
    assert!(
        !cell.destination_vmm.is_receiving(I1),
        "the destination is still holding memory for a guest that is not coming"
    );

    // Cancelling is not repeated on every pass afterwards: there is nothing
    // left in flight to cancel, and an abandoned migration must stop costing.
    let after = cell.source.resync().await;
    assert_eq!(after.actions, 0, "{after:?}");
    assert_eq!(cell.source_vmm.count(Fault::CancelSend, I1), 1);
}

/// If it fails while it is being moved, it may run on the other node. Once it is
/// settled that it stayed, a failure is one of this node again.
#[tokio::test]
async fn that_a_guest_was_sent_is_forgotten_once_its_migration_is_over() {
    let cell = two_nodes(MigrationStatus::default()).await;
    cell.destination_listens().await;
    cell.source_vmm.stall(I1);
    cell.source_sends().await;
    cell.source.resync().await;
    assert!(cell.source_vmm.is_noted_as_sent(I1), "it is on its way");

    request_delete_migration(&cell.store, M1).await;
    cell.source.resync().await;
    assert!(!cell.source_vmm.is_sending(I1) && cell.source_vmm.is_running(I1));
    assert!(
        cell.source_vmm.is_noted_as_sent(I1),
        "the destination has not said yet that it does not have it"
    );

    for _ in 0..3 {
        cell.destination.resync().await;
        cell.source.resync().await;
    }
    let test = velstra_cloud_model::Writer::controller("test");
    let revision = read_migration(&cell.store, M1).await.meta.revision;
    let all = migrations(&cell.store);
    all.delete(M1, revision, &test).await.unwrap();
    cell.source.resync().await;
    assert!(cell.source_vmm.is_running(I1));
    assert!(!cell.source_vmm.is_noted_as_sent(I1));
}

#[tokio::test]
async fn a_destination_that_cannot_listen_says_so_and_the_source_stays_put() {
    let cell = two_nodes(MigrationStatus::default()).await;
    cell.destination_vmm
        .fail(Fault::PrepareReceiver, I1, "no hugepages left on this host");

    cell.destination_listens().await;

    let migration = read_migration(&cell.store, M1).await;
    assert!(
        !migration.status.receiver_ready,
        "a receiver that never bound was reported as listening"
    );
    assert!(migration.status.receiver_url.is_none());
    let host = condition(&migration.status.conditions, "HostActions");
    assert_eq!(host.status, ConditionStatus::False);
    assert!(host.message.contains("hugepages"), "{host:?}");

    // Which is what the source reads, and why it does nothing.
    let pass = cell.source.resync().await;
    assert_eq!(pass, Pass::default(), "{pass:?}");
    assert!(cell.source_vmm.is_running(I1));

    // The host recovers; nobody has to intervene.
    cell.destination_vmm.heal(Fault::PrepareReceiver, I1);
    cell.destination.resync().await;
    assert!(cell.destination_vmm.is_receiving(I1));
    assert!(read_migration(&cell.store, M1).await.status.receiver_ready);
}

/// A move takes the disk along where it is. The image it was made from is not needed.
#[tokio::test]
async fn a_move_needs_no_image() {
    let cell = two_nodes(MigrationStatus::default()).await;
    cell.destination_vmm.fail(Fault::Pull, IMAGE, "gone");
    cell.destination_listens().await;
    assert!(read_migration(&cell.store, M1).await.status.receiver_ready);
    assert_eq!(cell.destination_vmm.count(Fault::Pull, IMAGE), 0);
}

/// The storage came off after the move was asked for. No disk is made there: the
/// guest would arrive on one it has never seen.
#[tokio::test]
async fn a_destination_that_lost_the_storage_makes_no_disk() {
    let cell = two_nodes(MigrationStatus::default()).await;
    cell.destination_vmm.loses_the_shared_storage();
    cell.destination_listens().await;

    assert!(!has_disk(&cell.destination_vmm, I1).await);
    let migration = read_migration(&cell.store, M1).await;
    assert!(!migration.status.receiver_ready);
    let said = condition(&migration.status.conditions, "HostActions");
    assert!(said.message.contains("shared storage"), "{said:?}");
    assert_eq!(cell.source.resync().await, Pass::default());
    assert!(cell.source_vmm.is_running(I1));
}

/// A copy of the shared storage has every disk, and none of them is the guest's.
#[tokio::test]
async fn a_guest_is_not_sent_to_a_copy_of_its_disk() {
    let cell = two_nodes(MigrationStatus::default()).await;
    cell.destination_vmm.gets_a_copy_of_the_shared_storage();
    cell.destination_listens().await;
    assert!(read_migration(&cell.store, M1).await.status.receiver_ready);

    cell.source_sends().await;
    assert!(cell.source_vmm.is_running(I1));
    let instance = read_instance(&cell.store, I1).await;
    assert_eq!(instance.status.transfer, None);
    let said = condition(&instance.status.conditions, "HostActions");
    assert!(said.message.contains("the same storage"), "{said:?}");
}

/// A destination that was ready may have to start its receiver again after the source has
/// said that it sends. It looks once more, and it does not write the move down anew.
#[tokio::test]
async fn a_receiver_is_not_started_again_beside_a_copy() {
    for is_a_copy in [true, false] {
        let cell = two_nodes(MigrationStatus::default()).await;
        cell.destination_listens().await;
        cell.source.resync().await;
        let sent = read_instance(&cell.store, I1).await.status.transfer;
        assert!(sent.is_some(), "the source has not said that it sends");
        cell.destination_vmm.kill_receiver(I1);
        if is_a_copy {
            cell.destination_vmm.gets_a_copy_of_the_shared_storage();
        }
        cell.destination.resync().await;
        cell.destination.resync().await;
        assert_eq!(cell.destination_vmm.is_receiving(I1), !is_a_copy);
        let migration = read_migration(&cell.store, M1).await;
        let said = condition(&migration.status.conditions, "HostActions");
        let is_told = said.message.contains("shared storage");
        assert_eq!(is_told, is_a_copy, "{said:?}");
    }
}

/// Two nodes that say they share their state directory, and a cold move between them.
async fn two_sharing_nodes() -> Cell {
    let cell = two_nodes_in(MigrationMode::Reboot, MigrationStatus::default()).await;
    let sharing = |node: &str, vmm: &FakeVmm, datapath: &FakeDatapath| {
        let mut config = AgentConfig::new(node, REGION, CELL);
        config.resend_after = std::time::Duration::ZERO;
        config.shared_state = true;
        let (vmm, datapath) = (vmm.clone(), datapath.clone());
        Agent::new(
            cell.store.clone(),
            config,
            std::sync::Arc::new(vmm),
            std::sync::Arc::new(datapath),
        )
    };
    Cell {
        source: sharing(SOURCE, &cell.source_vmm, &cell.source_datapath),
        destination: sharing(
            DESTINATION,
            &cell.destination_vmm,
            &cell.destination_datapath,
        ),
        ..cell
    }
}

/// A guest that stopped before the destination has looked is not let go either: it would
/// be started there from whatever is at the place of its disk.
#[tokio::test]
async fn a_guest_that_is_off_is_let_go_once_its_disk_is_found_there() {
    for is_a_copy in [true, false] {
        let cell = two_sharing_nodes().await;
        if is_a_copy {
            cell.destination_vmm.gets_a_copy_of_the_shared_storage();
        }
        edit_instance(&cell.store, I1, |spec| {
            spec.desired_state = DesiredState::Stopped
        })
        .await;
        cell.source_vmm.vanish(I1);
        for _ in 0..3 {
            cell.source.resync().await;
            let held_by = read_instance(&cell.store, I1).await.status.node;
            assert_eq!(held_by.as_deref(), Some(SOURCE), "nobody has looked yet");
        }
        cell.destination_listens().await;
        for _ in 0..3 {
            cell.source.resync().await;
        }
        let instance = read_instance(&cell.store, I1).await;
        let holder = is_a_copy.then_some(SOURCE);
        assert_eq!(instance.status.node.as_deref(), holder);
        if is_a_copy {
            let said = condition(&instance.status.conditions, "HostActions");
            assert!(said.message.contains("the same storage"), "{said:?}");
        }
    }
}

/// Nor stopped for it. A cold move has nobody who listens, so the destination says that
/// it has the disk before the guest goes down.
#[tokio::test]
async fn a_guest_is_stopped_once_its_disk_is_found_there() {
    for is_a_copy in [true, false] {
        let cell = two_sharing_nodes().await;
        if is_a_copy {
            cell.destination_vmm.gets_a_copy_of_the_shared_storage();
        }

        cell.source.resync().await;
        assert!(cell.source_vmm.is_running(I1), "nobody has looked yet");
        let instance = read_instance(&cell.store, I1).await;
        let said = condition(&instance.status.conditions, "HostActions");
        assert_eq!(said.status, ConditionStatus::True, "{said:?}");
        cell.destination_listens().await;
        cell.source.resync().await;
        assert_eq!(cell.source_vmm.is_running(I1), is_a_copy);
        let instance = read_instance(&cell.store, I1).await;
        let said = condition(&instance.status.conditions, "HostActions");
        let is_told = said.message.contains("the same storage");
        assert_eq!(is_told, is_a_copy, "{said:?}");
    }
}

/// It is judged when the guest is to arrive, not when it was asked for.
#[tokio::test]
async fn a_move_is_judged_again_when_the_guest_is_to_arrive() {
    const THEIRS: &str = "projects/p2/volumes/v";
    let cell = two_nodes(MigrationStatus::default()).await;
    cell.destination.resync().await;
    edit_instance(&cell.store, I1, |spec| spec.volumes = vec![THEIRS.into()]).await;
    cell.destination.resync().await;
    assert!(!cell.destination_vmm.is_receiving(I1));
    let migration = read_migration(&cell.store, M1).await;
    assert!(!migration.status.receiver_ready);
    let said = condition(&migration.status.conditions, "HostActions");
    assert!(said.message.contains(THEIRS), "{said:?}");
}

/// The destination listens for no guest it has no memory for, whatever whoever asked
/// for the move believed.
#[tokio::test]
async fn a_destination_takes_no_guest_it_has_no_memory_for() {
    let cell = two_nodes(MigrationStatus::default()).await;
    // A guest of its own, and memory for it and for one more.
    create_instance(&cell.store, I2, Some(DESTINATION), Some(DESTINATION), &[]).await;
    let holds = |mib| cell.destination_vmm.set_capacity(machine_of(mib));
    holds(2 * GUEST_MIB - 1);

    cell.destination_listens().await;

    assert!(!cell.destination_vmm.is_receiving(I1));
    let migration = read_migration(&cell.store, M1).await;
    assert!(!migration.status.receiver_ready);
    let host = condition(&migration.status.conditions, "HostActions");
    assert_eq!(host.status, ConditionStatus::False);
    assert_eq!(
        host.message,
        format!(
            "node-b has {} MiB of memory left, and {I1} needs {GUEST_MIB} MiB",
            GUEST_MIB - 1
        )
    );
    cell.source.resync().await;
    assert!(cell.source_vmm.is_running(I1));

    // And it does as soon as there is.
    holds(2 * GUEST_MIB);
    cell.destination.resync().await;
    assert!(cell.destination_vmm.is_receiving(I1));
}

/// Two guests that are asked for at once, and memory for one.
#[tokio::test]
async fn a_destination_counts_the_guests_it_is_already_listening_for() {
    let cell = two_nodes(MigrationStatus::default()).await;
    create_instance(&cell.store, I2, Some(SOURCE), Some(SOURCE), &[]).await;
    cell.source.resync().await;
    create_migration(
        &cell.store,
        M2,
        I2,
        SOURCE,
        DESTINATION,
        MigrationMode::Live,
        MigrationStatus::default(),
    )
    .await;
    cell.destination_vmm
        .set_capacity(machine_of(2 * GUEST_MIB - 1));

    for _ in 0..3 {
        cell.destination_listens().await;
        assert!(cell.destination_vmm.is_receiving(I1));
        assert!(!cell.destination_vmm.is_receiving(I2));
    }

    // The first one is given up, and its memory is there for the second.
    request_delete_migration(&cell.store, M1).await;
    cell.destination_listens().await;
    assert!(cell.destination_vmm.is_receiving(I2));
}

#[tokio::test]
async fn an_agent_restarted_mid_migration_finds_its_own_receiver() {
    // The crate's whole recovery model, applied to the one thing that is
    // expensive to do twice. Nothing about the receiver is remembered in this
    // process — its URL and its liveness are read off the machine — so a
    // successor agent must find it rather than bind a second one, and a source
    // that was already told where to send must still be right.
    let cell = two_nodes(MigrationStatus::default()).await;
    cell.destination_listens().await;
    let published = read_migration(&cell.store, M1).await.status.receiver_url;

    let successor = node_agent(
        cell.store.clone(),
        DESTINATION,
        &cell.destination_vmm,
        &cell.destination_datapath,
    );
    let pass = successor.resync().await;

    assert_eq!(
        pass,
        Pass::default(),
        "the successor redid the work: {pass:?}"
    );
    assert_eq!(
        cell.destination_vmm.count(Fault::PrepareReceiver, I1),
        1,
        "a second receiver was started for one guest"
    );
    assert_eq!(
        read_migration(&cell.store, M1).await.status.receiver_url,
        published,
        "the URL the source was told to use changed underneath it"
    );

    // And the migration still completes, driven by the agent that did not start
    // it.
    cell.source_sends().await;
    assert!(cell.destination_vmm.is_running(I1));
}

#[tokio::test]
async fn a_migration_between_two_other_nodes_is_nobody_elses_business() {
    // A node listing a cell's migrations must act on the two that name it and
    // ignore the rest, or every node in the cell would be preparing receivers
    // for every guest that moves.
    let store = store();
    create_port(&store, PORT_A, "10.0.0.5/24", SOURCE).await;
    create_instance(&store, I1, Some(SOURCE), Some(SOURCE), &[PORT_A]).await;
    create_migration(
        &store,
        M1,
        I1,
        "node-c",
        "node-d",
        MigrationMode::Live,
        MigrationStatus::default(),
    )
    .await;

    let vmm = FakeVmm::new();
    let datapath = FakeDatapath::new();
    let bystander = node_agent(store.clone(), DESTINATION, &vmm, &datapath);

    let pass = bystander.resync().await;

    assert_eq!(pass, Pass::default(), "{pass:?}");
    assert!(!vmm.is_receiving(I1));
    assert_eq!(read_migration(&store, M1).await.status.node, None);
}

/// A cold move: stopped here, started there, and no wire between them.
///
/// This is the mode a fleet of unlike machines runs on. The model has allowed
/// it across processors for a while; the agent refused to perform one at all —
/// "nothing in this build performs one" — so a migration asked for in `Reboot`
/// sat at `PreparingReceiver` for ever while the guest went on running on the
/// source. Found by asking for one between two real machines.
#[tokio::test]
async fn a_cold_move_stops_the_guest_here_and_starts_it_there() {
    let mut cell = two_nodes_in(MigrationMode::Reboot, MigrationStatus::default()).await;

    // The destination opens nothing. There is no memory coming over a wire, and
    // a receiver would hold this node's memory for a transfer that never comes.
    cell.destination_listens().await;
    let m = read_migration(&cell.store, M1).await;
    assert!(
        m.status.receiver_url.is_none() && !m.status.receiver_ready,
        "a cold move opened a receiver: {:?}",
        m.status
    );

    // The source stops it, and lets go by the same path every mode uses.
    cell.source.resync().await;
    assert!(
        !cell.source_vmm.is_running(I1),
        "the guest is still running on the source"
    );
    let instance = read_instance(&cell.store, I1).await;
    assert_eq!(
        instance.status.node, None,
        "the source did not let go, so nothing can ever pick it up"
    );

    // The controller moves the assignment once the source has let go — the same
    // step every mode goes through, and the only thing that tells the
    // destination the guest is its to run. Done here by hand because these are
    // two agents and no controller.
    let mut next = read_instance(&cell.store, I1).await;
    next.spec.node = Some(DESTINATION.to_string());
    next.meta.generation += 1;
    instances(&cell.store)
        .update(
            &next,
            &velstra_cloud_model::access::Writer::controller("test"),
        )
        .await
        .unwrap();

    // And now the destination runs it, from the same disk, as a fresh boot.
    cell.destination.resync().await;
    cell.destination.resync().await;
    assert!(
        cell.destination_vmm.is_running(I1),
        "the destination never started the guest a cold move exists to hand it"
    );
    let landed = read_instance(&cell.store, I1).await;
    assert_eq!(landed.status.node.as_deref(), Some(DESTINATION));
    assert_eq!(landed.status.state, InstanceState::Running);

    // Arrival alone is not enough to discard the source copy: the receipt is
    // what distinguishes a completed move from one that still needs rollback.
    // There is such a copy where each node has disks of its own.
    cell.source = Agent::new(
        cell.store.clone(),
        AgentConfig::new(SOURCE, REGION, CELL),
        std::sync::Arc::new(cell.source_vmm.clone()),
        std::sync::Arc::new(cell.source_datapath.clone()),
    );
    let mut completed = read_migration(&cell.store, M1).await;
    cell.source_vmm.has_sent(I1, &completed.meta.uid);
    completed.status.completed_at = None;
    migrations(&cell.store)
        .update(
            &completed,
            &velstra_cloud_model::access::Writer::agent(DESTINATION),
        )
        .await
        .unwrap();
    assert!(has_disk(&cell.source_vmm, I1).await);
    cell.source.resync().await;
    assert!(has_disk(&cell.source_vmm, I1).await);
    let mut completed = read_migration(&cell.store, M1).await;
    completed.status.completed_at = Some(velstra_cloud_model::meta::Timestamp::now());
    migrations(&cell.store)
        .update(
            &completed,
            &velstra_cloud_model::access::Writer::agent(DESTINATION),
        )
        .await
        .unwrap();
    cell.source.resync().await;
    assert!(!has_disk(&cell.source_vmm, I1).await);
    assert!(cell.destination_vmm.is_running(I1));
}

/// Its hypervisor stops answering a moment before its process ends. A node that
/// asked for that waits for the end and does not take it for a failure, which it
/// would mend by starting the guest again.
#[tokio::test]
async fn a_guest_that_goes_down_for_a_cold_move_is_not_started_again() {
    let cell = two_nodes_in(MigrationMode::Reboot, MigrationStatus::default()).await;
    cell.destination_listens().await;
    let boots = cell.source_vmm.boots(I1);
    cell.source_vmm.deafen(I1);
    cell.source.resync().await;
    cell.source_vmm.silence(I1);
    for _ in 0..3 {
        cell.source.resync().await;
        assert_eq!(cell.source_vmm.boots(I1), boots);
        assert!(!cell.source_vmm.was_killed(I1));
        let owner = read_instance(&cell.store, I1).await.status.node;
        assert_eq!(owner.as_deref(), Some(SOURCE));
    }

    cell.source_vmm.vanish(I1);
    cell.source.resync().await;
    assert_eq!(read_instance(&cell.store, I1).await.status.node, None);
    assert_eq!(cell.source_vmm.boots(I1), boots);
}

/// An error in place of an answer says no more of its end than silence does, whether
/// the guest was asked to stop already or not.
#[tokio::test]
async fn a_guest_is_not_handed_over_while_its_hypervisor_gives_no_clear_answer() {
    for was_asked in [true, false] {
        let cell = two_nodes_in(MigrationMode::Reboot, MigrationStatus::default()).await;
        cell.destination_listens().await;
        cell.source_vmm.deafen(I1);
        if was_asked {
            cell.source.resync().await;
        }
        cell.source_vmm.answers_unclearly(I1, true);
        cell.source.resync().await;
        assert!(!cell.source_vmm.was_killed(I1), "asked: {was_asked}");
        let owner = read_instance(&cell.store, I1).await.status.node;
        assert_eq!(owner.as_deref(), Some(SOURCE), "asked: {was_asked}");

        cell.source_vmm.answers_unclearly(I1, false);
        cell.source.resync().await;
        cell.source_vmm.vanish(I1);
        cell.source.resync().await;
        assert_eq!(read_instance(&cell.store, I1).await.status.node, None);
    }
}

/// The same when its process has ended by the time the node looks, and only what
/// it left behind is found.
#[tokio::test]
async fn a_guest_that_went_down_for_a_cold_move_is_handed_over() {
    let cell = two_nodes_in(MigrationMode::Reboot, MigrationStatus::default()).await;
    cell.destination_listens().await;
    let boots = cell.source_vmm.boots(I1);
    cell.source_vmm.deafen(I1);
    cell.source.resync().await;
    cell.source_vmm.crash(I1);
    cell.source.resync().await;
    assert_eq!(cell.source_vmm.boots(I1), boots);
    assert_eq!(read_instance(&cell.store, I1).await.status.node, None);
}

/// The addresses are those of this machine's slots. Taken along, they would be other
/// devices on the next one, or none.
#[tokio::test]
async fn a_guest_does_not_take_its_devices_addresses_along() {
    let cell = two_nodes_in(MigrationMode::Reboot, MigrationStatus::default()).await;
    let mut guest = read_instance(&cell.store, I1).await;
    guest.status.devices = vec!["0000:01:00.0".into()];
    let here = velstra_cloud_model::access::Writer::agent(SOURCE);
    instances(&cell.store).update(&guest, &here).await.unwrap();

    cell.destination_listens().await;
    cell.source.resync().await;
    let guest = read_instance(&cell.store, I1).await;
    assert_eq!(guest.status.node, None, "it was let go");
    assert_eq!(guest.status.devices, Vec::<String>::new());
}

/// The source stops nothing before the destination has said that it takes the guest,
/// and a destination that says nothing has not said so.
#[tokio::test]
async fn a_cold_move_does_not_stop_the_guest_before_the_destination_takes_it() {
    let cell = two_nodes_in(MigrationMode::Reboot, MigrationStatus::default()).await;
    for _ in 0..3 {
        cell.source.resync().await;
    }
    assert!(cell.source_vmm.is_running(I1), "nobody had answered");

    cell.destination_vmm.set_capacity(machine_of(GUEST_MIB - 1));
    cell.destination_listens().await;
    cell.source.resync().await;
    assert!(cell.source_vmm.is_running(I1), "the answer was no");
    let migration = read_migration(&cell.store, M1).await;
    let said = condition(&migration.status.conditions, TAKES_THE_GUEST);
    assert_eq!(said.status, ConditionStatus::False);
    assert!(said.message.contains("MiB of memory left"), "{said:?}");

    cell.destination_vmm.set_capacity(machine_of(GUEST_MIB));
    cell.destination.resync().await;
    assert!(
        cell.destination_datapath.is_programmed(PORT_A),
        "the guest would start without its wire"
    );
    cell.source.resync().await;
    assert!(!cell.source_vmm.is_running(I1));
    assert_eq!(read_instance(&cell.store, I1).await.status.node, None);
}

/// The destination cannot set up the guest's wire, and says so before the source stops
/// anything.
#[tokio::test]
async fn a_cold_move_waits_for_a_destination_that_can_set_up_its_ports() {
    let cell = two_nodes_in(MigrationMode::Reboot, MigrationStatus::default()).await;
    cell.destination_datapath
        .fail(PORT_A, "no room for this port");
    for _ in 0..3 {
        cell.destination.resync().await;
        cell.source.resync().await;
    }
    assert!(cell.source_vmm.is_running(I1));
    let migration = read_migration(&cell.store, M1).await;
    let said = condition(&migration.status.conditions, TAKES_THE_GUEST);
    assert_eq!(said.status, ConditionStatus::False);
    assert!(said.message.contains("no room for this port"), "{said:?}");

    cell.destination_datapath.heal(PORT_A);
    cell.destination.resync().await;
    cell.source.resync().await;
    assert_eq!(read_instance(&cell.store, I1).await.status.node, None);
}

/// While the destination has not taken it, the guest is the source's as before, whatever
/// it went down for: shut down by its owner, crashed, or gone with the machine.
#[tokio::test]
async fn a_guest_that_goes_down_before_the_answer_stays_with_its_source() {
    for has_said_no in [false, true] {
        for how in ["stopped", "crashed", "vanished"] {
            let cell = two_nodes_in(MigrationMode::Reboot, MigrationStatus::default()).await;
            if has_said_no {
                cell.destination_vmm.set_capacity(machine_of(GUEST_MIB - 1));
                cell.destination_listens().await;
            }
            match how {
                "stopped" => stop_instance(&cell.store, I1).await,
                "crashed" => cell.source_vmm.crash(I1),
                _ => cell.source_vmm.vanish(I1),
            }
            let case = format!("{how}, has said no: {has_said_no}");
            for _ in 0..3 {
                cell.source.resync().await;
                let guest = read_instance(&cell.store, I1).await;
                assert_eq!(guest.status.node.as_deref(), Some(SOURCE), "{case}");
            }
            let comes_back = how != "stopped";
            assert_eq!(cell.source_vmm.is_running(I1), comes_back, "{case}");
            assert!(!cell.source_vmm.was_killed(I1), "{case}");
            assert!(cell.source_datapath.is_programmed(PORT_A), "{case}");
        }
    }
}

/// A guest that is wanted stopped moves like any other, and has arrived when the
/// destination has it.
#[tokio::test]
async fn a_stopped_guest_can_be_moved() {
    let cell = two_nodes_in(MigrationMode::Reboot, MigrationStatus::default()).await;
    stop_instance(&cell.store, I1).await;
    cell.source.resync().await;
    assert!(!cell.source_vmm.is_running(I1));

    cell.destination_listens().await;
    cell.source.resync().await;
    assert_eq!(read_instance(&cell.store, I1).await.status.node, None);
    reassign_instance(&cell.store, I1, DESTINATION).await;
    for _ in 0..3 {
        cell.destination.resync().await;
    }
    let guest = read_instance(&cell.store, I1).await;
    assert_eq!(guest.status.node.as_deref(), Some(DESTINATION));
    assert_eq!(guest.status.state, InstanceState::Stopped);
    assert!(!cell.destination_vmm.is_running(I1));
    let migration = read_migration(&cell.store, M1).await;
    let is_there = has_disk(&cell.destination_vmm, I1).await;
    assert_eq!(migration.status.completed_at.is_some(), is_there);
}

/// A guest its source cannot start leaves it, once somebody takes it.
#[tokio::test]
async fn a_guest_that_does_not_run_on_its_source_goes_where_it_is_taken() {
    let cell = two_nodes_in(MigrationMode::Reboot, MigrationStatus::default()).await;
    cell.source_vmm.crash(I1);
    cell.source_vmm.refuse_to_start(Some("this machine cannot"));
    cell.source.resync().await;
    let guest = read_instance(&cell.store, I1).await;
    assert_eq!(guest.status.node.as_deref(), Some(SOURCE));

    cell.destination_listens().await;
    cell.source.resync().await;
    assert_eq!(read_instance(&cell.store, I1).await.status.node, None);
    reassign_instance(&cell.store, I1, DESTINATION).await;
    for _ in 0..2 {
        cell.destination.resync().await;
    }
    assert!(cell.destination_vmm.is_running(I1));
}

/// The source goes by the yes as soon as it has stopped the guest: its disk is on the way.
/// A destination that runs out of room in between keeps its word.
#[tokio::test]
async fn a_yes_is_not_taken_back_once_the_guest_is_down() {
    let cell = two_nodes_in(MigrationMode::Reboot, MigrationStatus::default()).await;
    cell.destination_listens().await;
    cell.destination_vmm.set_capacity(machine_of(GUEST_MIB - 1));
    // It still runs there, and nothing has been promised to anybody who is down.
    cell.destination.resync().await;
    assert!(!is_accepted(&read_migration(&cell.store, M1).await));

    cell.destination_vmm.set_capacity(machine_of(GUEST_MIB));
    cell.destination.resync().await;
    let mut guest = read_instance(&cell.store, I1).await;
    guest.status.state = InstanceState::Stopped;
    let who = velstra_cloud_model::access::Writer::agent(SOURCE);
    instances(&cell.store).update(&guest, &who).await.unwrap();
    cell.destination_vmm.set_capacity(machine_of(GUEST_MIB - 1));
    cell.destination.resync().await;
    assert!(is_accepted(&read_migration(&cell.store, M1).await));
}

/// A guest this node has said it takes is not here yet, and nothing on the machine
/// shows it. Its memory is not offered to the next one, of either kind of move.
#[tokio::test]
async fn a_destination_counts_the_guests_it_has_said_it_takes() {
    for second in [MigrationMode::Reboot, MigrationMode::Live] {
        let cell = two_nodes_in(MigrationMode::Reboot, MigrationStatus::default()).await;
        create_instance(&cell.store, I2, Some(SOURCE), Some(SOURCE), &[]).await;
        cell.source.resync().await;
        let status = MigrationStatus::default();
        create_migration(&cell.store, M2, I2, SOURCE, DESTINATION, second, status).await;
        cell.destination_vmm
            .set_capacity(machine_of(2 * GUEST_MIB - 1));
        for _ in 0..3 {
            cell.destination_listens().await;
            let first = read_migration(&cell.store, M1).await;
            assert!(is_accepted(&first), "{:?}", first.status);
            let second = read_migration(&cell.store, M2).await;
            assert!(!is_accepted(&second), "{:?}", second.status);
            assert!(!cell.destination_vmm.is_receiving(I2));
        }
    }
}

/// The destination does not start it while the source still has it.
///
/// The whole two-copies invariant, in the one mode where the destination starts
/// the guest itself rather than receiving it. Nothing hands the destination a
/// go-ahead: it is that the instance is not its own until the source has let go,
/// and the source does not let go while the guest is running there.
#[tokio::test]
async fn a_cold_move_does_not_start_a_second_copy_while_the_source_still_has_one() {
    let cell = two_nodes_in(MigrationMode::Reboot, MigrationStatus::default()).await;

    // The destination passes as often as it likes, and the source has not run.
    for _ in 0..4 {
        cell.destination.resync().await;
    }
    assert!(
        cell.source_vmm.is_running(I1),
        "the source lost the guest to nobody"
    );
    assert!(
        !cell.destination_vmm.is_running(I1),
        "the destination started a second copy of a guest that is still running on the source"
    );
    let instance = read_instance(&cell.store, I1).await;
    assert_eq!(instance.status.node.as_deref(), Some(SOURCE));
}

/// Abandoning a cold move leaves the guest where it was, stopped, and says so.
///
/// A cold move is the one mode where the source stops the guest before it runs
/// anywhere else, so "abandoned" has to mean the guest is the source's
/// again — not a guest nobody is running.
#[tokio::test]
async fn a_cold_move_that_is_abandoned_leaves_the_guest_to_the_source() {
    let cell = two_nodes_in(MigrationMode::Reboot, MigrationStatus::default()).await;
    cell.destination_listens().await;
    cell.source.resync().await;
    assert!(!cell.source_vmm.is_running(I1));

    request_delete_migration(&cell.store, M1).await;

    // With nothing holding it back, the source runs it again — it is still what
    // the instance asks for, and this node is still the one that has it.
    cell.source.resync().await;
    cell.source.resync().await;
    assert!(
        cell.source_vmm.is_running(I1),
        "an abandoned cold move left a guest nobody is running"
    );
}

/// The power button is a request, and it is not pressed on every pass.
///
/// `stop` is ACPI. Level-triggered and unguarded, a cold move pressed it seven
/// times in three seconds on a real machine while the guest wound down — and a
/// guest that ignores the button would have been asked four times a second for
/// as long as the migration stayed open.
///
/// So: asked, then waited for. And when the wait is over, the honest end is
/// to take the guest down — a node that cannot finish a handover is a node that
/// never drains.
#[tokio::test]
async fn a_guest_that_ignores_the_power_button_is_asked_once_and_then_taken_down() {
    let cell = two_nodes_in(MigrationMode::Reboot, MigrationStatus::default()).await;
    cell.destination_listens().await;
    cell.source_vmm.deafen(I1);

    // Several passes, and the guest goes on running: it was asked and it is
    // being waited for, not asked again.
    for _ in 0..5 {
        cell.source.resync().await;
    }
    assert!(
        cell.source_vmm.is_running(I1),
        "the deaf guest went down by itself"
    );
    assert!(
        !cell.source_vmm.was_killed(I1),
        "the wait was never given: the guest's plug was pulled straight away"
    );
    assert_eq!(cell.source_vmm.count(Fault::Stop, I1), 1);

    // The migration's own timeout is what the wait is measured against, and
    // this cell's is zero — so the very next pass is past it.
    let mut m = read_migration(&cell.store, M1).await;
    m.spec.timeout_s = 0;
    m.meta.generation += 1;
    migrations(&cell.store)
        .update(&m, &velstra_cloud_model::access::Writer::controller("test"))
        .await
        .unwrap();

    cell.source.resync().await;
    assert!(
        cell.source_vmm.was_killed(I1),
        "a guest that never answers the power button held the move open for ever"
    );
    assert!(!cell.source_vmm.is_running(I1));
}

/// What was asked of a guest for one move says nothing about the next one: moved
/// away, back, and away again, it is asked again and has its time again.
#[tokio::test]
async fn a_guest_that_is_moved_a_second_time_is_asked_again() {
    let cell = two_nodes_in(MigrationMode::Reboot, MigrationStatus::default()).await;
    cell.destination_listens().await;
    cell.source.resync().await;
    // It goes down at once, and this node does not look again before it has arrived.
    assert!(!cell.source_vmm.is_running(I1));
    reassign_instance(&cell.store, I1, DESTINATION).await;
    for _ in 0..3 {
        cell.destination.resync().await;
    }
    assert!(cell.destination_vmm.is_running(I1));
    let first = read_migration(&cell.store, M1).await;
    assert!(first.status.completed_at.is_some(), "{:?}", first.status);

    let (back, again) = ("projects/p1/migrations/back", "projects/p1/migrations/m2");
    let cold = MigrationMode::Reboot;
    let new = MigrationStatus::default;
    create_migration(&cell.store, back, I1, DESTINATION, SOURCE, cold, new()).await;
    cell.source.resync().await;
    cell.source.resync().await;
    cell.destination.resync().await;
    cell.destination.resync().await;
    reassign_instance(&cell.store, I1, SOURCE).await;
    for _ in 0..3 {
        cell.source.resync().await;
    }
    assert!(cell.source_vmm.is_running(I1));

    // It does not go at once, so what is done to it can be seen.
    cell.source_vmm.deafen(I1);
    let before = cell.source_vmm.count(Fault::Stop, I1);
    create_migration(&cell.store, again, I1, SOURCE, DESTINATION, cold, new()).await;
    cell.destination_listens().await;
    cell.source.resync().await;
    cell.source.resync().await;
    assert_eq!(cell.source_vmm.count(Fault::Stop, I1), before + 1);
    assert!(cell.source_vmm.is_running(I1), "it was not given its time");
}

/// A button that could not be pressed is tried again with the next pass.
#[tokio::test]
async fn a_guest_that_could_not_be_asked_is_asked_again() {
    let cell = two_nodes_in(MigrationMode::Reboot, MigrationStatus::default()).await;
    cell.destination_listens().await;
    cell.source_vmm.fail(Fault::Stop, I1, "the monitor is busy");
    cell.source.resync().await;
    assert!(cell.source_vmm.is_running(I1));
    cell.source_vmm.heal(Fault::Stop, I1);
    cell.source.resync().await;
    assert!(!cell.source_vmm.is_running(I1));
}

/// After a cold move the source's half of the wire goes too.
///
/// Found live as a write ping-pong: the guest moved, the source kept its tap,
/// the port went on saying `node=<source>`, and the node actually running the
/// guest politely refused to claim a port another machine spoke for. Eight
/// store writes a second on an idle cell — the traffic class that filled
/// etcd's quota.
#[tokio::test]
async fn a_cold_move_takes_the_sources_tap_and_hands_the_port_over() {
    let cell = two_nodes_in(MigrationMode::Reboot, MigrationStatus::default()).await;
    // The source carries the wire while it runs the guest.
    assert!(cell.source_datapath.is_programmed(PORT_A));

    // The move: destination takes it, source stops and lets go, controller reassigns,
    // destination runs.
    cell.destination_listens().await;
    cell.source.resync().await;
    let mut next = read_instance(&cell.store, I1).await;
    next.spec.node = Some(DESTINATION.to_string());
    next.meta.generation += 1;
    instances(&cell.store)
        .update(
            &next,
            &velstra_cloud_model::access::Writer::controller("test"),
        )
        .await
        .unwrap();
    cell.destination.resync().await;
    cell.destination.resync().await;
    assert!(cell.destination_vmm.is_running(I1));

    // Ownership moved, so the source must release the address even while the
    // completed migration remains available as history.
    cell.source.resync().await;
    assert!(
        !cell.source_datapath.is_programmed(PORT_A),
        "the source retained the address after handing the guest over"
    );

    // The record removed, the guest stops concerning the source — and the tap
    // goes, and the port is let go of rather than re-claimed.
    request_delete_migration(&cell.store, M1).await;
    cell.source.resync().await;
    cell.source.resync().await;
    assert!(
        !cell.source_datapath.is_programmed(PORT_A),
        "the source kept a tap for a guest that lives elsewhere"
    );
    let port = read_port(&cell.store, PORT_A).await;
    assert_ne!(
        port.status.node.as_deref(),
        Some(SOURCE),
        "the source still speaks for the port"
    );

    // The port controller's half, played by hand here (it has its own tests):
    // the guest's status now names the destination, so the assignment follows.
    let mut reassigned = read_port(&cell.store, PORT_A).await;
    reassigned.spec.node = Some(DESTINATION.to_string());
    reassigned.meta.generation += 1;
    ports(&cell.store)
        .update(
            &reassigned,
            &velstra_cloud_model::access::Writer::controller("test"),
        )
        .await
        .unwrap();

    // And the destination claims and carries it on its next pass.
    cell.destination.resync().await;
    cell.destination.resync().await;
    let port = read_port(&cell.store, PORT_A).await;
    assert_eq!(
        port.status.node.as_deref(),
        Some(DESTINATION),
        "{:?}",
        port.status
    );
    assert!(port.status.programmed, "{:?}", port.status);
}

#[tokio::test]
async fn a_missing_local_disk_never_releases_the_source() {
    use std::{collections::BTreeMap, sync::Arc};

    use velstra_cloud_nodeagent::{
        AgentConfig,
        disk_transfer::{Config, Peer},
    };
    let mut cell = two_nodes_in(MigrationMode::Reboot, MigrationStatus::default()).await;
    let mut config = AgentConfig::new(SOURCE, REGION, CELL);
    config.disk_transfer = Some(Config {
        identity_file: "/nonexistent/migration-key".into(),
        known_hosts_file: "/nonexistent/known-hosts".into(),
        peers: BTreeMap::from([(
            DESTINATION.into(),
            Peer {
                host: "127.0.0.1".into(),
                user: "migration".into(),
                run_dir: "/tmp/unused".into(),
            },
        )]),
    });
    cell.source = Agent::new(
        cell.store.clone(),
        config,
        Arc::new(cell.source_vmm.clone()),
        Arc::new(cell.source_datapath.clone()),
    );
    cell.destination_listens().await;
    for _ in 0..3 {
        cell.source.resync().await;
    }
    let instance = read_instance(&cell.store, I1).await;
    assert_eq!(instance.status.node.as_deref(), Some(SOURCE));
    assert!(!cell.destination_vmm.is_running(I1));
    assert!(
        instance
            .status
            .conditions
            .iter()
            .any(|c| c.message.contains("local root disk is missing"))
    );
}

/// Between looking at a receiver and ending it, the guest can arrive in it. A
/// hypervisor that is still there afterwards and says nothing may be running it,
/// and it is the only copy.
#[tokio::test]
async fn a_guest_that_arrives_while_its_receiver_is_closed_is_not_ended() {
    let cell = two_nodes(MigrationStatus::default()).await;
    cell.destination_listens().await;
    request_delete_migration(&cell.store, M1).await;
    cell.destination_vmm.arrive_while_it_is_closed(I1);
    for _ in 0..3 {
        cell.destination.resync().await;
    }
    assert!(
        !cell.destination_vmm.was_killed(I1),
        "it was ended on a guess"
    );
    let migration = read_migration(&cell.store, M1).await;
    let host = condition(&migration.status.conditions, "HostActions");
    assert_ne!(
        migration.status.receiver_state,
        velstra_cloud_model::handover::ReceiverState::Closed,
        "{host:?}"
    );

    cell.destination_vmm.hear(I1);
    cell.destination.resync().await;
    let migration = read_migration(&cell.store, M1).await;
    assert_eq!(
        migration.status.receiver_state,
        velstra_cloud_model::handover::ReceiverState::Holding
    );
}

/// Killing it would forget how often it has failed, and the next one would be made
/// on every pass.
#[tokio::test]
async fn a_receiver_that_died_is_taken_down_and_not_killed() {
    let cell = two_nodes(MigrationStatus::default()).await;
    cell.destination_listens().await;
    cell.destination_vmm.kill_receiver(I1);
    cell.destination.resync().await;
    assert!(!cell.destination_vmm.was_killed(I1));
    assert!(cell.destination_vmm.is_receiving(I1));
    let migration = read_migration(&cell.store, M1).await;
    assert!(migration.status.receiver_ready);
}

/// A guest that failed here earlier has left something in the name the new one needs.
#[tokio::test]
async fn what_an_earlier_guest_left_makes_way_for_a_receiver() {
    let cell = two_nodes(MigrationStatus::default()).await;
    cell.destination_vmm.start_detached(I1);
    cell.destination_vmm.crash(I1);
    cell.destination_listens().await;
    assert!(cell.destination_vmm.was_killed(I1));
    assert!(cell.destination_vmm.is_receiving(I1));
}

/// A cell whose destination has a hypervisor of the guest from before, which runs and
/// answers nothing. Both nodes have looked at the migration.
async fn a_silent_one_is_at_the_destination() -> Cell {
    let cell = two_nodes(MigrationStatus::default()).await;
    cell.destination_vmm.start_detached(I1);
    cell.destination_vmm.silence(I1);
    for _ in 0..3 {
        cell.destination.resync().await;
        cell.source.resync().await;
    }
    cell
}

/// It is not ended, because a guest may be in it. Whoever reads the migration learns
/// where it is and what to do, and the guest runs on.
#[tokio::test]
async fn a_migration_says_that_a_hypervisor_at_its_destination_does_not_answer() {
    let cell = a_silent_one_is_at_the_destination().await;
    let read = || read_migration(&cell.store, M1);
    let migration = read().await;
    let instance = read_instance(&cell.store, I1).await;
    let said = condition(&migration.status.conditions, "HostActions").clone();
    assert_eq!(said.status, ConditionStatus::False);
    let units = "velstra-*-projects_p1_instances_i1.service";
    for part in ["does not answer", DESTINATION, SOURCE, units, "delete"] {
        assert!(said.message.contains(part), "{part}: {}", said.message);
    }
    for age_s in [1, 1_000_000] {
        let moved = migration_condition(&migration, Some(&instance), age_s);
        assert!(moved.message.contains(&said.message), "{moved:?}");
    }

    assert!(!cell.destination_vmm.was_killed(I1));
    assert!(migration.status.receiver_url.is_none() && !migration.status.receiver_ready);
    assert_eq!(cell.source_vmm.count(Fault::Send, I1), 0);
    assert!(cell.source_vmm.is_running(I1));
    assert_eq!(instance.status.state, InstanceState::Running);
    // Its project reads the guest, and is not told of any of this there.
    let status = serde_json::to_string(&instance.status).unwrap();
    assert!(!status.contains(DESTINATION), "{status}");

    // Once it has been ended the move goes on by itself.
    cell.destination_vmm.kill_hypervisor(I1);
    cell.destination_listens().await;
    let migration = read().await;
    assert!(migration.status.receiver_ready);
    let said = condition(&migration.status.conditions, "HostActions");
    assert_eq!(said.status, ConditionStatus::True, "{said:?}");
}

#[tokio::test]
async fn a_migration_is_cancelled_beside_a_hypervisor_that_does_not_answer() {
    let cell = a_silent_one_is_at_the_destination().await;
    request_delete_migration(&cell.store, M1).await;
    for _ in 0..2 {
        cell.source.resync().await;
        cell.destination.resync().await;
    }
    let migration = read_migration(&cell.store, M1).await;
    let instance = read_instance(&cell.store, I1).await;
    assert!(may_forget(&migration, Some(&instance)), "{migration:?}");
    assert!(cell.source_vmm.is_running(I1));
    assert_eq!(instance.status.node.as_deref(), Some(SOURCE));
    assert!(!cell.destination_vmm.was_killed(I1));

    // Nor is it ended once the migration is gone.
    let test = velstra_cloud_model::Writer::controller("test");
    let revision = migration.meta.revision;
    let all = migrations(&cell.store);
    all.delete(M1, revision, &test).await.unwrap();
    for _ in 0..2 {
        cell.destination.resync().await;
        cell.source.resync().await;
    }
    assert!(cell.source_vmm.is_running(I1));
    assert!(!cell.destination_vmm.was_killed(I1));
}

/// The two nodes' clocks are apart. What is still on the wire gets its time to
/// load by the clock of the node it loads on.
#[tokio::test]
async fn a_receiver_is_not_ended_early_because_two_clocks_are_apart() {
    use velstra_cloud_model::{
        handover::{GuestTransfer, LAST_BYTES_GRACE_MS, TransferState},
        meta::Timestamp,
    };
    let cell = two_nodes(MigrationStatus::default()).await;
    cell.destination_listens().await;
    cell.source_vmm.stall(I1);
    cell.source_sends().await;
    assert!(cell.source_vmm.is_sending(I1));

    let mut instance = read_instance(&cell.store, I1).await;
    instance.status.transfer = Some(GuestTransfer {
        migration: read_migration(&cell.store, M1).await.meta.uid,
        state: TransferState::Gone,
        since: Timestamp(Timestamp::now().0 - 10 * LAST_BYTES_GRACE_MS),
    });
    instances(&cell.store)
        .update(
            &instance,
            &velstra_cloud_model::access::Writer::agent(SOURCE),
        )
        .await
        .unwrap();
    for _ in 0..3 {
        cell.destination.resync().await;
    }
    assert!(
        !cell.destination_vmm.was_killed(I1),
        "ended by the source's clock"
    );

    cell.destination
        .pretend_it_was_asked(std::time::Duration::from_millis(LAST_BYTES_GRACE_MS));
    cell.destination.resync().await;
    assert!(cell.destination_vmm.was_killed(I1), "it waits for ever");
}

/// A guest takes its open disks along by their places, so one that has a disk
/// open where none of its volumes is stays where it is.
#[tokio::test]
async fn a_guest_with_a_disk_at_another_place_is_not_sent() {
    let cell = two_nodes(MigrationStatus::default()).await;
    cell.source_vmm.has_open(
        I1,
        OpenDisk {
            volume: Some("projects/p1/volumes/data".into()),
            place: "/srv/pool/projects~p2~volumes~data.qcow2".into(),
        },
    );
    cell.destination_listens().await;
    assert!(cell.destination_vmm.is_receiving(I1));
    cell.source.resync().await;

    assert_eq!(cell.source_vmm.count(Fault::Send, I1), 0);
    assert!(cell.source_vmm.is_running(I1));
    let guest = read_instance(&cell.store, I1).await;
    let why = condition(&guest.status.conditions, "HostActions");
    assert_eq!(why.status, ConditionStatus::False);
    assert!(why.message.contains("projects/p1/volumes/data"), "{why:?}");
}

/// It would not arrive, and stand still on its node after everything was sent.
#[tokio::test]
async fn a_guest_is_not_sent_without_the_volumes_that_are_attached_to_it() {
    let volume = "projects/p1/volumes/data";
    for leaves_them_behind in [true, false] {
        let cell = two_nodes(MigrationStatus::default()).await;
        cell.source_vmm.receives_with_volumes(leaves_them_behind);
        let own = OpenDisk {
            volume: Some(volume.into()),
            place: "/srv/pool/projects~p1~volumes~data.qcow2".into(),
        };
        cell.source_vmm.has_open(I1, own);
        cell.destination_listens().await;
        cell.source.resync().await;
        cell.source.resync().await;
        let sent = cell.source_vmm.count(Fault::Send, I1);
        assert_eq!(sent == 0, leaves_them_behind);
        if leaves_them_behind {
            assert!(cell.source_vmm.is_running(I1));
            let guest = read_instance(&cell.store, I1).await;
            let why = condition(&guest.status.conditions, "HostActions");
            assert!(why.message.contains(volume), "{why:?}");
        }
    }
}

/// The receiver has every volume the guest has, plugged in the same way, and is not
/// ready before their limits are set. When an attachment is changed or goes, it is
/// ended before anything is sent.
#[tokio::test]
async fn a_receiver_is_ready_with_the_volumes_and_the_limits_of_the_guest() {
    const DATA: &str = "projects/p1/volumes/data";
    const LOGS: &str = "projects/p1/volumes/logs";
    let limits = velstra_cloud_model::throttle::Limits {
        iops: 77,
        read_mibps: 5,
        write_mibps: 3,
    };
    let test = velstra_cloud_model::Writer::controller("test");
    let cell = two_nodes(MigrationStatus::default()).await;
    let (source, destination) = (&cell.source_vmm, &cell.destination_vmm);
    source.receives_with_volumes(true);
    destination.receives_with_volumes(true);
    let name = |volume: &str| volume.replace("volumes", "attachments");
    for volume in [DATA, LOGS] {
        create_attachment(&cell.store, &name(volume), volume, I1, SOURCE).await;
    }
    let mut data = read_attachment(&cell.store, &name(DATA)).await;
    data.spec.limits = limits;
    data.meta.generation += 1;
    let all = attachments(&cell.store);
    all.update(&data, &test).await.unwrap();

    // They are plugged in, and the hypervisor chose otherwise than an agent would.
    cell.source.resync().await;
    source.is_plugged_in_with(DATA, "logical_block_size", "4096");
    cell.source.resync().await;

    destination.fail(Fault::LimitReceived, DATA, "not now");
    cell.destination_listens().await;
    let moving = read_migration(&cell.store, M1).await;
    assert!(destination.is_receiving(I1), "{:?}", moving.status);
    assert!(!moving.status.receiver_ready);
    let why = condition(&moving.status.conditions, "HostActions");
    assert!(why.message.contains("limits"), "{why:?}");
    destination.heal(Fault::LimitReceived, DATA);
    cell.destination.resync().await;
    assert!(read_migration(&cell.store, M1).await.status.receiver_ready);
    let received = destination.received(I1);
    assert_eq!(received.len(), 2);
    assert_eq!(received[DATA].limits, limits);
    assert_eq!(received[DATA].device_options["logical_block_size"], "4096");

    // The source looks first, and sees another device than the receiver has.
    source.is_plugged_in_with(DATA, "serial", "another");
    cell.source_sends().await;
    assert_eq!(source.count(Fault::Send, I1), 0);
    let guest = read_instance(&cell.store, I1).await;
    let why = condition(&guest.status.conditions, "HostActions");
    assert!(why.message.contains("its serial is another"), "{why:?}");
    cell.destination_listens().await;
    assert_eq!(
        destination.received(I1)[DATA].device_options["serial"],
        "another"
    );

    // One is on its way out: neither node goes on before it is closed.
    let mut logs = read_attachment(&cell.store, &name(LOGS)).await;
    logs.meta.deleted_at = Some(velstra_cloud_model::meta::Timestamp::now());
    all.update(&logs, &test).await.unwrap();
    cell.source_sends().await;
    assert_eq!(source.count(Fault::Send, I1), 0);
    cell.destination.resync().await;
    let moving = read_migration(&cell.store, M1).await;
    assert!(!moving.status.receiver_ready);
    let logs = read_attachment(&cell.store, &name(LOGS)).await;
    let released = condition(&logs.status.conditions, "Released");
    assert_eq!(released.status, ConditionStatus::True, "{released:?}");
    all.delete(&name(LOGS), logs.meta.revision, &test)
        .await
        .unwrap();

    cell.destination.resync().await;
    cell.destination.resync().await;
    let received = destination.received(I1);
    assert_eq!(received.keys().collect::<Vec<_>>(), [DATA]);

    // The source has written down that it sends. What is changed now changes nothing
    // about the receiver any more.
    cell.source.resync().await;
    let mut data = read_attachment(&cell.store, &name(DATA)).await;
    data.meta.deleted_at = Some(velstra_cloud_model::meta::Timestamp::now());
    data.spec.limits.iops += 1;
    data.meta.generation += 1;
    all.update(&data, &test).await.unwrap();
    let ended = destination.count(Fault::TearDownReceiver, I1);
    cell.destination.resync().await;
    assert_eq!(destination.count(Fault::TearDownReceiver, I1), ended);
    assert!(destination.is_receiving(I1));
    cell.source.resync().await;
    let data = read_attachment(&cell.store, &name(DATA)).await;
    let released = condition(&data.status.conditions, "Released");
    assert_eq!(released.status, ConditionStatus::False, "{released:?}");
    cell.destination.resync().await;
    assert!(destination.is_running(I1));
    assert_eq!(destination.throttle_on(DATA), Some(limits));
}

/// Say on the attachment that only this node reaches the volume.
async fn is_only_on(cell: &Cell, attachment: &str, node: &str) {
    let mut stored = read_attachment(&cell.store, attachment).await;
    stored.spec.only_on = Some(velstra_cloud_model::reach::OnlyOn {
        pool: "pools/local".into(),
        node: node.into(),
    });
    stored.meta.generation += 1;
    let test = velstra_cloud_model::Writer::controller("test");
    let all = attachments(&cell.store);
    all.update(&stored, &test).await.unwrap();
}

/// The other node may have a file of the same name at the same place, and nothing about
/// it says that it is another one. So no receiver is made, nothing is sent and nothing
/// is stopped, whatever the hypervisor does with volumes and also when the volume was
/// attached after the move was asked for.
#[tokio::test]
async fn a_guest_is_not_moved_to_where_its_volume_is_not() {
    const DATA: &str = "projects/p1/volumes/data";
    let name = "projects/p1/attachments/data";
    for mode in [MigrationMode::Live, MigrationMode::Reboot] {
        for goes_with_volumes in [true, false] {
            for is_open in [true, false] {
                let what = format!("{mode:?}, {goes_with_volumes}, {is_open}");
                let cell = two_nodes_in(mode, MigrationStatus::default()).await;
                for vmm in [&cell.source_vmm, &cell.destination_vmm] {
                    vmm.receives_with_volumes(goes_with_volumes);
                }
                create_attachment(&cell.store, name, DATA, I1, SOURCE).await;
                edit_instance(&cell.store, I1, |s| s.volumes = vec![DATA.into()]).await;
                is_only_on(&cell, name, SOURCE).await;
                if is_open {
                    let place = read_attachment(&cell.store, name).await.spec.at;
                    let volume = Some(DATA.into());
                    cell.source_vmm.has_open(I1, OpenDisk { volume, place });
                }
                for _ in 0..3 {
                    cell.source.resync().await;
                    cell.destination_listens().await;
                }
                assert!(!cell.destination_vmm.is_receiving(I1), "{what}");
                assert_eq!(cell.source_vmm.count(Fault::Send, I1), 0, "{what}");
                assert_eq!(cell.source_vmm.count(Fault::Stop, I1), 0, "{what}");
                assert!(cell.source_vmm.is_running(I1), "{what}");
                let guest = read_instance(&cell.store, I1).await;
                assert_eq!(guest.status.node.as_deref(), Some(SOURCE), "{what}");
                let says_why = |conditions: &[velstra_cloud_model::Condition]| {
                    let why = condition(conditions, "HostActions");
                    let names = [DATA, "pools/local", SOURCE, DESTINATION];
                    names.iter().all(|name| why.message.contains(name))
                };
                let said = match mode {
                    MigrationMode::Live => {
                        let moving = read_migration(&cell.store, M1).await;
                        says_why(&moving.status.conditions)
                    }
                    _ => says_why(&guest.status.conditions),
                };
                assert!(said, "{what}: {:?}", guest.status.conditions);
            }
        }
    }
}

/// The receiver was made before that was known, or by an agent that does not ask. The
/// source asks as well, before it sends.
#[tokio::test]
async fn a_source_does_not_send_a_guest_away_from_its_volume() {
    const DATA: &str = "projects/p1/volumes/data";
    let name = "projects/p1/attachments/data";
    for goes_with_volumes in [true, false] {
        for tied in [true, false] {
            let cell = two_nodes(MigrationStatus::default()).await;
            for vmm in [&cell.source_vmm, &cell.destination_vmm] {
                vmm.receives_with_volumes(goes_with_volumes);
            }
            edit_instance(&cell.store, I1, |s| s.volumes = vec![DATA.into()]).await;
            create_attachment(&cell.store, name, DATA, I1, SOURCE).await;
            cell.source.resync().await;
            cell.source.resync().await;
            cell.destination_listens().await;
            assert!(cell.destination_vmm.is_receiving(I1));
            if tied {
                is_only_on(&cell, name, SOURCE).await;
            }
            cell.source_sends().await;
            let sent = cell.source_vmm.count(Fault::Send, I1);
            assert_eq!(sent, usize::from(!tied), "{goes_with_volumes}");
            if tied {
                let guest = read_instance(&cell.store, I1).await;
                let why = condition(&guest.status.conditions, "HostActions");
                assert!(why.message.contains("pools/local"), "{why:?}");
            }
        }
    }
}

/// Nor is a guest started from one.
#[tokio::test]
async fn a_guest_is_not_started_from_a_volume_its_node_does_not_reach() {
    const ROOT: &str = "projects/p1/volumes/root";
    let name = "projects/p1/attachments/i1-root";
    for (reached_by, starts) in [(DESTINATION, false), (SOURCE, true)] {
        let cell = two_nodes(MigrationStatus::default()).await;
        request_delete_migration(&cell.store, M1).await;
        edit_instance(&cell.store, I1, |s| s.boot_volume = ROOT.into()).await;
        create_attachment(&cell.store, name, ROOT, I1, SOURCE).await;
        is_only_on(&cell, name, reached_by).await;
        cell.source_vmm.vanish(I1);
        for _ in 0..3 {
            cell.source.resync().await;
            cell.destination.resync().await;
        }
        assert_eq!(cell.source_vmm.is_running(I1), starts, "{reached_by}");
    }
}

/// Nor does a node open it that has the guest already.
#[tokio::test]
async fn a_node_opens_no_volume_of_a_pool_it_does_not_reach() {
    const DATA: &str = "projects/p1/volumes/data";
    let name = "projects/p1/attachments/data";
    for (reached_by, opens) in [(DESTINATION, false), (SOURCE, true)] {
        let cell = two_nodes(MigrationStatus::default()).await;
        create_attachment(&cell.store, name, DATA, I1, SOURCE).await;
        is_only_on(&cell, name, reached_by).await;
        cell.source.resync().await;
        cell.source.resync().await;
        let count = cell.source_vmm.count(Fault::OpenVolume, DATA);
        assert_eq!(count > 0, opens, "{reached_by}");
        let stored = read_attachment(&cell.store, name).await;
        assert_eq!(stored.status.attached, opens);
        if !opens {
            let why = condition(&stored.status.conditions, "HostActions");
            assert!(why.message.contains("pools/local"), "{why:?}");
        }
    }
}

/// The agent of the source cannot read the migration this time, its hypervisor has ended
/// and the destination has the guest. That the volume is not open here any more is no
/// reason to let go of it: the guest has it.
#[tokio::test]
async fn a_volume_is_not_let_go_of_while_its_guests_move_cannot_be_read() {
    const DATA: &str = "projects/p1/volumes/data";
    let name = "projects/p1/attachments/data";
    let test = velstra_cloud_model::Writer::controller("test");
    let cell = two_nodes(MigrationStatus::default()).await;
    for vmm in [&cell.source_vmm, &cell.destination_vmm] {
        vmm.receives_with_volumes(true);
    }
    create_attachment(&cell.store, name, DATA, I1, SOURCE).await;
    cell.source_sends().await;
    cell.destination_listens().await;
    cell.source_sends().await;
    assert_eq!(cell.source_vmm.count(Fault::Send, I1), 1);

    let mut going = read_attachment(&cell.store, name).await;
    going.meta.deleted_at = Some(velstra_cloud_model::meta::Timestamp::now());
    let all = attachments(&cell.store);
    all.update(&going, &test).await.unwrap();
    let key = velstra_cloud_store::key_for("cell-1", "migrations", M1);
    let stored = cell.store.get(&key).await.unwrap().unwrap();
    let mut unreadable: serde_json::Value = serde_json::from_slice(&stored.value).unwrap();
    unreadable["spec"]["mode"] = "Teleport".into();
    let expect = velstra_cloud_store::Expect::Revision(stored.revision);
    let unreadable = serde_json::to_vec(&unreadable).unwrap();
    cell.store.put(&key, unreadable, expect).await.unwrap();
    cell.source_vmm.vanish(I1);
    for _ in 0..3 {
        cell.source.resync().await;
    }
    let guest = read_instance(&cell.store, I1).await;
    assert_eq!(guest.status.node.as_deref(), Some(SOURCE));
    let kept = read_attachment(&cell.store, name).await;
    assert!(kept.status.attached, "{:?}", kept.status);
    let released = condition(&kept.status.conditions, "Released");
    assert_ne!(released.status, ConditionStatus::True, "{released:?}");
}

/// Its hypervisor does not say which volumes it has. That is not a guest without any.
#[tokio::test]
async fn a_guest_is_not_sent_while_nobody_knows_which_volumes_it_has() {
    let cell = two_nodes(MigrationStatus::default()).await;
    cell.source_vmm.receives_with_volumes(true);
    cell.destination_vmm.receives_with_volumes(true);
    cell.destination_listens().await;
    cell.source_vmm.does_not_say_its_disks(I1, true);
    cell.source_sends().await;
    assert_eq!(cell.source_vmm.count(Fault::Send, I1), 0);
    cell.source_vmm.does_not_say_its_disks(I1, false);
    cell.source_sends().await;
    assert_eq!(cell.source_vmm.count(Fault::Send, I1), 1);
}

/// Nor is it stopped for a cold move, also not while its hypervisor says nothing.
#[tokio::test]
async fn a_guest_with_a_disk_at_another_place_is_not_stopped_for_a_move() {
    let cell = two_nodes_in(MigrationMode::Reboot, MigrationStatus::default()).await;
    let volume = "projects/p1/volumes/data";
    let wrong = OpenDisk {
        volume: Some(volume.into()),
        place: "/srv/pool/projects~p2~volumes~data.qcow2".into(),
    };
    cell.source_vmm.has_open(I1, wrong);
    for is_silent in [false, true] {
        cell.source_vmm.does_not_say_its_disks(I1, is_silent);
        for _ in 0..3 {
            cell.source.resync().await;
            cell.destination.resync().await;
        }
        assert!(cell.source_vmm.is_running(I1), "silent: {is_silent}");
        assert_eq!(cell.source_vmm.count(Fault::Stop, I1), 0);
        let guest = read_instance(&cell.store, I1).await;
        assert_eq!(guest.status.node.as_deref(), Some(SOURCE));
        let why = condition(&guest.status.conditions, "HostActions");
        assert!(why.message.contains(volume), "{why:?}");
    }

    // Nor does it go once it is down: the destination would start it from its volume.
    cell.source_vmm.does_not_say_its_disks(I1, false);
    cell.source_vmm.vanish(I1);
    for _ in 0..3 {
        cell.source.resync().await;
        cell.destination.resync().await;
    }
    let guest = read_instance(&cell.store, I1).await;
    assert_eq!(guest.status.node.as_deref(), Some(SOURCE));
    assert!(!cell.source_vmm.is_running(I1) && !cell.destination_vmm.is_running(I1));

    // Somebody has decided: it is to be stopped.
    edit_instance(&cell.store, I1, |s| s.desired_state = DesiredState::Stopped).await;
    for agent in [
        &cell.source,
        &cell.source,
        &cell.source,
        &cell.destination,
        &cell.destination,
    ] {
        agent.resync().await;
    }
    let guest = read_instance(&cell.store, I1).await;
    assert_eq!(guest.status.node, None, "the move goes on");
}

/// The node a guest moves to opens the disk it boots from, and judges the place
/// like the node that starts one.
#[tokio::test]
async fn a_destination_takes_a_guest_only_with_its_own_boot_volume() {
    const VOLUME: &str = "projects/p1/volumes/root";
    for (image, is_its_own) in [("root", true), ("root-2", false)] {
        let cell = two_nodes(MigrationStatus::default()).await;
        edit_instance(&cell.store, I1, |s| s.boot_volume = VOLUME.into()).await;
        let name = "projects/p1/attachments/i1-root";
        create_attachment(&cell.store, name, VOLUME, I1, SOURCE).await;
        let mut stored = read_attachment(&cell.store, name).await;
        stored.spec.at = format!("rbd:volumes/projects~p1~volumes~{image}");
        stored.meta.generation += 1;
        attachments(&cell.store)
            .update(&stored, &velstra_cloud_model::Writer::controller("test"))
            .await
            .unwrap();
        cell.destination_listens().await;
        let guest = read_instance(&cell.store, I1).await;
        let said = guest.status.conditions;
        assert_eq!(
            cell.destination_vmm.is_receiving(I1),
            is_its_own,
            "{image}: {said:?}"
        );
    }
}

/// Nor does it listen before it has heard of every volume that comes with the
/// guest, whatever the attachment is called. `/dev/null` cannot be synced.
#[tokio::test]
async fn a_destination_hears_of_the_volumes_that_arrive_with_a_guest() {
    const VOLUME: &str = "projects/p1/volumes/data";
    let pool = tempfile::tempdir().unwrap();
    let at = pool.path().join("projects~p1~volumes~data.qcow2");
    for can_be_synced in [false, true] {
        let cell = two_nodes(MigrationStatus::default()).await;
        let name = "projects/p1/attachments/by-hand";
        create_attachment(&cell.store, name, VOLUME, I1, SOURCE).await;
        let mut stored = read_attachment(&cell.store, name).await;
        stored.spec.at = at.display().to_string();
        stored.meta.generation += 1;
        attachments(&cell.store)
            .update(&stored, &velstra_cloud_model::Writer::controller("test"))
            .await
            .unwrap();
        match can_be_synced {
            true => {
                std::fs::remove_file(&at).unwrap();
                std::fs::write(&at, [0; 4096]).unwrap();
            }
            false => std::os::unix::fs::symlink("/dev/null", &at).unwrap(),
        }
        cell.destination_listens().await;
        assert_eq!(cell.destination_vmm.is_receiving(I1), can_be_synced);
    }
}

#[tokio::test]
async fn a_destination_takes_no_guest_with_the_port_of_another_project() {
    const THEIRS: &str = "projects/p2/ports/a";
    let cell = two_nodes(MigrationStatus::default()).await;
    create_port(&cell.store, THEIRS, "10.0.0.7/24", SOURCE).await;
    edit_instance(&cell.store, I1, |s| s.ports.push(THEIRS.into())).await;
    cell.destination_listens().await;
    assert!(!cell.destination_vmm.is_receiving(I1));
    assert!(!cell.destination_datapath.is_programmed(PORT_A));
    assert!(!cell.destination_datapath.is_programmed(THEIRS));
}

/// Nor by a move of another project: nothing listens for it, nothing is sent and
/// nothing is stopped, also where one had been begun.
#[tokio::test]
async fn a_guest_is_moved_by_its_own_project_only() {
    const THEIRS: &str = "projects/p2/migrations/m1";
    for mode in [MigrationMode::Live, MigrationMode::Reboot] {
        for had_begun in [false, true] {
            let cell = two_nodes_in(mode, MigrationStatus::default()).await;
            let mut status = MigrationStatus::default();
            if had_begun {
                cell.destination_listens().await;
                status = read_migration(&cell.store, M1).await.status;
                assert_eq!(status.node.as_deref(), Some(DESTINATION));
            }
            request_delete_migration(&cell.store, M1).await;
            create_migration(&cell.store, THEIRS, I1, SOURCE, DESTINATION, mode, status).await;
            for _ in 0..2 {
                cell.source.resync().await;
                cell.destination_listens().await;
            }
            assert!(cell.source_vmm.is_running(I1), "{mode:?} {had_begun}");
            assert_eq!(cell.source_vmm.count(Fault::Send, I1), 0);
            assert!(!cell.destination_vmm.is_receiving(I1), "{mode:?}");
            let guest = read_instance(&cell.store, I1).await;
            let why = condition(&guest.status.conditions, "HostActions");
            assert_eq!(why.status, ConditionStatus::True, "{why:?}");
        }
    }
}

/// The guest has arrived and nobody has assigned it to its new node yet. That the
/// migration is deleted at this moment does not bring it back: the node it left does
/// not start it, not even after a restart of its agent, and the new one keeps it.
#[tokio::test]
async fn a_guest_that_has_arrived_stays_there_when_its_migration_is_deleted() {
    const THEIRS: &str = "projects/p2/migrations/m1";
    let test = velstra_cloud_model::Writer::controller("test");
    for (is_foreign, has_let_go) in [(false, false), (false, true), (true, false), (true, true)] {
        let what = format!("of another project: {is_foreign}, let go: {has_let_go}");
        let cell = two_nodes(MigrationStatus::default()).await;
        cell.destination_listens().await;
        cell.source_sends().await;
        cell.destination.resync().await;
        if has_let_go {
            cell.source.resync().await;
        }
        let guest = read_instance(&cell.store, I1).await;
        assert_eq!(guest.status.node.is_none(), has_let_go, "{what}");
        assert_eq!(guest.spec.node.as_deref(), Some(SOURCE));

        let mut name = M1;
        if is_foreign {
            // Begun by an agent that did not ask whose it is.
            let own = read_migration(&cell.store, M1).await;
            let all = migrations(&cell.store);
            all.delete(M1, own.meta.revision, &test).await.unwrap();
            let mut theirs = own.clone();
            theirs.meta.name = THEIRS.parse().unwrap();
            all.create(&theirs, &test).await.unwrap();
            name = THEIRS;
        }
        request_delete_migration(&cell.store, name).await;

        let starts = cell.source_vmm.count(Fault::Start, I1);
        let (vmm, datapath) = (&cell.source_vmm, &cell.source_datapath);
        let restarted = node_agent(cell.store.clone(), SOURCE, vmm, datapath);
        for agent in [&cell.source, &restarted, &cell.destination, &restarted] {
            agent.resync().await;
            agent.resync().await;
        }
        assert!(!cell.source_vmm.is_running(I1), "{what}");
        assert!(cell.destination_vmm.is_running(I1), "{what}");
        let guest = read_instance(&cell.store, I1).await;
        assert_eq!(guest.status.node, None, "{what}");
        let left = read_migration(&cell.store, name).await;
        assert!(velstra_cloud_model::migration::should_reassign(
            &left, &guest
        ));

        // What the controller does then, and the migration may go.
        reassign_instance(&cell.store, I1, DESTINATION).await;
        for agent in [&restarted, &cell.destination, &cell.destination, &restarted] {
            agent.resync().await;
        }
        let guest = read_instance(&cell.store, I1).await;
        assert_eq!(guest.status.node.as_deref(), Some(DESTINATION), "{what}");
        assert!(cell.destination_vmm.is_running(I1), "{what}");
        assert_eq!(cell.destination_vmm.count(Fault::Start, I1), 0, "{what}");
        assert!(!cell.source_vmm.is_running(I1), "{what}");
        assert_eq!(cell.source_vmm.count(Fault::Start, I1), starts, "{what}");
    }
}

/// The destination of a cold move is off, and somebody has confirmed that. The guest
/// is an ordinary guest of its node again, whether it had been stopped already or not.
#[tokio::test]
async fn a_cold_move_to_a_node_that_was_fenced_leaves_the_guest_where_it_is() {
    for was_stopped in [false, true] {
        let cell = two_nodes_in(MigrationMode::Reboot, MigrationStatus::default()).await;
        if was_stopped {
            cell.destination_listens().await;
            cell.source.resync().await;
            assert!(!cell.source_vmm.is_running(I1));
            assert_eq!(read_instance(&cell.store, I1).await.status.node, None);
        }
        let mut fenced = read_migration(&cell.store, M1).await;
        let label = velstra_cloud_model::handover::DESTINATION_FENCED_LABEL;
        fenced.meta.labels.insert(label.into(), "17".into());
        let test = velstra_cloud_model::Writer::controller("test");
        migrations(&cell.store)
            .update(&fenced, &test)
            .await
            .unwrap();
        for _ in 0..3 {
            cell.source.resync().await;
        }
        assert!(cell.source_vmm.is_running(I1), "stopped: {was_stopped}");
        let guest = read_instance(&cell.store, I1).await;
        assert_eq!(guest.status.node.as_deref(), Some(SOURCE));
        let said = velstra_cloud_model::migration::migration_condition(&fenced, Some(&guest), 1);
        assert_eq!(
            (said.status, said.reason.as_str()),
            (ConditionStatus::False, "NotMoved")
        );
        assert!(said.message.contains(DESTINATION), "{}", said.message);
    }
}

/// A list can be some seconds old. A guest that has gone to its new node since is still
/// this node's in it, and is not started from it.
#[tokio::test]
async fn a_guest_that_was_handed_over_is_not_started_from_an_old_list() {
    for (mode, old) in [
        (MigrationMode::Reboot, &["instances", "migrations"][..]),
        (MigrationMode::Reboot, &["instances"][..]),
        (MigrationMode::Live, &["instances", "migrations"][..]),
        (MigrationMode::Live, &["instances"][..]),
    ] {
        let cell = two_nodes_in(mode, MigrationStatus::default()).await;
        let flaky = Brittle::wrapping(cell.store.clone());
        let source = node_agent(
            flaky.clone(),
            SOURCE,
            &cell.source_vmm,
            &cell.source_datapath,
        );
        cell.destination_listens().await;
        let earlier_instance = entry_of(&cell, "instances", I1).await;
        let earlier_migration = entry_of(&cell, "migrations", M1).await;
        for _ in 0..4 {
            source.resync().await;
            let mut now = read_instance(&cell.store, I1).await;
            if now.status.node.is_none() && now.spec.node.as_deref() != Some(DESTINATION) {
                now.spec.node = Some(DESTINATION.to_string());
                now.meta.generation += 1;
                instances(&cell.store)
                    .update(
                        &now,
                        &velstra_cloud_model::access::Writer::controller("test"),
                    )
                    .await
                    .unwrap();
            }
            cell.destination.resync().await;
        }
        let landed = read_instance(&cell.store, I1).await;
        assert_eq!(landed.status.node.as_deref(), Some(DESTINATION), "{mode:?}");
        assert!(cell.destination_vmm.is_running(I1), "{mode:?}");
        assert!(!cell.source_vmm.is_running(I1), "{mode:?}");
        let boots = cell.source_vmm.boots(I1);

        flaky.list_as(earlier_instance);
        if old.contains(&"migrations") {
            flaky.list_as(earlier_migration);
        }
        source.resync().await;
        assert_eq!(
            cell.source_vmm.boots(I1),
            boots,
            "{mode:?}: started a second time, from old {old:?}"
        );
        assert!(!cell.source_vmm.is_running(I1), "{mode:?}, old {old:?}");
    }
}

/// The same for a volume. Its attachment was deleted and the volume closed, or it was
/// given to the other node, with the guest or without it. In the old list it is still
/// to be opened here.
#[tokio::test]
async fn a_volume_that_was_let_go_of_is_not_opened_from_an_old_list() {
    const DATA: &str = "projects/p1/volumes/data";
    const DISK: &str = "projects/p1/attachments/data";
    let mut opened_again = Vec::new();
    for since in [
        "detached",
        "gone",
        "made anew",
        "given away",
        "guest given away",
    ] {
        let cell = two_nodes(MigrationStatus::default()).await;
        request_delete_migration(&cell.store, M1).await;
        create_attachment(&cell.store, DISK, DATA, I1, SOURCE).await;
        let flaky = Brittle::wrapping(cell.store.clone());
        let source = flaky_source(&cell, &flaky);
        for _ in 0..3 {
            source.resync().await;
        }
        let attached = read_attachment(&cell.store, DISK).await.status.attached;
        assert!(attached, "{since}");
        let earlier = [("instances", I1), ("attachments", DISK)];
        let mut old = Vec::new();
        for (kind, name) in earlier {
            old.push(entry_of(&cell, kind, name).await);
        }

        change_since(&cell, since, DISK, DATA).await;
        cell.source_vmm.close_volume(I1, DATA).await.unwrap();
        let opened = cell.source_vmm.count(Fault::OpenVolume, DATA);
        old.into_iter().for_each(|entry| flaky.list_also(entry));
        source.resync().await;
        source.resync().await;
        let now = cell.source_vmm.count(Fault::OpenVolume, DATA);
        if now != opened {
            opened_again.push(since);
        }
    }
    assert_eq!(opened_again, [""; 0]);
}

/// What happens to an attachment, or to its guest, after the list was made.
async fn change_since(cell: &Cell, since: &str, disk: &str, volume: &str) {
    let writer = velstra_cloud_model::access::Writer::controller("test");
    let key = velstra_cloud_store::key_for(CELL, "attachments", disk);
    match since {
        "detached" => request_delete_attachment(&cell.store, disk).await,
        "gone" | "made anew" => {
            let any = velstra_cloud_store::Expect::Any;
            cell.store.delete(&key, any).await.unwrap();
            if since == "made anew" {
                create_attachment(&cell.store, disk, volume, I2, SOURCE).await;
            }
        }
        "given away" => {
            let mut now = read_attachment(&cell.store, disk).await;
            now.spec.node = DESTINATION.into();
            now.meta.generation += 1;
            attachments(&cell.store)
                .update(&now, &writer)
                .await
                .unwrap();
        }
        _ => {
            let mut now = read_instance(&cell.store, I1).await;
            now.status.node = Some(DESTINATION.into());
            let value = serde_json::to_vec(&now).unwrap();
            let key = velstra_cloud_store::key_for(CELL, "instances", I1);
            let any = velstra_cloud_store::Expect::Any;
            cell.store.put(&key, value, any).await.unwrap();
        }
    }
}

/// Nor is a guest started from its boot volume by such a list.
#[tokio::test]
async fn a_guest_is_not_started_from_a_boot_volume_that_was_let_go_of() {
    const ROOT: &str = "projects/p1/volumes/root";
    const DISK: &str = "projects/p1/attachments/i1-root";
    for was_let_go in [true, false] {
        let cell = two_nodes(MigrationStatus::default()).await;
        request_delete_migration(&cell.store, M1).await;
        edit_instance(&cell.store, I1, |s| s.boot_volume = ROOT.into()).await;
        create_attachment(&cell.store, DISK, ROOT, I1, SOURCE).await;
        let flaky = Brittle::wrapping(cell.store.clone());
        let source = flaky_source(&cell, &flaky);
        flaky.freeze("attachments", DISK).await;
        if was_let_go {
            request_delete_attachment(&cell.store, DISK).await;
        }
        cell.source_vmm.vanish(I1);
        for _ in 0..3 {
            source.resync().await;
        }
        assert_eq!(cell.source_vmm.is_running(I1), !was_let_go);
    }
}

fn flaky_source(cell: &Cell, flaky: &std::sync::Arc<Brittle>) -> Agent {
    let (vmm, datapath) = (&cell.source_vmm, &cell.source_datapath);
    node_agent(flaky.clone(), SOURCE, vmm, datapath)
}

async fn entry_of(cell: &Cell, kind: &str, name: &str) -> velstra_cloud_store::Entry {
    let key = velstra_cloud_store::key_for(CELL, kind, name);
    cell.store.get(&key).await.unwrap().expect(name)
}
