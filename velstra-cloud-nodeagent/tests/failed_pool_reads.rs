//! What a pool agent does while the cell cannot be read.
//!
//! The rule is the node agent's: a read that failed says nothing about what
//! there is. For a pool the expensive ways to get it wrong are making a volume
//! on the wrong backend, making it blank under a name somebody expects their
//! data behind, and telling a copy that the place it goes to does not exist.

mod common;

use std::sync::Arc;

use common::*;
use velstra_cloud_model::{
    access::Writer,
    meta::ConditionStatus,
    resources::{Pool, PoolBackend, PoolSpec, PoolStatus, Volume, VolumeSpec, VolumeStatus},
};
use velstra_cloud_nodeagent::{FakePool, PoolAgent, PoolConfig};
use velstra_cloud_store::{Expect, Store, TypedStore};

const POOL: &str = "nvme";
const VOLUME: &str = "projects/p1/volumes/v1";

struct Cell {
    store: Arc<dyn Store>,
    flaky: Arc<Brittle>,
    fake: FakePool,
    agent: PoolAgent,
}

impl Cell {
    async fn new(backend: PoolBackend) -> Self {
        let inner = store();
        let flaky = Brittle::wrapping(inner.clone());
        let fake = FakePool::new(1000);
        let agent = PoolAgent::new(
            flaky.clone(),
            PoolConfig::new(POOL, REGION, CELL),
            Arc::new(fake.clone()),
        );
        pools(&inner)
            .create(
                &Pool::new(
                    meta(&format!("pools/{POOL}")),
                    PoolSpec {
                        backend,
                        ..Default::default()
                    },
                    PoolStatus::default(),
                ),
                &Writer::controller("test"),
            )
            .await
            .unwrap();
        Self {
            store: inner,
            flaky,
            fake,
            agent,
        }
    }

    async fn volume(&self, name: &str, image: Option<&str>) {
        volumes(&self.store)
            .create(
                &Volume::new(
                    meta(name),
                    VolumeSpec {
                        size_gib: 10,
                        pool: POOL.into(),
                        source_image: image.map(str::to_string),
                        ..Default::default()
                    },
                    VolumeStatus::default(),
                ),
                &Writer::controller("test"),
            )
            .await
            .unwrap();
    }

    async fn passes(&self, n: usize) {
        for _ in 0..n {
            self.agent.resync().await;
        }
    }

    async fn why_not_ready(&self, name: &str) -> String {
        let volume = volumes(&self.store).get(name).await.unwrap().unwrap();
        let ready = condition(&volume.status.conditions, "Ready");
        assert_eq!(ready.status, ConditionStatus::False, "{ready:?}");
        ready.message.clone()
    }
}

fn pools(store: &Arc<dyn Store>) -> TypedStore<PoolSpec, PoolStatus> {
    TypedStore::new(store.clone(), CELL, "pools")
}

fn volumes(store: &Arc<dyn Store>) -> TypedStore<VolumeSpec, VolumeStatus> {
    TypedStore::new(store.clone(), CELL, "volumes")
}

/// The pool asks for another backend than this agent serves, and the agent
/// cannot read that.
#[tokio::test]
async fn a_pool_that_cannot_read_what_it_should_be_makes_nothing() {
    let cell = Cell::new(PoolBackend::Ceph).await;
    cell.volume(VOLUME, None).await;
    cell.flaky.stop_answering("pools");
    cell.passes(3).await;
    assert!(!cell.fake.has(VOLUME), "made on the wrong backend");
}

#[tokio::test]
async fn a_volume_there_already_is_untouched_by_any_failing_read() {
    for kind in [
        "pools",
        "volumes",
        "snapshots",
        "backups",
        "backup-targets",
        "images",
    ] {
        let cell = Cell::new(PoolBackend::External).await;
        cell.volume(VOLUME, None).await;
        cell.passes(3).await;
        assert!(cell.fake.has(VOLUME));
        let before = volumes(&cell.store).get(VOLUME).await.unwrap().unwrap();

        cell.flaky.stop_answering(kind);
        let pass = cell.agent.resync().await;
        assert!(pass.failures > 0, "{kind} failed and nothing says so");
        cell.passes(3).await;
        assert_eq!(cell.fake.size_of(VOLUME), Some(10), "{kind}");
        let after = volumes(&cell.store).get(VOLUME).await.unwrap().unwrap();
        assert_eq!(after.status, before.status, "{kind}");
    }
}

#[tokio::test]
async fn a_volume_from_an_image_waits_for_the_images_and_says_so() {
    let cell = Cell::new(PoolBackend::External).await;
    register_image(&cell.store, IMAGE).await;
    cell.volume(VOLUME, Some(IMAGE)).await;
    cell.flaky.stop_answering("images");
    cell.passes(3).await;
    assert!(
        !cell.fake.has(VOLUME),
        "a blank volume under an image's name"
    );
    let why = cell.why_not_ready(VOLUME).await;
    assert!(why.contains("could not be looked up"), "{why}");

    // One without an image has no part in that.
    let blank = "projects/p1/volumes/blank";
    cell.volume(blank, None).await;
    cell.passes(3).await;
    assert!(cell.fake.has(blank));

    cell.flaky.answer_again();
    cell.passes(2).await;
    assert_eq!(cell.fake.cloned_from(VOLUME).as_deref(), Some(IMAGE));
}

/// The room a volume takes does not come free because nobody can read it.
#[tokio::test]
async fn a_volume_that_cannot_be_read_still_takes_its_room() {
    let cell = Cell::new(PoolBackend::External).await;
    let other = "projects/p1/volumes/v2";
    cell.volume(VOLUME, None).await;
    cell.volume(other, None).await;
    cell.passes(3).await;
    let allocated = || async {
        let pool = pools(&cell.store).get(&format!("pools/{POOL}")).await;
        pool.unwrap().unwrap().status.allocated_gib
    };
    assert_eq!(allocated().await, 20);

    let key = velstra_cloud_store::key_for(CELL, "volumes", VOLUME);
    let entry = cell.store.get(&key).await.unwrap().unwrap();
    cell.store
        .put(&key, b"{}".to_vec(), Expect::Revision(entry.revision))
        .await
        .unwrap();
    cell.passes(2).await;
    assert_eq!(allocated().await, 20);
}
