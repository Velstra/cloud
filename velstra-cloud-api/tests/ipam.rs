//! A pinned address and an allocated one, decided against one range at once.
//!
//! The API checks a pin against what the subnet has given out; the address
//! allocators give out what they counted as free. When each looked before the
//! other wrote, neither check can see the other's write — only a watermark both
//! commit against can. This holds the API's commit until an allocator, writing
//! the way the controllers do, has taken the same address.

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use serde_json::json;
use tokio::sync::{mpsc, oneshot};
use velstra_cloud_api::{Api, Identity, StaticTokenVerifier, error::Code};
use velstra_cloud_model::{
    access::Writer,
    meta::{Meta, Placement, ResourceName, Revision},
    resources::{PortSpec, PortStatus, Resource},
};
use velstra_cloud_store::{
    Admission, Entry, Event, Expect, MemoryStore, Page, Result, Store, TypedStore,
};

const OPS: &str = "ops";
const CELL: &str = "cell-1";
const NETWORK: &str = "projects/p1/networks/n1";
const SUBNET: &str = "projects/p1/subnets/s1";

fn who() -> Identity {
    Identity::new(OPS)
}

/// Parks the first admitted write of a port, once armed, until let go.
struct Held {
    inner: Arc<MemoryStore>,
    armed: AtomicBool,
    reached: Mutex<Option<oneshot::Sender<()>>>,
    release: Mutex<Option<oneshot::Receiver<()>>>,
}

#[async_trait]
impl Store for Held {
    async fn get(&self, key: &str) -> Result<Option<Entry>> {
        self.inner.get(key).await
    }
    async fn list(&self, prefix: &str) -> Result<Vec<Entry>> {
        self.inner.list(prefix).await
    }
    async fn list_at(&self, prefix: &str) -> Result<(Vec<Entry>, Revision)> {
        self.inner.list_at(prefix).await
    }
    async fn list_page(&self, prefix: &str, after: Option<&str>, limit: usize) -> Result<Page> {
        self.inner.list_page(prefix, after, limit).await
    }
    async fn put(&self, key: &str, value: Vec<u8>, expect: Expect) -> Result<Revision> {
        self.inner.put(key, value, expect).await
    }
    async fn put_admitted(
        &self,
        key: &str,
        value: Vec<u8>,
        expect: Expect,
        admission: &Admission,
    ) -> Result<Revision> {
        if key.starts_with(&format!("/{CELL}/ports/")) && self.armed.swap(false, Ordering::SeqCst) {
            let reached = self.reached.lock().unwrap().take();
            let release = self.release.lock().unwrap().take();
            if let (Some(reached), Some(release)) = (reached, release) {
                let _ = reached.send(());
                let _ = release.await;
            }
        }
        self.inner.put_admitted(key, value, expect, admission).await
    }
    async fn delete(&self, key: &str, expect: Expect) -> Result<Revision> {
        self.inner.delete(key, expect).await
    }
    fn watch(&self, prefix: &str, from: Option<Revision>) -> mpsc::Receiver<Event> {
        self.inner.watch(prefix, from)
    }
    async fn revision(&self) -> Result<Revision> {
        self.inner.revision().await
    }
}

/// What an address allocator writes: a port holding `address`, committed
/// against the subnet's allocation watermark.
async fn allocate(store: &Arc<MemoryStore>, id: &str, address: &str) {
    let raw: Arc<dyn Store> = store.clone();
    let range = Admission::ipam(raw.as_ref(), CELL, SUBNET).await.unwrap();
    let port = Resource::new(
        Meta::new(
            ResourceName::parse(&format!("projects/p1/ports/{id}")).unwrap(),
            Placement::new("eu-central", CELL),
        ),
        PortSpec {
            network: NETWORK.into(),
            subnet: SUBNET.into(),
            address: Some(address.into()),
            ..Default::default()
        },
        PortStatus::default(),
    );
    TypedStore::<PortSpec, PortStatus>::new(raw, CELL, "ports")
        .with_admission(Some(range))
        .create(&port, &Writer::controller("address"))
        .await
        .unwrap();
}

#[tokio::test]
async fn a_pin_and_an_allocation_of_one_address_are_not_both_written() {
    let inner = Arc::new(MemoryStore::new());
    let (reached_tx, reached) = oneshot::channel();
    let (release, release_rx) = oneshot::channel();
    let store = Arc::new(Held {
        inner: inner.clone(),
        armed: AtomicBool::new(false),
        reached: Mutex::new(Some(reached_tx)),
        release: Mutex::new(Some(release_rx)),
    });
    let api = Api::new(
        store.clone(),
        "eu-central",
        CELL,
        Arc::new(StaticTokenVerifier::single("t")),
    )
    .with_cell_admins(vec![OPS.to_string()]);
    api.create(
        "",
        "projects",
        &json!({"id": "p1", "spec": {"quota": {}}}),
        &who(),
    )
    .await
    .unwrap();
    api.create(
        "projects/p1",
        "networks",
        &json!({"id": "n1", "spec": {"vni": 5001, "mtu": 1500}}),
        &who(),
    )
    .await
    .unwrap();
    api.create(
        "projects/p1",
        "subnets",
        &json!({"id": "s1", "spec": {
            "network": NETWORK,
            "cidr": "10.20.0.0/24",
            "gateway": "10.20.0.1",
            "dns": [],
            "reserved": []
        }}),
        &who(),
    )
    .await
    .unwrap();

    // The API finds `.2` free and is held at its commit, while an allocator
    // gives `.2` to another port.
    let pinned = json!({"id": "pinned", "spec": {
        "network": NETWORK,
        "subnet": SUBNET,
        "address": "10.20.0.2",
        "security_groups": []
    }});
    let me = who();
    store.armed.store(true, Ordering::SeqCst);
    let (outcome, ()) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(api.create("projects/p1", "ports", &pinned, &me), async {
            reached.await.unwrap();
            allocate(&inner, "allocated", "10.20.0.2").await;
            release.send(()).unwrap();
        })
    })
    .await
    .expect("the API's commit was never reached");

    let refused = outcome
        .err()
        .expect("an address an allocator had just given out was pinned as well");
    assert_eq!(refused.code, Code::Aborted, "{refused}");
    let holders = inner
        .list(&format!("/{CELL}/ports/"))
        .await
        .unwrap()
        .into_iter()
        .filter(|e| String::from_utf8_lossy(&e.value).contains("\"10.20.0.2\""))
        .count();
    assert_eq!(holders, 1, "one address is held by two ports");

    // Asked again, the API sees the allocation and says whose it is.
    let again = api
        .create("projects/p1", "ports", &pinned, &who())
        .await
        .err()
        .expect("a pin of a taken address was accepted on the retry");
    assert_eq!(again.code, Code::FailedPrecondition, "{again}");
    assert!(
        again.to_string().contains("projects/p1/ports/allocated"),
        "the refusal does not name the holder: {again}"
    );
}
