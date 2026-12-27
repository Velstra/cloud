//! A name that is given again: whoever has it next gets nothing of the one before.

use std::sync::Arc;

use serde_json::{Value, json};
use velstra_cloud_api::{Api, Code, Identity, StaticTokenVerifier};
use velstra_cloud_model::ResourceName;
use velstra_cloud_store::{Expect, MemoryStore, Store};

const PASSWORD: &str = "correct horse battery";

fn ops() -> Identity {
    Identity::new("ops")
}

async fn cell() -> (Arc<MemoryStore>, Api) {
    let store = Arc::new(MemoryStore::new());
    let verifier = Arc::new(StaticTokenVerifier::single("t"));
    let api =
        Api::new(store.clone(), "eu", "cell-1", verifier).with_cell_admins(vec!["ops".into()]);
    (store, api)
}

async fn make(api: &Api, kind: &str, id: &str, spec: Value) {
    let body = json!({ "id": id, "spec": spec });
    api.create("", kind, &body, &ops()).await.unwrap();
}

/// The first one of this name is gone, and what was made for it is still stored: a
/// delete that could not finish, or a token made in the same moment.
async fn give_the_name_again(store: &MemoryStore, api: &Api, id: &str, spec: Value) {
    let mut kept = Vec::new();
    for kind in ["credentials", "sessions", "service-credentials"] {
        kept.extend(store.list(&format!("/cell-1/{kind}/")).await.unwrap());
    }
    assert!(!kept.is_empty());
    let user = format!("users/{id}").parse().unwrap();
    api.delete(&user, None, &ops()).await.unwrap();
    for entry in kept {
        store
            .put(&entry.key, entry.value, Expect::Any)
            .await
            .unwrap();
    }
    make(api, "users", id, spec).await;
}

#[tokio::test]
async fn a_token_is_good_for_the_account_it_was_made_for_and_no_other() {
    let (store, api) = cell().await;
    let service = json!({ "service": true });
    make(&api, "users", "ci", service.clone()).await;
    let old = api.identity().mint_service_credential("ci", "").await;
    let old = old.unwrap();
    api.identity().identify_service(&old).await.unwrap();

    give_the_name_again(&store, &api, "ci", service).await;
    let refused = api.identity().identify_service(&old).await.unwrap_err();
    assert_eq!(refused.code, Code::Unauthenticated);
    let new = api.identity().mint_service_credential("ci", "").await;
    api.identity()
        .identify_service(&new.unwrap())
        .await
        .unwrap();
}

#[tokio::test]
async fn a_password_and_a_session_are_those_of_one_account() {
    let (store, api) = cell().await;
    let identity = api.identity();
    make(&api, "users", "ada", json!({})).await;
    identity.set_password("ada", PASSWORD).await.unwrap();
    let old = identity.sign_in("ada", PASSWORD).await.unwrap().token;
    assert!(identity.session_present(&old).await);

    give_the_name_again(&store, &api, "ada", json!({})).await;
    assert!(!identity.session_present(&old).await);
    assert!(!identity.verify_current("ada", PASSWORD).await.unwrap());
    let refused = identity.sign_in("ada", PASSWORD).await.unwrap_err();
    assert_eq!(refused.code, Code::Unauthenticated);

    let new = "staple correct horse";
    identity.set_password("ada", new).await.unwrap();
    identity.sign_in("ada", new).await.unwrap();
}

/// What was stored before credentials said whose they are.
#[tokio::test]
async fn without_an_owner_a_token_is_refused_and_a_password_has_to_be_younger() {
    let (store, api) = cell().await;
    let identity = api.identity();
    make(&api, "users", "ci", json!({ "service": true })).await;
    make(&api, "users", "ada", json!({})).await;
    let token = identity.mint_service_credential("ci", "").await.unwrap();
    identity.set_password("ada", PASSWORD).await.unwrap();
    let session = identity.sign_in("ada", PASSWORD).await.unwrap().token;
    let strip = async |updated_at: Option<u64>| {
        for kind in ["credentials", "sessions", "service-credentials"] {
            for entry in store.list(&format!("/cell-1/{kind}/")).await.unwrap() {
                let mut document: Value = serde_json::from_slice(&entry.value).unwrap();
                let spec = document["spec"].as_object_mut().unwrap();
                spec.remove("user_uid");
                if let (Some(at), true) = (updated_at, kind == "credentials") {
                    spec.insert("updated_at".into(), json!(at));
                }
                let bytes = document.to_string().into_bytes();
                store.put(&entry.key, bytes, Expect::Any).await.unwrap();
            }
        }
    };
    strip(None).await;
    identity.identify_service(&token).await.unwrap_err();
    assert!(!identity.session_present(&session).await);
    identity.sign_in("ada", PASSWORD).await.unwrap();
    strip(Some(1)).await;
    identity.sign_in("ada", PASSWORD).await.unwrap_err();
}

