//! A name that is given again: whoever has it next gets nothing of the one before.

use std::sync::Arc;

use serde_json::{Value, json};
use velstra_cloud_api::{Api, Code, Identity, StaticTokenVerifier};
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
