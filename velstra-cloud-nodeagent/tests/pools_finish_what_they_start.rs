//! What an agent that ended in the middle leaves in a pool, on real storage.
//!
//! LVM and Ceph both have a volume before it has content, so "it is there" is
//! not "it is finished", and the difference has to survive the agent.
//!
//! Needs storage nobody else uses, and skips without it:
//!
//! * `VELSTRA_TEST_VG` — an LVM volume group.
//! * `VELSTRA_TEST_CEPH` — `<volume pool>,<image pool>`, as `client.admin`.

use std::{path::Path, process::Command};

use velstra_cloud_model::resources::ImageFormat;
use velstra_cloud_nodeagent::{
    ceph_pool::{CephConfig, CephPool},
    disk_image::Disk,
    hostfs::sha256_file,
    lvm_pool::{LvmConfig, LvmPool, lv_name},
    pool::{Origin, Storage},
};

fn done(program: &str, args: &[&str]) -> String {
    let out = Command::new(program).args(args).output().unwrap();
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{program} {args:?}: {said}");
    String::from_utf8(out.stdout).unwrap()
}

/// A raw disk of 1 MiB that starts with `mark`.
fn disk(path: &Path, mark: &[u8]) {
    let mut bytes = vec![0u8; 1 << 20];
    bytes[..mark.len()].copy_from_slice(mark);
    std::fs::write(path, bytes).unwrap();
}

#[tokio::test]
async fn an_lvm_volume_counts_only_once_it_is_full() {
    let Ok(group) = std::env::var("VELSTRA_TEST_VG") else {
        eprintln!("skipped: no VELSTRA_TEST_VG");
        return;
    };
    let mut config = LvmConfig::new(&group);
    config.patience = std::time::Duration::from_secs(120);
    let pool = LvmPool::new(config);
    let id = format!("cut{}", std::process::id());
    let volume = format!("projects/p1/volumes/{id}");
    let leave_one_behind = || {
        done(
            "lvcreate",
            &[
                "--yes",
                "--addtag",
                "velstra.unfinished",
                "--size",
                "1G",
                "--name",
                &lv_name(&volume),
                &group,
            ],
        );
    };

    leave_one_behind();
    let seen = pool.observe().await.unwrap();
    assert!(!seen.volumes.contains_key(&volume), "half a volume counts");

    // The next attempt is not in its way, and what it makes does count.
    let dir = tempfile::tempdir().unwrap();
    let copy = dir.path().join("copy");
    disk(&copy, b"VELSTRA");
    pool.provision(&volume, 1, Origin::File(Disk::raw(&copy)), None)
        .await
        .unwrap();
    let seen = pool.observe().await.unwrap();
    assert_eq!(seen.volumes.get(&volume), Some(&1));
    let mut start = [0u8; 7];
    let device = std::fs::File::open(pool.at(&volume).await.unwrap()).unwrap();
    std::os::unix::fs::FileExt::read_exact_at(&device, &mut start, 0).unwrap();
    assert_eq!(&start, b"VELSTRA");
    drop(device);

    // A finished one is not cleared by mistake.
    pool.clear_unfinished(&volume).await.unwrap();
    assert!(pool.observe().await.unwrap().volumes.contains_key(&volume));
    pool.destroy(&volume).await.unwrap();

    // A copy that fails leaves nothing, and neither does a deleted volume.
    let missing = dir.path().join("missing");
    pool.provision(&volume, 1, Origin::File(Disk::raw(&missing)), None)
        .await
        .unwrap_err();
    let volumes = || done("lvs", &["--noheadings", "-o", "lv_name", &group]);
    assert!(!volumes().contains(&id), "{}", volumes());
    leave_one_behind();
    pool.clear_unfinished(&volume).await.unwrap();
    assert!(!volumes().contains(&id), "{}", volumes());
}