#[tokio::test]
async fn a_role_goes_with_the_account_and_the_others_keep_theirs() {
    let (store, api) = cell().await;
    make(&api, "users", "ada", json!({})).await;
    let roles = json!({ "bindings": [
        { "role": "viewer", "members": ["ada", "bob"] },
        { "role": "admin", "members": ["ada"] },
    ]});
    make(&api, "projects", "p1", roles.clone()).await;
    make(&api, "folders", "f1", roles).await;
    // One that cannot be read and names somebody else keeps no delete from finishing.
    let garbled = |member: &str| {
        let bindings = json!([{ "role": "viewer", "members": [member] }]);
        json!({ "meta": { "name": "projects/p2" }, "spec": { "bindings": bindings, "quota": 7 } })
    };
    let key = "/cell-1/projects/projects/p2";
    let spoil = async |member: &str| {
        let bytes = garbled(member).to_string().into_bytes();
        store.put(key, bytes, Expect::Any).await.unwrap();
    };
    spoil("bob").await;
    let ada = "users/ada".parse().unwrap();
    api.delete(&ada, None, &ops()).await.unwrap();
    for name in ["projects/p1", "folders/f1"] {
        let object = api.get(&name.parse().unwrap(), &ops()).await.unwrap();
        let left = json!([{ "role": "viewer", "members": ["bob"] }]);
        assert_eq!(object["spec"]["bindings"], left, "{name}");
    }

    // And one that names the account is said.
    make(&api, "users", "ada", json!({})).await;
    spoil("ada").await;
    let error = api.delete(&ada, None, &ops()).await.err().unwrap();
    assert!(error.message.contains("projects/p2"), "{error}");
    store.delete(key, Expect::Any).await.unwrap();
    let gone = api.delete(&ada, None, &ops()).await.err().unwrap();
    assert_eq!(gone.code, Code::NotFound);
}

/// The account is one of the cell. A name in a project that ends the same is none,
/// and to delete it takes nothing away from anybody.
#[tokio::test]
async fn a_name_in_a_project_is_no_account() {
    let (_, api) = cell().await;
    let identity = api.identity();
    make(&api, "users", "ada", json!({})).await;
    identity.set_password("ada", PASSWORD).await.unwrap();
    let session = identity.sign_in("ada", PASSWORD).await.unwrap().token;
    let roles = json!({ "bindings": [{ "role": "admin", "members": ["ada", "eve"] }] });
    make(&api, "projects", "p1", roles.clone()).await;
    for who in ["eve", "ops"] {
        for name in ["projects/p1/users/ada", "projects/none/users/ada"] {
            let name = name.parse().unwrap();
            let refused = api.delete(&name, None, &Identity::new(who)).await;
            assert_eq!(refused.err().unwrap().code, Code::InvalidArgument, "{who}");
        }
    }
    assert!(identity.session_present(&session).await);
    identity.sign_in("ada", PASSWORD).await.unwrap();
    let project = api.get(&"projects/p1".parse().unwrap(), &ops()).await;
    assert_eq!(project.unwrap()["spec"]["bindings"], roles["bindings"]);
}

fn name(name: &str) -> ResourceName {
    name.parse().unwrap()
}

/// Whoever is signed in to the account of this name now.
async fn signed_in(api: &Api, id: &str) -> Identity {
    Identity::of(&api.identity().user(id).await.unwrap().unwrap())
}

