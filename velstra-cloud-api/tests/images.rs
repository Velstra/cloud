//! Withdrawing an image without breaking what is already running.
//!
//! An image is content-addressed and immutable, so it is never replaced — a
//! newer one is published beside it. That left every superseded image looking
//! exactly as current as its replacement on every list and every form, with no
//! way to tell them apart but comparing dates by eye, and no way at all to say
//! "stop building new things on this".

use std::sync::Arc;

use serde_json::json;
use velstra_cloud_api::{Api, Identity, StaticTokenVerifier, TokenVerifier};
use velstra_cloud_model::{Writer, meta::ResourceName};
use velstra_cloud_store::{MemoryStore, Store, TypedStore};

const OPS: &str = "ops";

fn who() -> Identity {
    Identity::new(OPS)
}

async fn cell() -> Api {
    let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let verifier: Arc<dyn TokenVerifier> = Arc::new(StaticTokenVerifier::single("t"));
    let api = Api::new(store.clone(), "eu-central", "cell-1", verifier)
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
        "",
        "pools",
        &json!({"id": "pool-a", "spec": {"accepting": true}}),
        &who(),
    )
    .await
    .unwrap();
    for (id, version) in [("old", "1"), ("new", "2")] {
        api.create(
            "",
            "images",
            &json!({"id": id, "spec": {
                "family": "debian-13",
                "version": version,
                "digest": format!("sha256:{}", if id == "old" { "a".repeat(64) } else { "b".repeat(64) }),
                "source_url": "http://images.invalid/x.qcow2",
                "format": "Qcow2"
            }}),
            &who(),
        )
        .await
        .unwrap();
        let images: TypedStore<
            velstra_cloud_model::resources::ImageSpec,
            velstra_cloud_model::resources::ImageStatus,
        > = TypedStore::new(store.clone(), "cell-1", "images");
        let mut image = images.get(&format!("images/{id}")).await.unwrap().unwrap();
        image.status.observed_generation = image.meta.generation;
        image.status.verified_digest = image.spec.digest.clone();
        image.status.verified_format = Some(image.spec.format);
        image.status.verified_source_url = image.spec.source_url.clone();
        velstra_cloud_model::meta::set_condition(
            &mut image.status.conditions,
            velstra_cloud_model::Condition::ready(image.meta.generation),
        );
        images
            .update(&image, &Writer::controller("image-verifier"))
            .await
            .unwrap();
    }
    api
}

async fn set_state(api: &Api, id: &str, state: &str, replacement: &str) {
    let name = ResourceName::parse(&format!("images/{id}")).unwrap();
    api.patch(
        &name,
        &json!({"spec": {"state": state, "replacement": replacement}}),
        None,
        &who(),
    )
    .await
    .unwrap();
}

async fn make_guest(api: &Api, id: &str, image: &str) -> Result<(), String> {
    api.create(
        "projects/p1",
        "instances",
        &json!({"id": id, "spec": {
            "vcpus": 1, "memory_mib": 512, "root_disk_gib": 1,
            "image": image,
            "networks": []
        }}),
        &who(),
    )
    .await
    .map(|_| ())
    .map_err(|e| e.to_string())
}

/// A deprecated image still boots. Everything pinned to that digest keeps
/// working, which is the difference between a notice period and an outage.
#[tokio::test]
async fn a_deprecated_image_still_builds_a_guest() {
    let api = cell().await;
    set_state(&api, "old", "Deprecated", "images/new").await;
    make_guest(&api, "web-1", "images/old")
        .await
        .expect("a deprecated image refused a guest");
}

/// A retired one does not, and the refusal names where to go.
#[tokio::test]
async fn a_retired_image_refuses_a_new_guest_and_says_what_to_use() {
    let api = cell().await;
    set_state(&api, "old", "Obsolete", "images/new").await;
    let why = make_guest(&api, "web-1", "images/old")
        .await
        .expect_err("a retired image built a guest");
    assert!(why.contains("retired"), "{why}");
    assert!(
        why.contains("images/new"),
        "the refusal does not say what to use instead: {why}"
    );
}

/// The same door, for a volume made from an image.
#[tokio::test]
async fn a_retired_image_refuses_a_volume_too() {
    let api = cell().await;
    set_state(&api, "old", "Obsolete", "").await;
    let refused = api
        .create(
            "projects/p1",
            "volumes",
            &json!({"id": "v1", "spec": {"size_gib": 2, "source_image": "images/old"}}),
            &who(),
        )
        .await;
    let Err(why) = refused else {
        panic!("a retired image filled a volume");
    };
    let why = why.to_string();
    assert!(why.contains("retired"), "{why}");
    // Nothing to point at is said plainly rather than left as a dangling
    // sentence with no name in it.
    assert!(why.contains("Nothing was named"), "{why}");
}

