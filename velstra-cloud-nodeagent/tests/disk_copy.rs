//! The root disk of a guest that moves with a restart is copied while the guest is down,
//! and what the destination starts it from is what it wrote last.
//!
//! `ssh` and `rsync` are scripts here, and one of them is changed on the way, so this file
//! has one test.

mod common;

use std::sync::Arc;

use common::{
    transfer::{copies_to, script, stand_ins},
    *,
};
use velstra_cloud_model::{
    disk_id,
    handover::is_accepted,
    migration::{MigrationMode, MigrationStatus},
    reach::OnlyOn,
};
use velstra_cloud_nodeagent::{Agent, AgentConfig, FakeDatapath, FakeNetwork, hostfs::slug};

const SOURCE: &str = "node-a";
const DESTINATION: &str = "node-b";
const GUEST: &str = "projects/p1/instances/i1";
const PORT_A: &str = "projects/p1/ports/a";
const MOVE: &str = "projects/p1/migrations/m1";
const DATA: &str = "projects/p1/volumes/data";
const ATTACHMENT: &str = "projects/p1/attachments/data";
/// The limit of the move.
const MOVE_TAKES_S: u32 = 300;

/// Whether the guest's volume is in a pool only the source reaches.
async fn volume_is_only_here(store: &Arc<dyn velstra_cloud_store::Store>, is: bool) {
    let mut stored = read_attachment(store, ATTACHMENT).await;
    stored.spec.only_on = is.then(|| OnlyOn {
        pool: "pools/local".into(),
        node: SOURCE.into(),
    });
    stored.meta.generation += 1;
    let test = velstra_cloud_model::Writer::controller("test");
    attachments(store).update(&stored, &test).await.unwrap();
}

/// How long that takes is up to the disk of this machine, as the copy waits until it is
/// written. It ends with the limit of the move, which ends the copy as well.
async fn until(what: &str, is_so: impl AsyncFn() -> bool) {
    let limit = std::time::Duration::from_secs(MOVE_TAKES_S.into());
    let waits = async {
        while !is_so().await {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    };
    let in_time = tokio::time::timeout(limit, waits).await;
    assert!(in_time.is_ok(), "not within the limit of the move: {what}");
}

#[tokio::test]
async fn a_guest_that_has_run_since_is_copied_again() {
    let dir = tempfile::tempdir().unwrap();
    stand_ins(dir.path());
    let disk = dir.path().join("here.raw");
    let there = dir.path().join("there");
    let copied = there.join(slug(GUEST)).join("root.raw");
    std::fs::write(&disk, "first").unwrap();

    let store = store();
    create_port(&store, PORT_A, "10.0.0.5/24", SOURCE).await;
    create_instance(&store, GUEST, Some(SOURCE), Some(SOURCE), &[PORT_A]).await;
    create_attachment(&store, ATTACHMENT, DATA, GUEST, SOURCE).await;
    let machines = FakeNetwork::new();
    let (vmm, vmm_there) = (machines.host(SOURCE), machines.host(DESTINATION));
    vmm.with_disk_file(GUEST, disk.clone());
    let mut config = AgentConfig::new(SOURCE, REGION, CELL);
    config.disk_transfer = Some(copies_to(DESTINATION, there));
    let wires = Arc::new(FakeDatapath::new());
    let source = Agent::new(store.clone(), config, Arc::new(vmm.clone()), wires);
    let destination = node_agent(store.clone(), DESTINATION, &vmm_there, &FakeDatapath::new());
    source.resync().await;
    assert!(vmm.is_running(GUEST));

    let (mode, status) = (MigrationMode::Reboot, MigrationStatus::default());
    let mut asked = create_migration(&store, MOVE, GUEST, SOURCE, DESTINATION, mode, status).await;
    asked.meta.revision = read_migration(&store, MOVE).await.meta.revision;
    asked.spec.timeout_s = MOVE_TAKES_S;
    asked.meta.generation += 1;
    let test = velstra_cloud_model::Writer::controller("test");
    migrations(&store).update(&asked, &test).await.unwrap();
    destination.resync().await;
    destination.resync().await;
    assert!(is_accepted(&read_migration(&store, MOVE).await));

    // It goes down by itself, and is copied as it is.
    vmm.vanish(GUEST);
    source.resync().await;
    let uid = read_migration(&store, MOVE).await.meta.uid;
    // What a copy writes down when it has come to its end.
    let sent = disk.with_file_name(format!("root.{uid}.sent"));
    until("the copy has come to its end", async || sent.exists()).await;
    assert_eq!(std::fs::read_to_string(&copied).unwrap(), "first");
    assert!(!vmm.is_running(GUEST));

    // Before it is handed over, it turns out that it cannot run there. So it runs here,
    // and writes.
    volume_is_only_here(&store, true).await;
    source.resync().await;
    assert!(vmm.is_running(GUEST));
    std::fs::write(&disk, "second").unwrap();

    volume_is_only_here(&store, false).await;
    until("it is handed over", async || {
        destination.resync().await;
        source.resync().await;
        read_instance(&store, GUEST).await.status.node.is_none()
    })
    .await;
    assert_eq!(std::fs::read_to_string(&copied).unwrap(), "second");
    let migration = read_migration(&store, MOVE).await;
    let mark = copied.with_file_name(format!("root.{}.copied", migration.meta.uid));
    assert!(mark.exists(), "it does not say that it is a copy");

    // Where both nodes have one directory, the disk there is the one here.
    let uid = &migration.meta.uid;
    assert!(
        disk.with_file_name(format!("root.{uid}.sent")).exists(),
        "the source does not say that it has copied it"
    );
    let again = copies_to(DESTINATION, dir.path().join("there"));
    let copy = again.copy(DESTINATION, GUEST, "guest", "another", &copied, 10);
    let why = copy.await.unwrap_err().to_string();
    assert!(why.contains("VELSTRA_SHARED_STATE=1"), "{why}");
    let mut files: Vec<String> = std::fs::read_dir(copied.parent().unwrap())
        .unwrap()
        .map(|file| file.unwrap().file_name().into_string().unwrap())
        .collect();
    files.sort();
    let mark = mark.file_name().unwrap().to_str().unwrap();
    assert_eq!(
        files,
        [mark, "root.id", "root.raw"],
        "nothing else is left there"
    );
    let id = std::fs::read_to_string(copied.with_file_name("root.id")).unwrap();
    assert_eq!(id.trim(), uid, "the copy has an id of its own");
    let guest = read_instance(&store, GUEST).await;
    let said = disk_id::said(&guest.status);
    assert_eq!(
        said,
        disk_id::Said::Id(uid),
        "the guest was let go with the copy"
    );

    // A copy whose end the other side has not confirmed is not said to be one.
    let elsewhere = dir.path().join("elsewhere");
    script(
        dir.path(),
        "ssh",
        "for last; do :; done\ncase \"$last\" in *.incoming*) exit 1;; esac\nexec sh -c \"$last\"",
    );
    let copy = copies_to(DESTINATION, elsewhere)
        .copy(DESTINATION, GUEST, "guest", "cut-off", &disk, 10)
        .await;
    assert!(copy.is_err());
    for left in ["sent", "leaving"] {
        let left = disk.with_file_name(format!("root.cut-off.{left}"));
        assert!(!left.exists(), "{}", left.display());
    }
}