/// Another account of the same name, with a role in p1 like the one before.
async fn another_ada(api: &Api) -> Identity {
    api.delete(&name("users/ada"), None, &ops()).await.unwrap();
    make(api, "users", "ada", json!({})).await;
    let roles = json!({ "spec": { "bindings": [{ "role": "editor", "members": ["ada"] }] } });
    let project = name("projects/p1");
    api.patch(&project, &roles, None, &ops()).await.unwrap();
    signed_in(api, "ada").await
}

async fn with_ada() -> (Arc<MemoryStore>, Api, Identity) {
    let (store, api) = cell().await;
    make(&api, "users", "ada", json!({})).await;
    let roles = json!({ "bindings": [{ "role": "editor", "members": ["ada"] }] });
    make(&api, "projects", "p1", roles).await;
    let ada = signed_in(&api, "ada").await;
    (store, api, ada)
}

/// The answer to a create is for who asked, and the key of somebody else is free.
#[tokio::test]
async fn a_key_is_that_of_one_account() {
    let (_, api, ada) = with_ada().await;
    let body = json!({ "spec": {} });
    let ask = async |who: &Identity| {
        let made = api.create_with_key("projects/p1", "networks", &body, who, Some("k"));
        let (made, is_replay) = made.await.unwrap();
        (made.target, is_replay)
    };
    let (first, _) = ask(&ada).await;
    assert_eq!(ask(&ada).await, (first.clone(), true));

    let other = another_ada(&api).await;
    api.delete(&name(&first), None, &other).await.unwrap();
    let (second, is_replay) = ask(&other).await;
    assert!(!is_replay && second != first, "{second}");
}

/// A person reads what was noted about them, and not about who had the name before.
#[tokio::test]
async fn a_line_in_the_audit_is_that_of_one_account() {
    let (store, api, ada) = with_ada().await;
    api.get(&name("nodes/n1"), &ada).await.unwrap_err();
    let lines = store.list("/cell-1/audit/audit/refused-").await.unwrap();
    let [line] = &lines[..] else {
        panic!("{} lines", lines.len())
    };
    let its_name = line.key.strip_prefix("/cell-1/audit/").unwrap();
    let its_name = name(its_name);
    let read = api.get(&its_name, &ada).await.unwrap();
    assert_eq!(read["spec"]["subject_uid"], ada.uid());

    let other = another_ada(&api).await;
    let may_read = async |who: &Identity| api.get(&its_name, who).await.is_ok();
    assert!(!may_read(&other).await);
    assert!(!may_read(&Identity::new("ada")).await);
    make(&api, "users", "bob", json!({})).await;
    let bob = signed_in(&api, "bob").await;
    assert!(!may_read(&bob).await);

    // One from before that was written down is of whoever had the name at the time.
    let at = other.account.as_ref().unwrap().since.0;
    for (at, is_theirs) in [(at - 1, false), (at, true), (at + 60_000, true)] {
        let mut old: Value = serde_json::from_slice(&line.value).unwrap();
        old["spec"].as_object_mut().unwrap().remove("subject_uid");
        old["spec"]["at"] = json!(at);
        let bytes = old.to_string().into_bytes();
        store.put(&line.key, bytes, Expect::Any).await.unwrap();
        assert_eq!(may_read(&other).await, is_theirs);
        assert!(!may_read(&bob).await);
    }
}

/// What was stored for somebody is judged by who they are now: that account, or nobody.
#[tokio::test]
async fn a_person_is_not_who_has_their_name_now() {
    let (_, api, ada) = with_ada().await;
    let now = async |subject: &str, uid: &str| {
        let person = api.identity().as_they_are(subject, uid).await.unwrap();
        person.map(|person| person.uid().to_string())
    };
    assert_eq!(now("ada", ada.uid()).await.as_deref(), Some(ada.uid()));
    // Somebody another verifier answers for has no account.
    assert_eq!(now("bob@example.org", "").await.as_deref(), Some(""));

    let other = another_ada(&api).await;
    assert_ne!(other.uid(), ada.uid());
    assert_eq!(now("ada", ada.uid()).await, None);
    assert_eq!(now("ada", other.uid()).await.as_deref(), Some(other.uid()));
    api.delete(&name("users/ada"), None, &ops()).await.unwrap();
    assert_eq!(now("ada", other.uid()).await, None);
}

