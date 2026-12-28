//! A volume that is to be made from a copy that is not there any more.
//!
//! Every backend has to say so on the volume. One that made an empty disk would hand a
//! guest something that starts, has the right size and has lost everything.
//!
//! The commands of LVM and Ceph are stand-ins that record what they are called with, as
//! in `ceph_pool.rs`. `lvm_volumes.rs` asks the same of a real volume group.

mod common;

use std::{path::Path, sync::Arc};

use common::*;
use velstra_cloud_model::{
    access::Writer,
    backup::{BackupSpec, BackupStatus},
    meta::ConditionStatus,
    resources::{Backup, ImageFormat, Volume, VolumeSpec, VolumeStatus},
};
use velstra_cloud_nodeagent::{
    ceph_pool::{CephConfig, CephPool},
    directory_pool::DirectoryPool,
    fake::write_script,
    lvm_pool::{LvmConfig, LvmPool},
    pool::{PoolAgent, PoolConfig, Storage},
};
use velstra_cloud_store::TypedStore;

const POOL: &str = "nvme";
const SNAPSHOT: &str = "projects/p1/volumes/data/snapshots/s1";
const BACKUP: &str = "projects/p1/backups/b1";

/// A command that writes down how it was called and answers `reply`. Ceph's `clone` fails
/// as it does for a parent that is not there.
fn stand_in(dir: &Path, name: &str, reply: &str) -> String {
    let path = dir.join(name);
    write_script(
        &path,
        format!(
            "#!/bin/sh\necho \"{name} $*\" >> '{dir}/called'\n\
             case \" $* \" in\n\
             *' clone '*) echo 'rbd: error opening parent image: (2) No such file or directory' >&2; exit 2 ;;\n\
             *' df '*) echo '{{\"pools\":[{{\"name\":\"vol\",\"stats\":{{\"stored\":0,\"max_avail\":1073741824000}}}}]}}' ;;\n\
             *) printf '%s' '{reply}' ;;\n\
             esac\n",
            dir = dir.display()
        ),
    );
    path.to_string_lossy().into_owned()
}

fn lvm(dir: &Path) -> LvmPool {
    let mut config = LvmConfig::new("vg");
    config.lvs = stand_in(dir, "lvs", "");
    config.vgs = stand_in(dir, "vgs", "107374182400");
    config.lvcreate = stand_in(dir, "lvcreate", "");
    LvmPool::new(config)
}

fn ceph(dir: &Path) -> CephPool {
    let mut config = CephConfig::new("vol", "img");
    config.rbd = stand_in(dir, "rbd", "[]");
    config.ceph = stand_in(dir, "ceph", "");
    config.images = Some(dir.to_path_buf());
    CephPool::new(config)
}

fn made_from(snapshot: Option<&str>, backup: Option<&str>) -> Volume {
    Volume::new(
        meta("projects/p1/volumes/restored"),
        VolumeSpec {
            size_gib: 1,
            pool: POOL.into(),
            source_snapshot: snapshot.map(String::from),
            source_backup: backup.map(String::from),
            ..Default::default()
        },
        VolumeStatus::default(),
    )
}

/// The volume stays without a disk, and says why on every pass.
async fn is_refused(what: &str, storage: Arc<dyn Storage>, volume: Volume, backup_at: &Path) {
    let (store, test) = (store(), Writer::controller("test"));
    let volumes = TypedStore::<VolumeSpec, VolumeStatus>::new(store.clone(), CELL, "volumes");
    volumes.create(&volume, &test).await.unwrap();
    create_target(&store, "nas", &backup_at.to_string_lossy()).await;
    // Another pool took it, so nothing here looks for it by itself.
    let backup = Backup::new(
        meta(BACKUP),
        BackupSpec {
            volume: "projects/p1/volumes/data".into(),
            target: "backup-targets/nas".into(),
            pool: "elsewhere".into(),
            ..Default::default()
        },
        BackupStatus {
            taken: true,
            size_gib: 1,
            format: Some(ImageFormat::Raw),
            ..Default::default()
        },
    );
    let backups = TypedStore::<BackupSpec, BackupStatus>::new(store.clone(), CELL, "backups");
    backups.create(&backup, &test).await.unwrap();

    let config = PoolConfig::new(POOL, REGION, CELL);
    let agent = PoolAgent::new(store.clone(), config, storage.clone());
    for pass in 0..4 {
        agent.resync().await;
        if pass == 0 {
            continue; // It takes the volume up.
        }
        let name = volume.meta.name.to_string();
        let seen = volumes.get(&name).await.unwrap().unwrap();
        let ready = condition(&seen.status.conditions, "Ready");
        assert_eq!(ready.status, ConditionStatus::False, "{what}: {ready:?}");
        assert_eq!(ready.reason, "PoolFailed", "{what}: {ready:?}");
        assert!(!ready.message.is_empty(), "{what}");
        assert!(!seen.status.provisioned, "{what}");
        assert_eq!(seen.status.at, None, "{what}");
        let there = storage.observe().await.unwrap().volumes;
        assert!(there.is_empty(), "{what}: {there:?}");
    }
}

#[tokio::test]
async fn no_backend_makes_an_empty_volume_for_a_copy_that_is_gone() {
    let gone = [
        ("snapshot", made_from(Some(SNAPSHOT), None)),
        ("bytes of the backup", made_from(None, Some(BACKUP))),
        (
            "backup",
            made_from(None, Some("projects/p1/backups/nobody-knows")),
        ),
    ];
    for (copy, volume) in gone {
        for backend in ["directory", "lvm", "ceph"] {
            let dir = tempfile::tempdir().unwrap();
            let target = tempfile::tempdir().unwrap();
            let storage: Arc<dyn Storage> = match backend {
                "directory" => Arc::new(DirectoryPool::new(dir.path(), dir.path())),
                "lvm" => Arc::new(lvm(dir.path())),
                _ => Arc::new(ceph(dir.path())),
            };
            let what = format!("{backend}, the {copy} is gone");
            is_refused(&what, storage, volume.clone(), target.path()).await;
            let called = std::fs::read_to_string(dir.path().join("called")).unwrap_or_default();
            for making in ["lvcreate ", " create ", " mv ", " import "] {
                assert!(!called.contains(making), "{what}: {called}");
            }
            let left = std::fs::read_dir(dir.path()).unwrap().flatten();
            let left: Vec<_> = left.map(|e| e.file_name()).collect();
            let is_disk = |name: &std::ffi::OsString| {
                let name = name.to_string_lossy();
                name.ends_with(".qcow2") || name.ends_with(".partial")
            };
            assert!(!left.iter().any(is_disk), "{what}: {left:?}");
        }
    }
}
