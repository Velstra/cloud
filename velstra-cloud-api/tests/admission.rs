//! Force two API replicas to validate the same inventory before either commits.
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use async_trait::async_trait;
use serde_json::json;
use tokio::sync::{Barrier, mpsc};
use velstra_cloud_api::{Api, Identity, StaticTokenVerifier};
use velstra_cloud_model::meta::Revision;
use velstra_cloud_store::{Admission, Entry, Event, Expect, MemoryStore, Page, Result, Store};

struct Racing {
    inner: MemoryStore,
    armed: AtomicBool,
    barrier: Barrier,
    /// The distance to a store that is not in this process: without it two
    /// requests hardly ever overlap.
    distance: std::time::Duration,
    /// What is made just after it was asked for the first time.
    late: std::sync::Mutex<Option<String>>,
}

impl Racing {
    fn far_away() -> Arc<Self> {
        Arc::new(Self {
            inner: MemoryStore::new(),
            armed: AtomicBool::new(false),
            barrier: Barrier::new(2),
            distance: std::time::Duration::from_millis(1),
            late: Default::default(),
        })
    }
}

#[async_trait]
impl Store for Racing {
    async fn get(&self, key: &str) -> Result<Option<Entry>> {
        if !self.distance.is_zero() {
            tokio::time::sleep(self.distance).await;
        }
        if self.late.lock().unwrap().take_if(|k| k == key).is_some() {
            return Ok(None);
        }
        self.inner.get(key).await
    }
    async fn list(&self, prefix: &str) -> Result<Vec<Entry>> {
        let found = self.inner.list(prefix).await;
        // An answer travels as well: by the time it is here it may be old.
        if !self.distance.is_zero() {
            tokio::time::sleep(self.distance).await;
        }
        found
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
        if self.armed.load(Ordering::SeqCst) {
            self.barrier.wait().await;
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

#[tokio::test]
async fn two_api_replicas_cannot_both_spend_the_last_volume_of_quota() {
    let store = Arc::new(Racing {
        inner: MemoryStore::new(),
        armed: AtomicBool::new(false),
        barrier: Barrier::new(2),
        distance: std::time::Duration::ZERO,
        late: Default::default(),
    });
    let api = || {
        Api::new(
            store.clone(),
            "eu",
            "cell-1",
            Arc::new(StaticTokenVerifier::single("t")),
        )
        .with_cell_admins(vec!["ops".into()])
    };
    let (a, b) = (api(), api());
    let who = Identity::new("ops");
    a.create(
        "",
        "projects",
        &json!({"id":"p1", "spec":{"quota":{"volumes":1}}}),
        &who,
    )
    .await
    .unwrap();
    a.create(
        "",
        "pools",
        &json!({"id":"pool-a", "spec":{"accepting":true}}),
        &who,
    )
    .await
    .unwrap();
    store.armed.store(true, Ordering::SeqCst);
    let one = json!({"id":"one", "spec":{"pool":"pool-a", "size_gib":1}});
    let two = json!({"id":"two", "spec":{"pool":"pool-a", "size_gib":1}});
    let (one, two) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        tokio::join!(
            a.create("projects/p1", "volumes", &one, &who),
            b.create("projects/p1", "volumes", &two, &who)
        )
    })
    .await
    .expect("both requests must reach the atomic commit");
    assert_ne!(one.is_ok(), two.is_ok());
    assert_eq!(store.list("/cell-1/volumes/").await.unwrap().len(), 1);
    store.armed.store(false, Ordering::SeqCst);
    let refused = a
        .create(
            "projects/p1",
            "volumes",
            &json!({"id":"retry", "spec":{"pool":"pool-a", "size_gib":1}}),
            &who,
        )
        .await
        .err()
        .expect("quota must reject the retry");
    assert_eq!(
        refused.code,
        velstra_cloud_api::error::Code::ResourceExhausted
    );
}

/// Two API servers of one cell.
fn servers(store: Arc<dyn Store>) -> [Api; 2] {
    [0, 1].map(|_| {
        Api::new(
            store.clone(),
            "eu",
            "cell-1",
            Arc::new(StaticTokenVerifier::single("t")),
        )
        .with_cell_admins(vec!["ops".into()])
    })
}

/// `count` creates at once, spread over both servers.
async fn at_once(
    servers: &[Api; 2],
    parent: &str,
    kind: &str,
    count: usize,
    body: impl Fn(usize) -> serde_json::Value,
) -> Vec<std::result::Result<String, velstra_cloud_api::ApiError>> {
    let who = Identity::new("ops");
    let asked = (0..count).map(|i| {
        let (server, body, who) = (&servers[i % 2], body(i), &who);
        async move {
            server
                .create(parent, kind, &body, who)
                .await
                .map(|created| created.target)
        }
    });
    futures::future::join_all(asked).await
}

/// What has to hold on any store: everything there is room for is admitted, and
/// nothing beyond it.
async fn everything_that_fits_is_admitted(store: Arc<dyn Store>) {
    let servers = servers(store.clone());
    let who = Identity::new("ops");
    let nodes = at_once(
        &servers,
        "",
        "nodes",
        12,
        |i| json!({"id": format!("n{i}"), "spec": {}}),
    )
    .await;
    for node in &nodes {
        assert!(node.is_ok(), "{:?}", node.as_ref().err());
    }

    let project = json!({"id":"p1", "spec":{"quota":{"volumes":5}}});
    servers[0]
        .create("", "projects", &project, &who)
        .await
        .unwrap();
    let pool = json!({"id":"pool-a", "spec":{"accepting":true}});
    servers[0].create("", "pools", &pool, &who).await.unwrap();
    let volumes = at_once(
        &servers,
        "projects/p1",
        "volumes",
        16,
        |i| json!({"id": format!("v{i}"), "spec":{"pool":"pool-a", "size_gib":1}}),
    )
    .await;
    assert_eq!(volumes.iter().filter(|v| v.is_ok()).count(), 5);
    for refused in volumes.into_iter().filter_map(|v| v.err()) {
        assert_eq!(
            refused.code,
            velstra_cloud_api::error::Code::ResourceExhausted,
            "{refused}"
        );
    }
    assert_eq!(store.list("/cell-1/volumes/").await.unwrap().len(), 5);

    // The same of a change: every one of them is made, on top of the others.
    let changes = (0..12).map(|i| {
        let (server, who) = (&servers[i % 2], &who);
        async move {
            let name = format!("nodes/n{i}").parse().unwrap();
            let body = json!({"meta": {"labels": {"rack": format!("r{i}")}}});
            server.patch(&name, &body, None, who).await
        }
    });
    for changed in futures::future::join_all(changes).await {
        assert!(changed.is_ok(), "{:?}", changed.err());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn creates_made_at_once_are_all_admitted_and_never_beyond_the_quota() {
    everything_that_fits_is_admitted(Racing::far_away()).await;
}

/// A create that is judged a second time does not begin a second time.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_guest_admitted_at_the_second_try_has_one_port() {
    let store = Racing::far_away();
    let servers = servers(store.clone());
    let who = Identity::new("ops");
    let project = json!({"id":"p1", "spec":{}});
    servers[0]
        .create("", "projects", &project, &who)
        .await
        .unwrap();
    let guests = at_once(
        &servers,
        "projects/p1",
        "instances",
        10,
        |i| json!({"id": format!("i{i}"), "spec":{"vcpus":1, "memory_mib":512}}),
    )
    .await;
    for guest in &guests {
        assert!(guest.is_ok(), "{:?}", guest.as_ref().err());
    }
    assert_eq!(store.list("/cell-1/instances/").await.unwrap().len(), 10);
    assert_eq!(store.list("/cell-1/ports/").await.unwrap().len(), 10);
}

/// The first guests of many projects at once: each brings a network with it, and
/// every network has a number of its own.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn networks_made_at_once_have_a_number_each() {
    let store = Racing::far_away();
    let servers = servers(store.clone());
    let projects = at_once(
        &servers,
        "",
        "projects",
        8,
        |i| json!({"id": format!("p{i}")}),
    )
    .await;
    let who = Identity::new("ops");
    let guests = projects.into_iter().enumerate().map(|(i, project)| {
        let (server, who, project) = (&servers[i % 2], &who, project.unwrap());
        async move {
            let guest = json!({"id": "web", "spec": {"vcpus": 1, "memory_mib": 512}});
            server.create(&project, "instances", &guest, who).await
        }
    });
    for guest in futures::future::join_all(guests).await {
        assert!(guest.is_ok(), "{:?}", guest.err());
    }
    let networks = store.list("/cell-1/networks/").await.unwrap();
    let numbers: std::collections::BTreeSet<u64> = networks
        .iter()
        .map(|entry| serde_json::from_slice::<serde_json::Value>(&entry.value).unwrap())
        .map(|network| network["spec"]["vni"].as_u64().unwrap())
        .collect();
    assert_eq!((networks.len(), numbers.len()), (8, 8), "{numbers:?}");
}

/// Somebody else's change to the object is still the sender's to look at.
#[tokio::test]
async fn a_change_to_an_object_that_moved_on_is_refused_as_before() {
    let store = Racing::far_away();
    let [server, _] = servers(store);
    let who = Identity::new("ops");
    let node = json!({"id":"n1", "spec":{}});
    server.create("", "nodes", &node, &who).await.unwrap();
    let name = "nodes/n1".parse().unwrap();
    let labels = json!({"meta": {"labels": {"rack": "r1"}}});
    let first = server.patch(&name, &labels, None, &who).await.unwrap();
    let seen = first.resource["meta"]["revision"].as_u64().unwrap();
    let labels = json!({"meta": {"labels": {"rack": "r2"}}});
    server.patch(&name, &labels, None, &who).await.unwrap();
    let refused = server
        .patch(&name, &labels, Some(Revision(seen)), &who)
        .await
        .expect_err("it named a revision that is not the object's any more");
    assert_eq!(refused.code, velstra_cloud_api::error::Code::Aborted);
    assert!(refused.revision.is_some(), "it says which one it is at");
    let again = server.create("", "nodes", &node, &who).await.err().unwrap();
    assert_eq!(again.code, velstra_cloud_api::error::Code::AlreadyExists);
}

/// The same against the store a cell runs on. CI has etcd; a machine without it
/// says that this was not tested.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn creates_made_at_once_are_all_admitted_by_etcd() {
    let free = || {
        std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
    };
    let dir = std::env::temp_dir().join(format!("velstra-admission-{}", std::process::id()));
    let (client, peer) = (free(), free());
    let (client, peer) = (
        format!("http://127.0.0.1:{client}"),
        format!("http://127.0.0.1:{peer}"),
    );
    let started = std::process::Command::new("etcd")
        .arg(format!("--data-dir={}", dir.display()))
        .arg(format!("--listen-client-urls={client}"))
        .arg(format!("--advertise-client-urls={client}"))
        .arg(format!("--listen-peer-urls={peer}"))
        .arg(format!("--initial-advertise-peer-urls={peer}"))
        .arg(format!("--initial-cluster=default={peer}"))
        .args(["--log-level=error", "--unsafe-no-fsync"])
        .spawn();
    let mut etcd = match started {
        Ok(child) => Stopped(child),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            eprintln!("NOT TESTED: no etcd on this machine");
            return;
        }
        Err(e) => panic!("etcd would not start: {e}"),
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let store = loop {
        if let Ok(store) = velstra_cloud_store::etcd::EtcdStore::connect([&client]).await
            && store.revision().await.is_ok()
        {
            break store;
        }
        assert!(std::time::Instant::now() < deadline, "etcd never answered");
        assert!(etcd.0.try_wait().unwrap().is_none(), "etcd has ended");
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    };
    everything_that_fits_is_admitted(Arc::new(store)).await;
    drop(etcd);
    let _ = std::fs::remove_dir_all(&dir);
}