/// A delete that was cut off is finished before the name is given again.
#[tokio::test]
async fn a_name_is_given_again_once_nothing_of_the_one_before_is_left() {
    let (store, api, _) = with_ada().await;
    let bindings = async || {
        let project = api.get(&name("projects/p1"), &ops()).await.unwrap();
        project["spec"]["bindings"].clone()
    };
    let hers = bindings().await;
    let p1 = "/cell-1/projects/projects/p1";
    let with_hers = store.get(p1).await.unwrap().unwrap().value;
    let grant = async || {
        let patch = json!({ "spec": { "bindings": hers } });
        let project = name("projects/p1");
        api.patch(&project, &patch, None, &ops()).await.unwrap();
    };
    // A project that cannot be read may name her.
    let key = "/cell-1/projects/projects/p2";
    let spoilt = json!({ "meta": { "name": "projects/p2" }, "spec": { "quota": 7,
        "bindings": [{ "role": "viewer", "members": ["ada"] }] } });
    let spoilt = spoilt.to_string().into_bytes();
    store.put(key, spoilt, Expect::Any).await.unwrap();
    let ada = name("users/ada");
    api.delete(&ada, None, &ops()).await.err().unwrap();

    let body = json!({ "id": "ada", "spec": {} });
    let refused = api.create("", "users", &body, &ops()).await.err().unwrap();
    assert!(refused.message.contains("projects/p2"), "{refused}");
    assert!(refused.message.contains("cannot be made yet"), "{refused}");
    assert_eq!(
        api.get(&ada, &ops()).await.unwrap_err().code,
        Code::NotFound
    );

    // It can be read again, and what is left elsewhere goes with the create.
    store.delete(key, Expect::Any).await.unwrap();
    store.put(p1, with_hers, Expect::Any).await.unwrap();
    assert_eq!(bindings().await, hers);
    make(&api, "users", "ada", json!({})).await;
    assert_eq!(bindings().await, Value::Null, "nobody is left");

    // From here on the name is hers: a delete that is refused takes nothing away.
    grant().await;
    let wrong = Some(velstra_cloud_model::meta::Revision(1));
    api.delete(&ada, wrong, &ops()).await.err().unwrap();
    let refused = api.create("", "users", &body, &ops()).await.err().unwrap();
    assert_eq!(refused.code, Code::AlreadyExists);
    assert_eq!(bindings().await, hers);
}

/// A console that was opened is for the account that opened it.
#[tokio::test]
async fn a_console_is_that_of_one_account() {
    use velstra_cloud_model::{console::ConsoleKind, meta::Meta, resources::Instance};
    let (store, api, ada) = with_ada().await;
    let guest = name("projects/p1/instances/i1");
    let placement = velstra_cloud_model::meta::Placement::new("eu", "cell-1");
    let mut running = Instance::new(
        Meta::new(guest.clone(), placement),
        Default::default(),
        Default::default(),
    );
    running.status.node = Some("hv-1".into());
    let key = format!("/cell-1/instances/{guest}");
    let bytes = serde_json::to_vec(&running).unwrap();
    store.put(&key, bytes, Expect::Any).await.unwrap();

    let opened = api.open_console(&guest, ConsoleKind::Serial, &ada).await;
    let opened = opened.unwrap();
    let session = name(opened["session"].as_str().unwrap());
    let ticket = opened["ticket"].as_str().unwrap();
    api.judge_console(&session, &guest, &ada).await.unwrap();
    let holder = api.identity_from_console_ticket(&session, ticket).await;
    api.judge_console(&session, &guest, &holder.unwrap())
        .await
        .unwrap();

    let other = another_ada(&api).await;
    let refused = api.judge_console(&session, &guest, &other).await;
    assert_eq!(refused.unwrap_err().code, Code::PermissionDenied);
    let refused = api.identity_from_console_ticket(&session, ticket).await;
    assert_eq!(refused.unwrap_err().code, Code::Unauthenticated);
}

/// A role that is given before there is an account waits for it, also after somebody
/// else had the name.
#[tokio::test]
async fn a_role_may_be_there_before_the_account() {
    for deletes in 0..3 {
        role_before_account(deletes).await;
    }
}

