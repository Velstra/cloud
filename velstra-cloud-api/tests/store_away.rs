//! What a caller is told when the state store goes away, and between which two
//! writes of one request it did.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use velstra_cloud_api::{
    Api, ApiError, Code, Identity, StaticTokenVerifier, TokenVerifier, noting,
    sessions::{IdentityStore, StoreTokenVerifier},
};
use velstra_cloud_model::{
    idempotency::{CLAIM_LIFETIME_MS, Replay},
    meta::{ResourceName, Revision, Timestamp},
    place::CellName,
};
use velstra_cloud_store::{
    Admission, Entry, Event, Expect, MemoryStore, Page, Result, Store, StoreError,
};

type Part = Mutex<Option<&'static str>>;

/// A store that is away for some keys: every call, or the writes alone.
#[derive(Default)]
struct Away {
    inner: MemoryStore,
    unread: Part,
    unwritten: Part,
    /// Writes it answers with an error of its own, although it is there.
    broken: Part,
    /// Writes it takes and never answers. They are made when the test says so.
    unanswered: Part,
    late: Mutex<Vec<(String, Vec<u8>, Expect)>>,
}

impl Away {
    fn refuse(&self, key: &str) -> Result<()> {
        away(&self.unwritten, key)?;
        match self.broken.lock().unwrap().is_some_and(|p| key.contains(p)) {
            true => Err(StoreError::Backend("unexpected answer".into())),
            false => Ok(()),
        }
    }

    fn take_for_later(&self, key: &str, value: &[u8], expect: Expect) -> Result<()> {
        let unanswered = *self.unanswered.lock().unwrap();
        if !unanswered.is_some_and(|part| key.contains(part)) {
            return Ok(());
        }
        let write = (key.to_string(), value.to_vec(), expect);
        self.late.lock().unwrap().push(write);
        Err(StoreError::Unavailable {
            may_be_done: true,
            why: "no answer".into(),
        })
    }

    async fn make_the_late_writes(&self) {
        let late = std::mem::take(&mut *self.late.lock().unwrap());
        assert!(!late.is_empty(), "nothing was sent");
        for (key, value, expect) in late {
            self.inner.put(&key, value, expect).await.unwrap();
        }
    }
}

fn away(what: &Part, key: &str) -> Result<()> {
    if what.lock().unwrap().is_some_and(|part| key.contains(part)) {
        return Err(StoreError::Unavailable {
            may_be_done: false,
            why: "connect to https://private-store.example:2379: refused".into(),
        });
    }
    Ok(())
}