#[tokio::test]
async fn a_ceph_image_from_before_the_check_is_imported_once_more() {
    let Ok(both) = std::env::var("VELSTRA_TEST_CEPH") else {
        eprintln!("skipped: no VELSTRA_TEST_CEPH");
        return;
    };
    let (volumes, images) = both.split_once(',').expect("two pools");
    let dir = tempfile::tempdir().unwrap();
    let id = std::process::id();
    let image = format!("projects/p1/images/old{id}");
    let in_pool = format!("{images}/projects~p1~images~old{id}");
    let (first, second) = (dir.path().join("first"), dir.path().join("second"));
    disk(&first, b"BEFORE!");
    disk(&second, b"CHECKED");

    // As an earlier release left it, with a volume cloned from it.
    done("rbd", &["import", first.to_str().unwrap(), &in_pool]);
    done("rbd", &["snap", "create", &format!("{in_pool}@base")]);
    done("rbd", &["snap", "protect", &format!("{in_pool}@base")]);
    let old = format!("{volumes}/projects~p1~volumes~old{id}");
    done("rbd", &["clone", &format!("{in_pool}@base"), &old]);

    let mut config = CephConfig::new(volumes, images);
    config.user = "client.admin".into();
    config.images = Some(dir.path().to_path_buf());
    let pool = CephPool::new(config);
    assert!(!pool.image_present(&image).await.unwrap());
    let digest = format!("sha256-{}", sha256_file(&second).await.unwrap());
    let import = || pool.import_image(&image, &digest, &second, ImageFormat::Raw);
    assert!(import().await.unwrap());
    assert!(pool.image_present(&image).await.unwrap());
    assert!(!import().await.unwrap(), "it is imported every time");

    // The volume that hangs off the earlier one keeps what it had.
    let start_of = |what: &str| {
        let out = dir.path().join("out");
        let _ = std::fs::remove_file(&out);
        done("rbd", &["export", what, out.to_str().unwrap()]);
        std::fs::read(&out).unwrap()[..7].to_vec()
    };
    assert_eq!(start_of(&old), b"BEFORE!");
    assert_eq!(start_of(&in_pool), b"CHECKED");
}

#[tokio::test]
async fn half_a_ceph_restore_is_not_a_volume() {
    let Ok(both) = std::env::var("VELSTRA_TEST_CEPH") else {
        eprintln!("skipped: no VELSTRA_TEST_CEPH");
        return;
    };
    let (volumes, images) = both.split_once(',').expect("two pools");
    let dir = tempfile::tempdir().unwrap();
    let copy = dir.path().join("copy");
    disk(&copy, b"VELSTRA");
    let mut config = CephConfig::new(volumes, images);
    config.user = "client.admin".into();
    config.images = Some(dir.path().to_path_buf());
    let pool = CephPool::new(config);
    let volume = format!("projects/p1/volumes/cut{}", std::process::id());
    let half = format!("{volumes}/{}_importing", volume.replace('/', "~"));
    done("rbd", &["create", "--size", "1G", &half]);

    let seen = pool.observe().await.unwrap().volumes;
    let known: Vec<_> = seen.keys().filter(|name| name.contains("cut")).collect();
    assert!(known.is_empty(), "{known:?}");
    // Somebody else's, whatever it is called.
    let other = format!("{volume}.importing");
    pool.provision(&other, 1, Origin::Blank, None)
        .await
        .unwrap();
    pool.provision(&volume, 1, Origin::File(Disk::raw(&copy)), None)
        .await
        .unwrap();
    let seen = pool.observe().await.unwrap().volumes;
    assert_eq!((seen.get(&volume), seen.get(&other)), (Some(&1), Some(&1)));
    pool.destroy(&other).await.unwrap();

    done("rbd", &["create", "--size", "1G", &half]);
    pool.clear_unfinished(&volume).await.unwrap();
    let left = done("rbd", &["ls", volumes]);
    assert!(!left.contains("_importing"), "{left}");
    pool.destroy(&volume).await.unwrap();
}