async fn role_before_account(deletes: usize) {
    let (store, api) = cell().await;
    if deletes > 0 {
        make(&api, "users", "ada", json!({})).await;
        if deletes > 1 {
            // The first cannot be finished, and the second does that.
            let key = "/cell-1/projects/projects/p2";
            let spoilt = br#"{ "spec": { "quota": 7, "bindings": 7 } }"#.to_vec();
            store.put(key, spoilt, Expect::Any).await.unwrap();
            let ada = name("users/ada");
            api.delete(&ada, None, &ops()).await.err().unwrap();
            store.delete(key, Expect::Any).await.unwrap();
        }
        let _ = api.delete(&name("users/ada"), None, &ops()).await;
    }
    let roles = json!({ "bindings": [{ "role": "viewer", "members": ["ada"] }] });
    make(&api, "projects", "p1", roles.clone()).await;
    make(&api, "users", "ada", json!({})).await;
    let project = api.get(&name("projects/p1"), &ops()).await.unwrap();
    assert_eq!(project["spec"]["bindings"], roles["bindings"]);
}

/// An image is shared with a project, and not with the next one of that name.
#[tokio::test]
async fn an_image_is_not_shared_with_the_next_project_of_a_name() {
    let (store, api) = cell().await;
    for id in ["p1", "p2", "p3"] {
        make(&api, "projects", id, json!({})).await;
    }
    let spec = json!({
        "digest": format!("sha256:{}", "a".repeat(64)),
        "source_url": "https://example.invalid/i",
        "shared_with": ["projects/p2", "projects/p3"],
    });
    let body = json!({ "id": "i", "spec": spec });
    api.create("projects/p1", "images", &body, &ops())
        .await
        .unwrap();
    let image = name("projects/p1/images/i");
    let shared = async || {
        let image = api.get(&image, &ops()).await.unwrap();
        image["spec"]["shared_with"].clone()
    };
    let p2 = name("projects/p2");
    api.delete(&p2, None, &ops()).await.unwrap();
    assert_eq!(shared().await, json!(["projects/p3"]));

    // An image nobody can read may be shared with it: the delete stands, and the name
    // waits.
    make(&api, "projects", "p2", json!({})).await;
    let key = "/cell-1/images/projects/p1/images/spoilt";
    let spoilt = json!({ "meta": { "name": "projects/p1/images/spoilt" },
        "spec": { "size_bytes": "many", "shared_with": ["projects/p2"] } });
    let bytes = spoilt.to_string().into_bytes();
    store.put(key, bytes, Expect::Any).await.unwrap();
    api.delete(&p2, None, &ops()).await.unwrap();
    let again = api.delete(&p2, None, &ops()).await.err().unwrap();
    assert_eq!(again.code, Code::NotFound);
    let body = json!({ "id": "p2", "spec": {} });
    let refused = api.create("", "projects", &body, &ops()).await;
    let refused = refused.err().unwrap();
    assert!(refused.message.contains("images/spoilt"), "{refused}");
    store.delete(key, Expect::Any).await.unwrap();
    make(&api, "projects", "p2", json!({})).await;
}

/// A project that never was leaves nothing to finish: what is shared with the name in
/// advance is there for whoever gets it first.
#[tokio::test]
async fn an_image_may_be_shared_before_the_project_is_there() {
    let (_, api) = cell().await;
    let p2 = name("projects/p2");
    let missing = api.delete(&p2, None, &ops()).await.err().unwrap();
    assert_eq!(missing.code, Code::NotFound);
    make(&api, "projects", "p1", json!({})).await;
    let spec = json!({
        "digest": format!("sha256:{}", "a".repeat(64)),
        "source_url": "https://example.invalid/i",
        "shared_with": ["projects/p2"],
    });
    let body = json!({ "id": "i", "spec": spec });
    let made = api.create("projects/p1", "images", &body, &ops()).await;
    made.unwrap();
    make(&api, "projects", "p2", json!({})).await;
    let image = api.get(&name("projects/p1/images/i"), &ops()).await;
    let shared = image.unwrap()["spec"]["shared_with"].clone();
    assert_eq!(shared, json!(["projects/p2"]));
}