#[async_trait]
impl Store for Away {
    async fn get(&self, key: &str) -> Result<Option<Entry>> {
        away(&self.unread, key)?;
        self.inner.get(key).await
    }
    async fn list(&self, prefix: &str) -> Result<Vec<Entry>> {
        away(&self.unread, prefix)?;
        self.inner.list(prefix).await
    }
    async fn list_at(&self, prefix: &str) -> Result<(Vec<Entry>, Revision)> {
        away(&self.unread, prefix)?;
        self.inner.list_at(prefix).await
    }
    async fn list_page(&self, prefix: &str, after: Option<&str>, limit: usize) -> Result<Page> {
        away(&self.unread, prefix)?;
        self.inner.list_page(prefix, after, limit).await
    }
    async fn put(&self, key: &str, value: Vec<u8>, expect: Expect) -> Result<Revision> {
        self.refuse(key)?;
        self.take_for_later(key, &value, expect)?;
        self.inner.put(key, value, expect).await
    }
    async fn put_admitted(
        &self,
        key: &str,
        value: Vec<u8>,
        expect: Expect,
        admission: &Admission,
    ) -> Result<Revision> {
        self.refuse(key)?;
        self.take_for_later(key, &value, expect)?;
        self.inner.put_admitted(key, value, expect, admission).await
    }
    async fn delete(&self, key: &str, expect: Expect) -> Result<Revision> {
        self.refuse(key)?;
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

async fn cell() -> (Arc<Away>, Api) {
    let store = Arc::new(Away::default());
    let verifier = Arc::new(StaticTokenVerifier::single("t"));
    let api =
        Api::new(store.clone(), "eu", "cell-1", verifier).with_cell_admins(vec!["ops".into()]);
    api.create("", "projects", &json!({"id": "p1", "spec": {}}), &ops())
        .await
        .unwrap();
    (store, api)
}

async fn names(store: &Away, kind: &str) -> Vec<String> {
    let found = store.inner.list(&format!("/cell-1/{kind}/")).await.unwrap();
    found.into_iter().map(|e| e.key).collect()
}

/// Says that the object is there, and nothing that makes a client send it again.
fn says_it_exists(error: &ApiError, name: &str) {
    assert_eq!(error.code, Code::Unavailable);
    assert!(
        error.message.contains(&format!("{name} exists now")),
        "{error}"
    );
    for untrue in ["not carried out", "retry", "private-store"] {
        assert!(!error.message.contains(untrue), "{error}");
    }
}

#[tokio::test]
async fn a_create_without_its_operation_says_that_the_object_exists() {
    let (store, api) = cell().await;
    *store.unwritten.lock().unwrap() = Some("/operations/");
    let body = json!({"id": "web", "spec": {"rules": []}});
    let error = api
        .create("projects/p1", "security-groups", &body, &ops())
        .await
        .err()
        .unwrap();
    assert_eq!(names(&store, "security-groups").await.len(), 1);
    says_it_exists(&error, "projects/p1/security-groups/web");
}

#[tokio::test]
async fn a_machine_without_its_credential_says_where_to_get_one() {
    let (store, api) = cell().await;
    for kind in ["nodes", "pools"] {
        *store.unwritten.lock().unwrap() = Some("/node-credentials/");
        let error = api
            .create("", kind, &json!({"id": "m1", "spec": {}}), &ops())
            .await
            .err()
            .unwrap();
        says_it_exists(&error, &format!("{kind}/m1"));
        let way_on = format!("/api/v1/{kind}/m1:issueCredential");
        assert!(error.message.contains(&way_on), "{error}");
    }
}

#[tokio::test]
async fn a_change_that_cannot_be_read_back_says_that_it_is_made() {
    let (store, api) = cell().await;
    let body = json!({"id": "web", "spec": {"rules": []}});
    api.create("projects/p1", "security-groups", &body, &ops())
        .await
        .unwrap();
    let name = "projects/p1/security-groups/web".parse().unwrap();
    // The members of a group are read from the ports when it is answered.
    *store.unread.lock().unwrap() = Some("/ports/");
    let patch = json!({"meta": {"labels": {"tier": "front"}}});
    let error = api.patch(&name, &patch, None, &ops()).await.err().unwrap();
    assert_eq!(error.code, Code::Unavailable);
    assert!(error.message.contains("is changed"), "{error}");
    assert!(!error.message.contains("not carried out"), "{error}");
    let stored = store.inner.list("/cell-1/security-groups/").await.unwrap();
    let stored: Value = serde_json::from_slice(&stored[0].value).unwrap();
    assert_eq!(stored["meta"]["labels"]["tier"], "front");
}

/// Every request with a token asks here first.
#[tokio::test]
async fn a_token_that_cannot_be_looked_up_is_an_outage_and_not_a_fault() {
    let store = Arc::new(Away::default());
    let identity = IdentityStore::new(store.clone(), "eu", "cell-1");
    let verifier = StoreTokenVerifier::new(identity);
    assert_eq!(
        verifier.verify("t").await.unwrap_err().code,
        Code::Unauthenticated
    );
    for kind in ["/sessions/", "/node-credentials/", "/service-credentials/"] {
        *store.unread.lock().unwrap() = Some(kind);
        let error = verifier.verify("t").await.unwrap_err();
        assert_eq!(error.code, Code::Unavailable, "{kind}: {error}");
        assert!(!error.message.contains("private-store"), "{error}");
    }
}

#[tokio::test]
async fn a_password_whose_old_sessions_stay_open_says_so() {
    let store = Arc::new(Away::default());
    let identity = IdentityStore::new(store.clone(), "eu", "cell-1");
    let (old, new) = ("correct horse battery", "staple correct horse");
    identity.bootstrap_admin("ada", old).await.unwrap();
    identity.sign_in("ada", old).await.unwrap();

    for part in [&store.unread, &store.unwritten] {
        *part.lock().unwrap() = Some("/sessions/");
        let error = identity.set_password("ada", new).await.unwrap_err();
        assert_eq!(error.code, Code::Unavailable, "{error}");
        assert!(error.message.contains("is changed"), "{error}");
        assert!(!error.message.contains("not carried out"), "{error}");
        *part.lock().unwrap() = None;
        assert_eq!(names(&store, "sessions").await.len(), 1);
    }
    identity.set_password("ada", new).await.unwrap();
    assert!(names(&store, "sessions").await.is_empty());
    identity.sign_in("ada", new).await.unwrap();
}

/// A port is made before the guest is, and one for a name that is taken would
/// stay as long as the guest that has it.
#[tokio::test]
async fn a_guest_whose_name_is_taken_leaves_no_port() {
    let (store, api) = cell().await;
    let guest = json!({"id": "g1", "spec": {"vcpus": 1, "memory_mib": 512,
        "image": "projects/p1/images/debian", "root_disk_gib": 1}});
    api.create("projects/p1", "instances", &guest, &ops())
        .await
        .unwrap();
    let error = api
        .create("projects/p1", "instances", &guest, &ops())
        .await
        .err()
        .unwrap();
    assert_eq!(error.code, Code::AlreadyExists, "{error}");
    assert!(error.message.contains("g1"), "{error}");
    assert_eq!(names(&store, "ports").await.len(), 1);
}

/// As if the attempt that wrote it had been cut off three minutes ago.
async fn let_the_claim_age(store: &Away) {
    let held = store.inner.list("/cell-1/idempotency/").await.unwrap();
    assert_eq!(held.len(), 1, "the key was given back");
    let mut claim: Replay = serde_json::from_slice(&held[0].value).unwrap();
    claim.at = Timestamp(Timestamp::now().0 - CLAIM_LIFETIME_MS - 1_000);
    let value = serde_json::to_vec(&claim).unwrap();
    store
        .inner
        .put(&held[0].key, value, Expect::Any)
        .await
        .unwrap();
}

#[tokio::test]
async fn a_retry_with_the_key_finishes_what_the_first_attempt_made() {
    let (store, api) = cell().await;
    let body = json!({"spec": {"rules": []}});
    let who = ops();
    let create = || api.create_with_key("projects/p1", "security-groups", &body, &who, Some("k"));
    *store.unwritten.lock().unwrap() = Some("/operations/");
    create().await.err().expect("no operation can be made");
    *store.unwritten.lock().unwrap() = None;

    let early = create().await.err().expect("the first may still be at it");
    assert_eq!(early.code, Code::Aborted, "{early}");
    let_the_claim_age(&store).await;
    let (created, replayed) = create().await.unwrap();
    assert!(replayed);
    let made = names(&store, "security-groups").await;
    assert_eq!(
        made,
        [format!("/cell-1/security-groups/{}", created.target)]
    );
    let (again, _) = create().await.unwrap();
    assert_eq!(
        again.operation["meta"]["name"],
        created.operation["meta"]["name"]
    );
    assert_eq!(names(&store, "security-groups").await.len(), 1);
}

/// Nothing was made, so the key is free at once.
#[tokio::test]
async fn a_create_that_made_nothing_gives_the_key_back() {
    let (store, api) = cell().await;
    let body = json!({"spec": {"rules": []}});
    let who = ops();
    let create = || api.create_with_key("projects/p1", "security-groups", &body, &who, Some("k"));
    *store.unwritten.lock().unwrap() = Some("/security-groups/");
    let error = noting(create()).await.err().unwrap();
    assert!(error.message.contains("not carried out"), "{error}");
    *store.unwritten.lock().unwrap() = None;
    assert!(!create().await.unwrap().1);
    assert_eq!(names(&store, "security-groups").await.len(), 1);
}

/// The store took the write and nobody saw the answer. A read that finds nothing
/// yet is then no proof that nothing comes.
#[tokio::test]
async fn a_create_that_is_made_after_its_answer_was_lost_is_made_once() {
    let (store, api) = cell().await;
    let body = json!({"spec": {"rules": []}});
    let who = ops();
    let create = || api.create_with_key("projects/p1", "security-groups", &body, &who, Some("k"));
    *store.unanswered.lock().unwrap() = Some("/security-groups/");
    let error = noting(create()).await.err().unwrap();
    assert!(error.message.contains("may have been made"), "{error}");
    *store.unanswered.lock().unwrap() = None;

    let early = create().await.err().expect("nobody knows yet");
    assert_eq!(early.code, Code::Aborted, "{early}");
    store.make_the_late_writes().await;
    let_the_claim_age(&store).await;
    let (created, replayed) = create().await.unwrap();
    assert!(replayed);
    assert_eq!(
        names(&store, "security-groups").await,
        [format!("/cell-1/security-groups/{}", created.target)]
    );
}

/// Only another attempt is a reason to say that there is one.
#[tokio::test]
async fn a_key_that_cannot_be_claimed_says_whose_fault_it_is() {
    let (store, api) = cell().await;
    let body = json!({"spec": {"rules": []}});
    let who = ops();
    let create = || api.create_with_key("projects/p1", "security-groups", &body, &who, Some("k"));
    let part = Some("/idempotency/");
    *store.unwritten.lock().unwrap() = part;
    let error = noting(create()).await.err().unwrap();
    assert_eq!(error.code, Code::Unavailable, "{error}");
    assert!(error.message.contains("not carried out"), "{error}");
    *store.unwritten.lock().unwrap() = None;

    *store.broken.lock().unwrap() = part;
    let error = noting(create()).await.err().unwrap();
    assert_eq!(error.code, Code::Internal, "{error}");
    *store.broken.lock().unwrap() = None;

    *store.unanswered.lock().unwrap() = part;
    let error = noting(create()).await.err().unwrap();
    assert_eq!(error.code, Code::Unavailable, "{error}");
    for said in ["made nothing", "after 2 minutes"] {
        assert!(error.message.contains(said), "{error}");
    }
    *store.unanswered.lock().unwrap() = None;
    assert!(names(&store, "security-groups").await.is_empty());

    store.make_the_late_writes().await;
    let held = create().await.err().expect("the claim is there");
    assert_eq!(held.code, Code::Aborted, "{held}");
    let_the_claim_age(&store).await;
    create().await.unwrap();
    assert_eq!(names(&store, "security-groups").await.len(), 1);
}

/// A write whose answer was lost is named, also when it is not the one that ends the
/// request.
#[tokio::test]
async fn a_write_that_may_be_made_is_named() {
    let (store, api) = cell().await;
    let guest = json!({"id": "g1", "spec": {"vcpus": 1, "memory_mib": 512,
        "image": "projects/p1/images/debian", "root_disk_gib": 1}});
    let create = async || {
        noting(api.create("projects/p1", "instances", &guest, &ops()))
            .await
            .err()
            .unwrap()
    };
    *store.unanswered.lock().unwrap() = Some("/instances/");
    let error = create().await;
    let named = "This may have been written: projects/p1/instances/g1.";
    assert!(error.message.contains(named), "{error}");
    assert!(error.message.contains("This was written before"), "{error}");

    // And one that is swallowed on the way.
    let is_away = || {
        ApiError::from(StoreError::Unavailable {
            may_be_done: false,
            why: String::new(),
        })
    };
    *store.unanswered.lock().unwrap() = Some("/security-groups/");
    let (before, after) = noting(async {
        let before = is_away();
        let body = json!({"id": "web", "spec": {"rules": []}});
        let who = ops();
        let made = api.create("projects/p1", "security-groups", &body, &who);
        assert!(made.await.is_err());
        (before, is_away())
    })
    .await;
    assert!(before.message.contains("not carried out"), "{before}");
    assert!(!after.message.contains("not carried out"), "{after}");
    assert!(after.message.contains("security-groups/web"), "{after}");
}

/// The two attempts can be hours apart, and a right that was taken away in
/// between is not to be had with an old key.
#[tokio::test]
async fn a_retry_with_the_key_needs_the_right_it_needs_now() {
    let (store, api) = cell().await;
    let project = "projects/p1".parse().unwrap();
    let eve = Identity::new("eve");
    let member = async |members: Value| {
        let bindings = json!([{"role": "admin", "members": members}]);
        let patch = json!({"spec": {"bindings": bindings}});
        api.patch(&project, &patch, None, &ops()).await.unwrap();
    };
    member(json!(["eve"])).await;
    let body = json!({"spec": {"rules": []}});
    let create = || api.create_with_key("projects/p1", "security-groups", &body, &eve, Some("k"));
    let operations = async || names(&store, "operations").await.len();
    *store.unwritten.lock().unwrap() = Some("/operations/");
    create().await.err().expect("no operation can be made");
    *store.unwritten.lock().unwrap() = None;
    let_the_claim_age(&store).await;

    member(json!(["bob"])).await;
    let before = operations().await;
    let refused = create().await.err().expect("eve is no member any more");
    assert_eq!(refused.code, Code::PermissionDenied, "{refused}");
    assert_eq!(operations().await, before);

    // And the refusal cost the key nothing.
    member(json!(["eve"])).await;
    assert!(create().await.unwrap().1);
    assert_eq!(names(&store, "security-groups").await.len(), 1);
}

/// A guest brings its port, and in a new project the network and the subnet too.
#[tokio::test]
async fn a_guest_that_fails_after_its_port_says_what_was_made() {
    let (store, api) = cell().await;
    let guest = json!({"id": "g1", "spec": {"vcpus": 1, "memory_mib": 512,
        "image": "projects/p1/images/debian", "root_disk_gib": 1}});
    let create = async |api: &Api| {
        noting(api.create("projects/p1", "instances", &guest, &ops()))
            .await
            .err()
            .unwrap()
    };
    *store.unwritten.lock().unwrap() = Some("/networks/");
    let error = create(&api).await;
    assert!(error.message.contains("not carried out"), "{error}");
    for part in [&store.unwritten, &store.broken] {
        *store.unwritten.lock().unwrap() = None;
        *part.lock().unwrap() = Some("/instances/");
        let error = create(&api).await;
        let ports = names(&store, "ports").await;
        let is_named = |key: &String| error.message.contains(key.rsplit('/').next().unwrap());
        assert_eq!(ports.iter().filter(|p| is_named(p)).count(), 1, "{error}");
        assert!(error.message.contains("only in part"), "{error}");
        assert!(!error.message.contains("not carried out"), "{error}");
    }
}

/// The same through the door that clients use.
#[tokio::test]
async fn both_answers_reach_a_client() {
    use axum::{body::Body, http::Request};
    use tower::ServiceExt;
    let (store, api) = cell().await;
    let router = velstra_cloud_api::server(api.with_cell_admins(vec!["t".into(), "dev".into()]));
    let post = |id: &str| {
        let body = json!({"id": id, "spec": {"vcpus": 1, "memoryMib": 512,
            "image": "projects/p1/images/debian", "rootDiskGib": 1}});
        Request::post("/api/v1/projects/p1/instances")
            .header("authorization", "Bearer t")
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap()
    };
    for (part, says) in [
        ("/networks/", "not carried out"),
        ("/instances/", "only in part"),
    ] {
        *store.unwritten.lock().unwrap() = Some(part);
        let answer = router.clone().oneshot(post("g1")).await.unwrap();
        assert_eq!(answer.status(), 503);
        let bytes = axum::body::to_bytes(answer.into_body(), 1 << 16).await;
        let said = String::from_utf8(bytes.unwrap().to_vec()).unwrap();
        assert!(said.contains(says), "{said}");
    }
}

/// "Stopped answering" is said of a store that did.
#[tokio::test]
async fn an_answer_names_the_error_there_was() {
    let (store, api) = cell().await;
    *store.broken.lock().unwrap() = Some("/operations/");
    let body = json!({"id": "web", "spec": {"rules": []}});
    let error = api
        .create("projects/p1", "security-groups", &body, &ops())
        .await
        .err()
        .unwrap();
    assert_eq!(error.code, Code::Internal, "{error}");
    assert!(error.message.contains("security-groups/web exists now"));
    assert!(!error.message.contains("stopped answering"), "{error}");
}

/// Whoever ends sessions relies on it, whatever the store's error was.
#[tokio::test]
async fn a_session_that_may_be_open_is_not_reported_as_ended() {
    let store = Arc::new(Away::default());
    let identity = IdentityStore::new(store.clone(), "eu", "cell-1");
    let password = "correct horse battery";
    identity.bootstrap_admin("ada", password).await.unwrap();
    let ada = identity.sign_in("ada", password).await.unwrap();
    identity.sign_in("ada", password).await.unwrap();

    *store.broken.lock().unwrap() = Some("/sessions/");
    let new = "staple correct horse";
    let error = identity.set_password("ada", new).await.unwrap_err();
    assert_eq!(error.code, Code::Internal, "{error}");
    assert!(error.message.contains("may still be good"), "{error}");
    assert!(!error.message.contains("stopped answering"), "{error}");
    identity.revoke_all("ada").await.unwrap_err();
    identity.sign_out(&ada.token).await.unwrap_err();
    let name = ResourceName::parse("users/ada").unwrap();
    let account = CellName::of("users", &name).unwrap();
    identity.forget(&account).await.unwrap_err();
    assert_eq!(names(&store, "sessions").await.len(), 2);
    // What could be taken away is.
    assert!(names(&store, "credentials").await.is_empty());

    *store.broken.lock().unwrap() = None;
    assert_eq!(identity.revoke_all("ada").await.unwrap(), 2);
    identity.sign_out(&ada.token).await.unwrap();
}

#[tokio::test]
async fn a_deleted_account_or_machine_that_leaves_a_way_in_says_so() {
    let (store, api) = cell().await;
    let body = json!({"id": "ada", "spec": {}});
    api.create("", "users", &body, &ops()).await.unwrap();
    let password = "correct horse battery";
    api.identity().set_password("ada", password).await.unwrap();
    api.identity().sign_in("ada", password).await.unwrap();
    let ada = "users/ada".parse().unwrap();
    *store.broken.lock().unwrap() = Some("/sessions/");
    let error = api.delete(&ada, None, &ops()).await.err().unwrap();
    assert!(error.message.contains("Send the delete again"), "{error}");
    assert!(names(&store, "users").await.is_empty());
    assert_eq!(names(&store, "sessions").await.len(), 1);
    *store.broken.lock().unwrap() = None;
    let gone = api.delete(&ada, None, &ops()).await.err().unwrap();
    assert_eq!(gone.code, Code::NotFound, "{gone}");
    assert!(names(&store, "sessions").await.is_empty());

    let body = json!({"id": "n1", "spec": {}});
    api.create("", "nodes", &body, &ops()).await.unwrap();
    *store.broken.lock().unwrap() = Some("/node-credentials/");
    let node = "nodes/n1".parse().unwrap();
    let error = api.delete(&node, None, &ops()).await.err().unwrap();
    assert!(error.message.contains("nodes/n1/credentials"), "{error}");
    assert_eq!(names(&store, "node-credentials").await.len(), 1);
}

/// Every part that may be left makes the delete an error, and sending it again takes
/// that part away.
#[tokio::test]
async fn a_deleted_account_that_leaves_a_token_or_a_role_says_so() {
    for part in ["/service-credentials/", "/projects/", "/folders/"] {
        let (store, api) = cell().await;
        let body = json!({"id": "ci", "spec": {"service": true}});
        api.create("", "users", &body, &ops()).await.unwrap();
        let identity = api.identity();
        identity.mint_service_credential("ci", "").await.unwrap();
        let roles = json!({"bindings": [{"role": "viewer", "members": ["ci"]}]});
        let folder = json!({"id": "f1", "spec": roles});
        api.create("", "folders", &folder, &ops()).await.unwrap();
        let patch = json!({"spec": roles});
        let p1 = "projects/p1".parse().unwrap();
        api.patch(&p1, &patch, None, &ops()).await.unwrap();

        *store.broken.lock().unwrap() = Some(part);
        let ci = "users/ci".parse().unwrap();
        let error = api.delete(&ci, None, &ops()).await.err().unwrap();
        assert!(error.message.contains("Send the delete again"), "{error}");
        assert!(names(&store, "users").await.is_empty());
        let what_is_left = async || {
            let mut left = names(&store, "service-credentials").await.len();
            for kind in ["projects", "folders"] {
                let all = store.inner.list(&format!("/cell-1/{kind}/")).await.unwrap();
                let binds = |e: &Entry| String::from_utf8_lossy(&e.value).contains("\"ci\"");
                left += all.iter().filter(|e| binds(e)).count();
            }
            left
        };
        assert_eq!(what_is_left().await, 1, "{part}: the others are gone");
        *store.broken.lock().unwrap() = None;
        let gone = api.delete(&ci, None, &ops()).await.err().unwrap();
        assert_eq!(gone.code, Code::NotFound, "{gone}");
        assert_eq!(what_is_left().await, 0, "{part}");
    }
}
