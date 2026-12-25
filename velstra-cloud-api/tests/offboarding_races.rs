//! A delete and a create of one name in the same moment, at two servers of the cell.

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};
use velstra_cloud_api::{Api, ApiResult, Code, Identity, StaticTokenVerifier};
use velstra_cloud_model::meta::Revision;
use velstra_cloud_store::{Admission, Entry, Event, Expect, MemoryStore, Page, Result, Store};

const ADA: &str = "/cell-1/users/users/ada";
const KEPT: &str = "/cell-1/kept-names/users/ada";
/// A project that cannot be read and names her: no delete of her can finish.
const SPOILT: &str = "/cell-1/projects/projects/p2";

type Stop = (oneshot::Sender<()>, oneshot::Receiver<()>);

/// Stops the next create or delete of a key until the test lets it go on.
#[derive(Default)]
struct Stepped {
    inner: MemoryStore,
    stops: Mutex<BTreeMap<(&'static str, &'static str), Stop>>,
}

impl Stepped {
    /// That it is there, and the switch that lets it go on.
    fn stop(
        &self,
        what: &'static str,
        key: &'static str,
    ) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (reached, is_reached) = oneshot::channel();
        let (go_on, goes_on) = oneshot::channel();
        let stop = (reached, goes_on);
        self.stops.lock().unwrap().insert((what, key), stop);
        (is_reached, go_on)
    }

    async fn step(&self, what: &'static str, key: &str) {
        let stop = {
            let mut stops = self.stops.lock().unwrap();
            let found = stops.keys().find(|(w, k)| *w == what && *k == key).copied();
            found.and_then(|found| stops.remove(&found))
        };
        if let Some((reached, goes_on)) = stop {
            let _ = reached.send(());
            let _ = goes_on.await;
        }
    }
}

#[async_trait]
impl Store for Stepped {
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
        self.step("create", key).await;
        self.inner.put_admitted(key, value, expect, admission).await
    }
    async fn delete(&self, key: &str, expect: Expect) -> Result<Revision> {
        self.step("delete", key).await;
        self.inner.delete(key, expect).await
    }
    fn watch(&self, prefix: &str, from: Option<Revision>) -> mpsc::Receiver<Event> {
        self.inner.watch(prefix, from)
    }
    async fn revision(&self) -> Result<Revision> {
        self.inner.revision().await
    }
}

fn ops() -> Identity {
    Identity::new("ops")
}

async fn make(api: &Api, kind: &str, id: &str, spec: Value) -> ApiResult<()> {
    let body = json!({ "id": id, "spec": spec });
    api.create("", kind, &body, &ops()).await.map(|_| ())
}

async fn make_ada(api: &Api) -> ApiResult<()> {
    make(api, "users", "ada", json!({})).await
}

async fn delete_ada(api: &Api) -> ApiResult<()> {
    let ada = "users/ada".parse().unwrap();
    api.delete(&ada, None, &ops()).await.map(|_| ())
}

async fn spoil(store: &Stepped) {
    let bindings = json!([{ "role": "viewer", "members": ["ada"] }]);
    let spoilt = json!({ "meta": { "name": "projects/p2" },
        "spec": { "quota": 7, "bindings": bindings } });
    let bytes = spoilt.to_string().into_bytes();
    store.put(SPOILT, bytes, Expect::Any).await.unwrap();
}

/// Two servers over one store, and an account that no delete can finish with.
async fn cell() -> (Arc<Stepped>, Api, Api) {
    let store = Arc::new(Stepped::default());
    let server = || {
        let verifier = Arc::new(StaticTokenVerifier::single("t"));
        Api::new(store.clone(), "eu", "cell-1", verifier).with_cell_admins(vec!["ops".into()])
    };
    let (one, other) = (server(), server());
    make_ada(&one).await.unwrap();
    spoil(&store).await;
    (store, one, other)
}

async fn in_time<T>(what: impl Future<Output = T>) -> T {
    let what = tokio::time::timeout(Duration::from_secs(20), what);
    what.await.expect("nothing waits for ever")
}

/// Whoever makes her while the old one goes gets the name later, or not at all.
fn is_kept(made: ApiResult<()>) {
    let refused = made.err().expect("her roles are still there");
    assert!(refused.message.contains("cannot be made yet"), "{refused}");
}

/// The create has looked, and found nothing left behind, before the delete began.
#[tokio::test]
async fn a_create_that_looked_before_the_delete_looks_again() {
    let (store, one, other) = cell().await;
    let (reached, go_on) = store.stop("create", ADA);
    let deleting = async {
        reached.await.unwrap();
        delete_ada(&other).await.unwrap_err();
        go_on.send(()).unwrap();
    };
    let (made, ()) = in_time(async { tokio::join!(make_ada(&one), deleting) }).await;
    is_kept(made);
}

/// It looks when the delete has begun, and the old one is still there.
#[tokio::test]
async fn a_create_does_not_wait_for_the_old_one_to_go() {
    let (store, one, other) = cell().await;
    let (delete_reached, delete_goes_on) = store.stop("delete", ADA);
    let (create_reached, create_goes_on) = store.stop("create", ADA);
    let deleting = tokio::spawn(async move { delete_ada(&other).await });
    in_time(delete_reached).await.unwrap();

    let making = make_ada(&one);
    tokio::pin!(making);
    let made = tokio::select! {
        made = &mut making => made,
        _ = create_reached => {
            delete_goes_on.send(()).unwrap();
            deleting.await.unwrap().unwrap_err();
            create_goes_on.send(()).unwrap();
            in_time(making).await
        }
    };
    assert_eq!(made.err().unwrap().code, Code::AlreadyExists);
}

/// A delete that is slow at its end says nothing about a later one of that name.
#[tokio::test]
async fn a_name_is_released_by_the_delete_that_kept_it() {
    let (store, one, other) = cell().await;
    store.delete(SPOILT, Expect::Any).await.unwrap();
    let (reached, go_on) = store.stop("delete", KEPT);
    let slow = tokio::spawn(async move { delete_ada(&other).await });
    in_time(reached).await.unwrap();

    make_ada(&one).await.unwrap();
    spoil(&store).await;
    delete_ada(&one).await.unwrap_err();
    go_on.send(()).unwrap();
    in_time(slow).await.unwrap().unwrap();
    is_kept(make_ada(&one).await);
}

/// Somebody else's changes in the same moment are no reason to refuse a delete.
#[tokio::test]
async fn a_delete_is_carried_out_beside_other_creates() {
    let (store, one, other) = cell().await;
    store.delete(SPOILT, Expect::Any).await.unwrap();
    let (reached, go_on) = store.stop("create", KEPT);
    let making = async {
        reached.await.unwrap();
        make(&other, "users", "bob", json!({})).await.unwrap();
        go_on.send(()).unwrap();
    };
    let (deleted, ()) = in_time(async { tokio::join!(delete_ada(&one), making) }).await;
    deleted.unwrap();
    assert!(store.get(KEPT).await.unwrap().is_none());
    make_ada(&one).await.unwrap();
}