struct Stopped(std::process::Child);

impl Drop for Stopped {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// The range is made from the number the network has, whoever made which.
#[tokio::test]
async fn a_guest_goes_by_the_network_another_one_made() {
    let store = Racing::far_away();
    let server = &servers(store.clone())[0];
    let who = Identity::new("ops");
    let make = async |parent: &str, kind: &str, body: serde_json::Value| {
        let made = server.create(parent, kind, &body, &who).await;
        assert!(made.is_ok(), "{:?}", made.err());
    };
    make("", "projects", json!({"id": "p1"})).await;
    let network = json!({"id": "default", "spec": {"vni": 7000, "mtu": 1450}});
    make("projects/p1", "networks", network).await;
    // Whoever made it has not come to its subnet yet.
    let key = "/cell-1/networks/projects/p1/networks/default".to_string();
    store.late.lock().unwrap().replace(key);
    let guest = json!({"id": "web", "spec": {"vcpus": 1, "memory_mib": 512}});
    make("projects/p1", "instances", guest).await;
    assert!(store.late.lock().unwrap().is_none());

    let subnets = store.list("/cell-1/subnets/").await.unwrap();
    let subnet: serde_json::Value = serde_json::from_slice(&subnets[0].value).unwrap();
    assert_eq!(subnet["spec"]["cidr"], "10.27.88.0/24");
}