/// A guest already running on a retired image is untouched: withdrawing an
/// image must not be a way to take a fleet down.
#[tokio::test]
async fn retiring_does_not_disturb_what_is_already_running() {
    let api = cell().await;
    make_guest(&api, "web-1", "images/old").await.unwrap();
    set_state(&api, "old", "Obsolete", "images/new").await;
    let guest: serde_json::Value = api
        .get(
            &ResourceName::parse("projects/p1/instances/web-1").unwrap(),
            &who(),
        )
        .await
        .expect("the guest is still there");
    assert_eq!(guest["spec"]["image"], "images/old");
}

/// A family resolves past what was superseded, so a tenant asking for
/// `families/debian-13` lands on the newer image without knowing any of this
/// happened.
#[tokio::test]
async fn a_family_lands_on_the_image_that_is_still_current() {
    let api = cell().await;
    set_state(&api, "new", "Deprecated", "").await;
    make_guest(&api, "web-1", "families/debian-13")
        .await
        .unwrap();
    let guest: serde_json::Value = api
        .get(
            &ResourceName::parse("projects/p1/instances/web-1").unwrap(),
            &who(),
        )
        .await
        .unwrap();
    assert_eq!(
        guest["spec"]["image"], "images/old",
        "the family resolved to an image that had been deprecated"
    );
}

/// A replacement that is not an image is refused: the field exists to be read
/// out to a tenant, and a sentence sending them somewhere that is not an image
/// is worse than one that names nothing.
#[tokio::test]
async fn a_replacement_must_be_an_image() {
    let api = cell().await;
    let name = ResourceName::parse("images/old").unwrap();
    let refused = api
        .patch(
            &name,
            &json!({"spec": {"state": "Obsolete", "replacement": "images/not-here"}}),
            None,
            &who(),
        )
        .await;
    assert!(
        refused.is_err(),
        "an image was told to replace itself with something that does not exist"
    );
}

/// A refusal must not leave a wire behind. The check used to sit after
/// `settle_default_network`, which mints a port for a guest that names no
/// network — so a guest that was refused left a port for a machine that never
/// existed, and only the controller's own tidying took it away.
#[tokio::test]
async fn a_refused_guest_leaves_no_port_behind() {
    let api = cell().await;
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
            "network": "projects/p1/networks/n1",
            "cidr": "10.20.0.0/24", "gateway": "10.20.0.1", "dns": [], "reserved": []
        }}),
        &who(),
    )
    .await
    .unwrap();
    set_state(&api, "old", "Obsolete", "images/new").await;

    assert!(
        make_guest(&api, "web-1", "images/old").await.is_err(),
        "a retired image built a guest"
    );
    let ports = api.list("projects/p1", "ports").await.unwrap();
    assert!(
        ports.items.is_empty(),
        "a refused guest left a port behind: {:?}",
        ports.items
    );
}

/// **An image is its bytes, and a patch does not change them.**
///
/// Content-addressed and immutable is what the model says, what the console
/// blurb says and what the Signature column means — and nothing enforced it. A
/// patch could point a name every guest built from it already carries at
/// different bytes, and leave `spec.signature` standing over a digest nobody
/// signed.
#[tokio::test]
async fn an_images_digest_cannot_be_changed_once_it_is_stored() {
    let api = cell().await;
    let name = ResourceName::parse("images/old").unwrap();

    let refused = api
        .patch(
            &name,
            &json!({"spec": {"digest": format!("sha256:{}", "c".repeat(64))}}),
            None,
            &who(),
        )
        .await
        .expect_err("an image's digest was changed by a patch");
    assert_eq!(refused.field.as_deref(), Some("spec.digest"), "{refused:?}");

    let stored: velstra_cloud_model::resources::Image = api.typed(&name).await.unwrap();
    assert_eq!(stored.spec.digest, format!("sha256:{}", "a".repeat(64)));

    // Sending back what is already there is not a change: the console's edit
    // form offers the box, and every save carries it.
    api.patch(
        &name,
        &json!({"spec": {"digest": format!("sha256:{}", "a".repeat(64)), "version": "1b"}}),
        None,
        &who(),
    )
    .await
    .expect("restating the digest was refused as a change");
}

