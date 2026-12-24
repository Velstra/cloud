//! What a caller is told when the state store goes away, and between which two
//! writes of one request it did.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use velstra_cloud_api::{
    Api, ApiError, Code, Identity, StaticTokenVerifier, TokenVerifier,
    sessions::{IdentityStore, StoreTokenVerifier},
};
use velstra_cloud_model::{
    idempotency::{CLAIM_LIFETIME_MS, Replay},
    meta::{Revision, Timestamp},
};
use velstra_cloud_store::{
    Admission, Entry, Event, Expect, MemoryStore, Page, Result, Store, StoreError,
};

/// A store that is away for some keys: every call, or the writes alone.
#[derive(Default)]
struct Away {
    inner: MemoryStore,
    unread: Mutex<Option<&'static str>>,
    unwritten: Mutex<Option<&'static str>>,
}

fn away(what: &Mutex<Option<&'static str>>, key: &str) -> Result<()> {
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
        away(&self.unwritten, key)?;
        self.inner.put(key, value, expect).await
    }
    async fn put_admitted(
        &self,
        key: &str,
        value: Vec<u8>,
        expect: Expect,
        admission: &Admission,
    ) -> Result<Revision> {
        away(&self.unwritten, key)?;
        self.inner.put_admitted(key, value, expect, admission).await
    }
    async fn delete(&self, key: &str, expect: Expect) -> Result<Revision> {
        away(&self.unwritten, key)?;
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
    let error = create().await.err().unwrap();
    assert!(error.message.contains("not carried out"), "{error}");
    *store.unwritten.lock().unwrap() = None;
    assert!(!create().await.unwrap().1);
    assert_eq!(names(&store, "security-groups").await.len(), 1);
}
