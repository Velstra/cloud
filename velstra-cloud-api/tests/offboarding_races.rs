//! The delete of a name, and in the same moment a create of it or a change that gives it
//! something, at two servers of the cell.

use std::{
    collections::BTreeMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::{
    sync::{mpsc, oneshot},
    task::JoinHandle,
};
use velstra_cloud_api::{Api, ApiResult, Code, Identity, StaticTokenVerifier};
use velstra_cloud_model::meta::Revision;
use velstra_cloud_store::{
    Admission, Entry, Event, Expect, MemoryStore, Page, Result, Store, StoreError,
};

const ADA: &str = "/cell-1/users/users/ada";
const KEPT: &str = "/cell-1/kept-names/users/ada";
/// A project that cannot be read and names her: no delete of her can finish.
const SPOILT: &str = "/cell-1/projects/projects/p2";

type Stop = (oneshot::Sender<()>, oneshot::Receiver<()>);

/// Stops the next create, put or delete of a key until the test lets it go on.
#[derive(Default)]
struct Stepped {
    inner: MemoryStore,
    stops: Mutex<BTreeMap<(&'static str, &'static str), Stop>>,
    /// The note that a name is kept can be written, and not be deleted.
    keeps_its_notes: AtomicBool,
    refused: AtomicUsize,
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
        self.step("put", key).await;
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
        if key == KEPT && self.keeps_its_notes.load(Ordering::Relaxed) {
            let before = self.refused.fetch_add(1, Ordering::Relaxed);
            assert!(before < 20, "it does not stop trying");
            return Err(StoreError::Backend("no space left".into()));
        }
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

fn server(store: &Arc<Stepped>) -> Api {
    let verifier = Arc::new(StaticTokenVerifier::single("t"));
    Api::new(store.clone(), "eu", "cell-1", verifier).with_cell_admins(vec!["ops".into()])
}

/// Two servers over one store, and an account that no delete can finish with.
async fn cell() -> (Arc<Stepped>, Api, Api) {
    let store = Arc::new(Stepped::default());
    let (one, other) = (server(&store), server(&store));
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
    let refused = made.expect_err("her roles are still there");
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

const P1: &str = "/cell-1/projects/projects/p1";
const FOLDER: &str = "/cell-1/folders/folders/f";
const IMAGE: &str = "/cell-1/images/projects/p1/images/i";

/// Two servers, a project with an image, and beside it an account and a project that
/// can be deleted.
async fn with_something_to_give() -> (Arc<Stepped>, Api, Api) {
    let (store, one, other) = cell().await;
    store.delete(SPOILT, Expect::Any).await.unwrap();
    for id in ["p1", "guests"] {
        make(&one, "projects", id, json!({})).await.unwrap();
    }
    let digest = format!("sha256:{}", "a".repeat(64));
    let spec = json!({ "digest": digest, "source_url": "https://example.invalid/i" });
    let image = json!({ "id": "i", "spec": spec });
    let made = one.create("projects/p1", "images", &image, &ops()).await;
    made.unwrap();
    (store, one, other)
}

fn roles_of(members: &[&str]) -> Value {
    json!({ "bindings": [{ "role": "viewer", "members": members }] })
}

/// One way to give a name something.
#[derive(Clone, Copy, Debug)]
enum Give {
    Role,
    RoleOnANewFolder,
    Image,
}

const EVERY_WAY: [Give; 3] = [Give::Role, Give::RoleOnANewFolder, Give::Image];

impl Give {
    /// What is written, and who gets it.
    fn of(self) -> (&'static str, &'static str) {
        match self {
            Self::Role => (P1, "users/ada"),
            Self::RoleOnANewFolder => (FOLDER, "users/ada"),
            Self::Image => (IMAGE, "projects/guests"),
        }
    }

    async fn carry_out(self, api: &Api) -> ApiResult<()> {
        let shared = json!({ "shared_with": ["guests"] });
        match self {
            Self::Role => change(api, "projects/p1", roles_of(&["ada"])).await,
            Self::RoleOnANewFolder => make(api, "folders", "f", roles_of(&["ada"])).await,
            Self::Image => change(api, "projects/p1/images/i", shared).await,
        }
    }

    /// The whole list once more, with somebody else in it as well.
    async fn save_with_another(self, api: &Api) -> ApiResult<()> {
        let shared = json!({ "shared_with": ["guests", "p1"] });
        match self {
            Self::Image => change(api, "projects/p1/images/i", shared).await,
            _ => change(api, "projects/p1", roles_of(&["ada", "bob"])).await,
        }
    }

    /// Whether what is stored names them.
    async fn is_stored(self, store: &Stepped) -> bool {
        let (key, name) = self.of();
        let id = name.split('/').next_back().unwrap();
        let stored = store.get(key).await.unwrap();
        let text = stored.map(|entry| String::from_utf8(entry.value).unwrap());
        text.is_some_and(|text| text.contains(&format!("\"{id}\"")))
    }
}

async fn change(api: &Api, name: &str, spec: Value) -> ApiResult<()> {
    let change = json!({ "spec": spec });
    let name = name.parse().unwrap();
    api.patch(&name, &change, None, &ops()).await.map(|_| ())
}

async fn delete(api: &Api, name: &str) -> ApiResult<()> {
    let name = name.parse().unwrap();
    api.delete(&name, None, &ops()).await.map(|_| ())
}

fn is_refused(given: ApiResult<()>, why: &str) {
    let refused = given.expect_err("it was meant for the one before");
    assert_eq!(refused.code, Code::FailedPrecondition, "{refused}");
    assert!(refused.message.contains(why), "{refused}");
}

/// It was judged before the delete, and is stored after it. Whether somebody else has
/// the name by then makes no difference.
#[tokio::test]
async fn what_was_given_to_the_one_before_is_not_left_for_the_next() {
    for give in EVERY_WAY {
        for is_made_again in [false, true] {
            let (store, one, other) = with_something_to_give().await;
            let (key, whom) = give.of();
            let (reached, go_on) = store.stop("create", key);
            let deleting = async {
                reached.await.unwrap();
                delete(&other, whom).await.unwrap();
                if is_made_again {
                    let (kind, id) = whom.split_once('/').unwrap();
                    make(&other, kind, id, json!({})).await.unwrap();
                }
                go_on.send(()).unwrap();
            };
            let both = async { tokio::join!(give.carry_out(&one), deleting) };
            let (given, ()) = in_time(both).await;
            is_refused(given, "was deleted while");
            assert!(!give.is_stored(&store).await, "{give:?}");
            // Sent again it is meant for whoever has the name, or gets it.
            give.carry_out(&one).await.unwrap();
            assert!(give.is_stored(&store).await, "{give:?}");
        }
    }
}

/// Another role for her, and by the time it is stored the next one of her name has one.
#[tokio::test]
async fn a_role_is_not_changed_for_the_next_one() {
    let (store, one, other) = with_something_to_give().await;
    Give::Role.carry_out(&one).await.unwrap();
    let (reached, go_on) = store.stop("create", P1);
    let deleting = async {
        reached.await.unwrap();
        delete_ada(&other).await.unwrap();
        make_ada(&other).await.unwrap();
        Give::Role.carry_out(&other).await.unwrap();
        go_on.send(()).unwrap();
    };
    let editor = json!({ "bindings": [{ "role": "editor", "members": ["ada"] }] });
    let changing = change(&one, "projects/p1", editor);
    let (changed, ()) = in_time(async { tokio::join!(changing, deleting) }).await;
    is_refused(changed, "was deleted while");
    let stored = store.get(P1).await.unwrap().unwrap().value;
    let stored: Value = serde_json::from_slice(&stored).unwrap();
    assert_eq!(stored["spec"]["bindings"], roles_of(&["ada"])["bindings"]);
}

/// It is judged when the delete has begun, and the old one is still there.
#[tokio::test]
async fn what_is_given_while_the_delete_runs_goes_with_it() {
    for give in EVERY_WAY {
        for is_in_time in [false, true] {
            let (store, one, other) = with_something_to_give().await;
            let (key, whom) = give.of();
            let gone = match whom {
                "users/ada" => ADA,
                _ => "/cell-1/projects/projects/guests",
            };
            let (delete_reached, delete_goes_on) = store.stop("delete", gone);
            let deleting = tokio::spawn(async move { delete(&other, whom).await });
            in_time(delete_reached).await.unwrap();
            if is_in_time {
                give.carry_out(&one).await.unwrap();
                delete_goes_on.send(()).unwrap();
                in_time(deleting).await.unwrap().unwrap();
            } else {
                let (reached, go_on) = store.stop("create", key);
                let deleted = async {
                    reached.await.unwrap();
                    delete_goes_on.send(()).unwrap();
                    deleting.await.unwrap().unwrap();
                    go_on.send(()).unwrap();
                };
                let both = async { tokio::join!(give.carry_out(&one), deleted) };
                let (given, ()) = in_time(both).await;
                is_refused(given, "was deleted while");
            }
            assert!(!give.is_stored(&store).await, "{give:?} {is_in_time}");
        }
    }
}

/// A list is saved as a whole, also with the names that were in it before.
#[tokio::test]
async fn a_list_that_is_saved_does_not_bring_a_deleted_name_back() {
    let (store, one, other) = with_something_to_give().await;
    let roles = roles_of(&["ada", "bob"]);
    change(&one, "projects/p1", roles).await.unwrap();
    let (reached, go_on) = store.stop("create", P1);
    let deleting = async {
        reached.await.unwrap();
        delete_ada(&other).await.unwrap();
        go_on.send(()).unwrap();
    };
    let saving = change(&one, "projects/p1", roles_of(&["ada", "bob", "eve"]));
    let (saved, ()) = in_time(async { tokio::join!(saving, deleting) }).await;
    is_refused(saved, "was deleted while");
    assert!(!Give::Role.is_stored(&store).await);
    let without_her = roles_of(&["bob", "eve"]);
    change(&one, "projects/p1", without_her).await.unwrap();
}

/// The list has the name since before the delete. Whoever saves it as it was does not
/// bring the name back, whether the delete has come to this list already or not.
#[tokio::test]
async fn a_list_that_is_saved_while_a_name_is_taken_away_does_not_keep_it() {
    for give in [Give::Role, Give::Image] {
        for has_come_to_it in [false, true] {
            let (store, one, other) = with_something_to_give().await;
            give.carry_out(&one).await.unwrap();
            let (key, whom) = give.of();
            let kept = match whom {
                "users/ada" => KEPT,
                _ => "/cell-1/kept-names/projects/guests",
            };
            let step = if has_come_to_it {
                ("delete", kept)
            } else {
                ("put", key)
            };
            let delete = async move { delete(&other, whom).await };
            let delete = Halted::at(&store, step, delete).await;

            let (reached, go_on) = store.stop("create", key);
            let saving = give.save_with_another(&one);
            tokio::pin!(saving);
            let saved = tokio::select! {
                saved = &mut saving => {
                    delete.goes_on().await.unwrap();
                    saved
                }
                _ = reached => {
                    delete.goes_on().await.unwrap();
                    go_on.send(()).unwrap();
                    in_time(saving).await
                }
            };
            assert!(!give.is_stored(&store).await, "{give:?} {has_come_to_it}");
            is_refused(saved, "not all taken away");
        }
    }
}

/// What it was given would be taken away with the rest. That goes for a list as well
/// that has named it all along.
#[tokio::test]
async fn a_name_that_is_kept_is_given_nothing() {
    let (store, one, other) = with_something_to_give().await;
    Give::Role.carry_out(&one).await.unwrap();
    let with_her = store.get(P1).await.unwrap().unwrap().value;
    spoil(&store).await;
    delete_ada(&other).await.unwrap_err();
    is_refused(Give::Role.carry_out(&one).await, "not all taken away");
    let others = roles_of(&["bob"]);
    change(&one, "projects/p1", others).await.unwrap();

    store.put(P1, with_her, Expect::Any).await.unwrap();
    let and_bob = roles_of(&["ada", "bob"]);
    let saved = change(&one, "projects/p1", and_bob).await;
    is_refused(saved, "not all taken away");
    store.delete(SPOILT, Expect::Any).await.unwrap();
    assert_eq!(delete_ada(&other).await.unwrap_err().code, Code::NotFound);
    assert!(!Give::Role.is_stored(&store).await);
    Give::Role.carry_out(&one).await.unwrap();
}

/// A step of a server that has got as far as the test let it.
struct Halted<T> {
    task: JoinHandle<T>,
    go_on: oneshot::Sender<()>,
}

impl<T: Send + 'static> Halted<T> {
    async fn at(
        store: &Stepped,
        (what, key): (&'static str, &'static str),
        step: impl Future<Output = T> + Send + 'static,
    ) -> Self {
        let (reached, go_on) = store.stop(what, key);
        let task = tokio::spawn(step);
        in_time(reached).await.unwrap();
        Self { task, go_on }
    }

    async fn goes_on(self) -> T {
        self.go_on.send(()).unwrap();
        in_time(self.task).await.unwrap()
    }

    /// The account is gone, and the server that deleted it does nothing more.
    async fn cut_off_after_it(self, store: &Stepped) {
        let (reached, _never) = store.stop("create", KEPT);
        self.go_on.send(()).unwrap();
        in_time(reached).await.unwrap();
        self.task.abort();
        assert!(self.task.await.is_err_and(|error| error.is_cancelled()));
        assert!(store.get(ADA).await.unwrap().is_none());
    }
}

/// The delete was cut off when the account was gone, and a create does the rest.
#[tokio::test]
async fn a_create_that_finishes_a_delete_leaves_nothing_behind_it() {
    let (store, one, other) = with_something_to_give().await;
    let third = server(&store);
    let delete = async move { delete_ada(&other).await };
    let delete = Halted::at(&store, ("delete", ADA), delete).await;
    let give = async move { Give::Role.carry_out(&one).await };
    let give = Halted::at(&store, ("create", P1), give).await;
    delete.cut_off_after_it(&store).await;

    let create = async move { make_ada(&third).await };
    let create = Halted::at(&store, ("create", ADA), create).await;
    is_refused(give.goes_on().await, "was deleted while");
    create.goes_on().await.unwrap();
    assert!(!Give::Role.is_stored(&store).await);
}

/// Or a second delete does it, that had begun when the account was still there.
#[tokio::test]
async fn a_delete_that_finishes_another_leaves_nothing_behind_it() {
    let (store, one, other) = with_something_to_give().await;
    let third = server(&store);
    let first = async move { delete_ada(&other).await };
    let first = Halted::at(&store, ("delete", ADA), first).await;
    let second = async move { delete_ada(&third).await };
    let second = Halted::at(&store, ("delete", ADA), second).await;
    let give = async move { Give::Role.carry_out(&one).await };
    let give = Halted::at(&store, ("create", P1), give).await;
    first.cut_off_after_it(&store).await;

    assert_eq!(second.goes_on().await.unwrap_err().code, Code::NotFound);
    assert!(store.get(KEPT).await.unwrap().is_none());
    is_refused(give.goes_on().await, "was deleted while");
    assert!(!Give::Role.is_stored(&store).await);
}

/// Nothing is left but the note itself. The create says so, and the next one goes on
/// from there.
#[tokio::test]
async fn a_create_does_not_try_for_ever_to_release_a_name() {
    let (store, one, other) = with_something_to_give().await;
    Give::Role.carry_out(&one).await.unwrap();
    store.keeps_its_notes.store(true, Ordering::Relaxed);
    delete_ada(&other).await.unwrap();
    assert!(!Give::Role.is_stored(&store).await);
    for _ in 0..2 {
        let refused = in_time(make_ada(&one)).await.unwrap_err();
        assert!(refused.message.contains("cannot be made yet"), "{refused}");
        assert!(
            refused.message.contains("could not be released"),
            "{refused}"
        );
        assert!(store.get(ADA).await.unwrap().is_none());
    }
    store.keeps_its_notes.store(false, Ordering::Relaxed);
    make_ada(&one).await.unwrap();
}

/// Another delete of the name has begun since. That is no error: the create looks again.
#[tokio::test]
async fn a_create_that_does_not_release_the_name_itself_goes_on() {
    let (store, one, other) = with_something_to_give().await;
    delete_ada(&one).await.unwrap();
    let note = b"{}".to_vec();
    store.put(KEPT, note, Expect::Absent).await.unwrap();
    let create = async move { make_ada(&one).await };
    let create = Halted::at(&store, ("delete", KEPT), create).await;
    let delete = async move { delete_ada(&other).await };
    let delete = Halted::at(&store, ("delete", KEPT), delete).await;
    create.goes_on().await.unwrap();
    assert_eq!(delete.goes_on().await.unwrap_err().code, Code::NotFound);
    assert!(store.get(KEPT).await.unwrap().is_none());
}