/// A digest that is not one is refused where somebody can still fix it.
///
/// The create asked only whether it was a non-empty string. `"hello"` was
/// accepted, stored, and found out weeks later by a node with nothing to
/// fetch — in a journal on a machine the tenant has no access to.
#[tokio::test]
async fn a_digest_that_is_not_one_is_refused_where_somebody_can_still_fix_it() {
    let api = cell().await;
    let refused = api
        .create(
            "",
            "images",
            &json!({"id": "nonsense", "spec": {
                "family": "debian-13", "version": "9", "digest": "hello",
                "source_url": "http://images.invalid/x.qcow2", "format": "Qcow2"}}),
            &who(),
        )
        .await
        .err()
        .expect("an image whose digest is not one was accepted");
    assert_eq!(refused.field.as_deref(), Some("spec.digest"), "{refused:?}");
}

/// The one spelling a signature is over.
///
/// Every other reader lowercases; `judge_signature` deliberately does not,
/// because the message is the line exactly as written. So an uppercase digest
/// was accepted everywhere *except* alongside a signature, where it was
/// refused with a message claiming it was not a digest at all. The spelling is
/// settled at the door instead.
#[tokio::test]
async fn a_digest_is_stored_in_the_one_spelling_a_signature_is_over() {
    let api = cell().await;
    api.create(
        "",
        "images",
        &json!({"id": "shouty", "spec": {
            "family": "debian-13", "version": "9",
            "digest": format!("sha256:{}", "AB".repeat(32)),
            "source_url": "http://images.invalid/x.qcow2", "format": "Qcow2"}}),
        &who(),
    )
    .await
    .expect("an uppercase digest was refused");

    let stored: velstra_cloud_model::resources::Image = api
        .typed(&ResourceName::parse("images/shouty").unwrap())
        .await
        .unwrap();
    assert_eq!(stored.spec.digest, format!("sha256:{}", "ab".repeat(32)));
}

/// **A retired image is not published under another name.**
///
/// Everything else asks `usable()` before building from an image; this door did
/// not. So a withdrawn build could come back as an `Active` object with the
/// same digest, and `families/<name>` would resolve to it.
#[tokio::test]
async fn a_retired_image_cannot_be_published_under_a_new_name() {
    let api = cell().await;
    set_state(&api, "old", "Obsolete", "images/new").await;

    let refused = api
        .create(
            "",
            "images",
            &json!({"id": "laundered", "spec": {"from": "images/old"}}),
            &who(),
        )
        .await
        .err()
        .expect("a retired image was published under another name");
    assert_eq!(refused.field.as_deref(), Some("spec.from"), "{refused:?}");
    assert!(refused.message.contains("retired"), "{refused:?}");
    assert!(refused.message.contains("images/new"), "{refused:?}");
}

/// Publishing copies the *format*, which it could not.
///
/// The copy read "did the caller say this" off the merged spec, where every
/// field is present — so absence had to be guessed from the value, and
/// `ImageFormat`'s default is `Raw`. A published qcow2 image therefore came
/// out declared `Raw`, and a node handed that refuses the disk.
#[tokio::test]
async fn publishing_carries_the_format_the_bytes_actually_are() {
    let api = cell().await;
    api.create(
        "",
        "images",
        &json!({"id": "published", "spec": {"from": "images/old"}}),
        &who(),
    )
    .await
    .expect("publishing from the catalogue");

    let copy: velstra_cloud_model::resources::Image = api
        .typed(&ResourceName::parse("images/published").unwrap())
        .await
        .unwrap();
    assert_eq!(
        copy.spec.format,
        velstra_cloud_model::resources::ImageFormat::Qcow2,
        "publishing a qcow2 image declared it Raw"
    );
    assert_eq!(copy.spec.digest, format!("sha256:{}", "a".repeat(64)));
}

/// The condition is about the bytes the image named when they were read. From
/// the write on that names others, nothing is made of it until they are read too.
#[tokio::test]
async fn an_image_is_not_ready_from_the_moment_its_bytes_are_others() {
    let changes = [
        json!({"source_url": "http://images.invalid/other.qcow2"}),
        json!({"format": "Raw"}),
        json!({"size_bytes": 4096}),
    ];
    for change in changes {
        let api = cell().await;
        let name = ResourceName::parse("images/old").unwrap();
        make_guest(&api, "before", "images/old").await.unwrap();
        let written = api
            .patch(&name, &json!({ "spec": change }), None, &who())
            .await
            .unwrap()
            .resource;
        let ready = written["status"]["conditions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["kind"] == "Ready")
            .unwrap();
        assert_eq!(ready["status"], "Unknown", "{change}");
        let why = make_guest(&api, "after", "images/old").await.unwrap_err();
        assert!(why.contains("still verifying"), "{change}: {why}");
    }

    // What it is called and whether it is current are not about its bytes.
    let api = cell().await;
    set_state(&api, "old", "Deprecated", "images/new").await;
    make_guest(&api, "after", "images/old").await.unwrap();
}

/// A file on the platform's machines is for an operator to name, when an image is
/// made and after it was verified.
#[tokio::test]
async fn only_an_operator_names_a_file_as_a_source() {
    const TENANT: &str = "ada";
    let api = cell().await;
    let project = ResourceName::parse("projects/p1").unwrap();
    let hers = json!({"spec": {"bindings": [{"role": "admin", "members": [TENANT]}]}});
    api.patch(&project, &hers, None, &who()).await.unwrap();
    let ada = Identity::new(TENANT);
    let image = |id: &str, source: &str| {
        json!({"id": id, "spec": {
            "digest": format!("sha256:{}", "c".repeat(64)),
            "format": "Raw",
            "source_url": source,
        }})
    };
    let local = "file:///srv/archive/sha256-c";
    for source in [local, "FILE:///srv/archive/x", " file:/srv/archive/x"] {
        let refused = api
            .create("projects/p1", "images", &image("mine", source), &ada)
            .await
            .err()
            .expect(source);
        assert_eq!(refused.code, velstra_cloud_api::Code::PermissionDenied);
    }
    api.create("projects/p1", "images", &image("theirs", local), &who())
        .await
        .unwrap();

    let http = "https://images.invalid/x";
    api.create("projects/p1", "images", &image("mine", http), &ada)
        .await
        .unwrap();
    let mine = ResourceName::parse("projects/p1/images/mine").unwrap();
    let change = json!({"spec": {"source_url": local}});
    let refused = api.patch(&mine, &change, None, &ada).await.err().unwrap();
    assert_eq!(refused.code, velstra_cloud_api::Code::PermissionDenied);

    // Sent back unchanged with the rest of the form, it is not named anew.
    let theirs = ResourceName::parse("projects/p1/images/theirs").unwrap();
    let form = json!({"spec": {"source_url": local, "version": "2"}});
    api.patch(&theirs, &form, None, &ada).await.unwrap();
}

/// What no machine of the cell would fetch is refused where it is written, for everybody.
#[tokio::test]
async fn a_source_that_nobody_would_fetch_is_refused() {
    let reserved = velstra_cloud_model::network::Cidr::parse("8.8.0.0/16").unwrap();
    let api = cell().await;
    let image = |id: &str, source: &str| {
        json!({"id": id, "spec": {
            "family": "debian-13",
            "version": "3",
            "digest": format!("sha256:{}", "c".repeat(64)),
            "source_url": source,
            "format": "Qcow2"
        }})
    };
    // From before the range was reserved. Sent back as it is, it changes nothing.
    let before = image("before", "http://8.8.8.8/x");
    api.create("", "images", &before, &who()).await.unwrap();
    let api = api
        .with_reserved_networks(vec![reserved])
        .with_image_servers(vec!["10.0.0.5:8080".parse().unwrap()]);
    let same = json!({"spec": {"source_url": "http://8.8.8.8/x", "version": "4"}});
    let name = "images/before".parse().unwrap();
    api.patch(&name, &same, None, &who()).await.unwrap();

    let old: ResourceName = "images/old".parse().unwrap();
    for source in [
        "http://127.0.0.1/x",
        "http://169.254.169.254/latest",
        "http://10.0.0.5/x",
        "http://[::ffff:10.0.0.6]/x",
        "http://8.8.8.8/x",
        "ftp://images.example/x",
        "images",
    ] {
        let made = api.create("", "images", &image("no", source), &who()).await;
        let refused = made.err().expect(source);
        assert_eq!(
            refused.field.as_deref(),
            Some("spec.source_url"),
            "{source}"
        );
        let change = json!({"spec": {"source_url": source}});
        let changed = api.patch(&old, &change, None, &who()).await;
        assert!(changed.is_err(), "{source}");
    }
    for (id, source) in [
        ("a", "https://images.example/x"),
        ("b", "http://10.0.0.5:8080/x"),
        ("c", "http://1.1.1.1/x"),
    ] {
        let made = api.create("", "images", &image(id, source), &who()).await;
        assert!(made.is_ok(), "{source}: {:?}", made.err());
    }
}
