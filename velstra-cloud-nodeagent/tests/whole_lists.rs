//! An agent reads a collection to its end, over HTTP, from the real API.
//!
//! The API answers a list a page at a time, and a hundred objects is a page
//! unless somebody asks for more. So this counts: a hundred, one more than
//! that, and more than the API ever gives in one answer — for every collection
//! an agent reads.

use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use axum::{
    extract::Request,
    http::StatusCode,
    middleware::{self, Next},
    response::{IntoResponse, Response},
};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::json;
use velstra_cloud_api::{
    Api, Identity, StaticTokenVerifier, TokenVerifier,
    sessions::{IdentityStore, StoreTokenVerifier},
};
use velstra_cloud_model::{
    access::Writer,
    meta::{Meta, Placement, Timestamp},
    resources::{ConsoleSession, Observed, Resource},
};
use velstra_cloud_nodeagent::{
    api_cell::ApiCell,
    cell::{CellReader, PoolReader},
};
use velstra_cloud_store::{MemoryStore, Store, TypedStore};

const OPERATOR: &str = "ops";
const NODE: &str = "node-a";

/// What the front of the API does with the requests that continue a list.
#[derive(Default)]
struct Front {
    /// How many of them there were.
    continued: AtomicUsize,
    /// Which of them is answered with an error; counted from one, zero for none.
    fail: AtomicUsize,
}

async fn front(
    axum::extract::State(front): axum::extract::State<Arc<Front>>,
    request: Request,
    next: Next,
) -> Response {
    let continues = request
        .uri()
        .query()
        .is_some_and(|q| q.contains("pageToken="));
    if continues {
        let n = front.continued.fetch_add(1, Ordering::SeqCst) + 1;
        if n == front.fail.load(Ordering::SeqCst) {
            return (StatusCode::SERVICE_UNAVAILABLE, "not just now").into_response();
        }
    }
    next.run(request).await
}

struct Cell {
    store: Arc<dyn Store>,
    api: Api,
    base: String,
    token: String,
    front: Arc<Front>,
}

impl Cell {
    async fn new() -> Self {
        let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let operator: Arc<dyn TokenVerifier> = Arc::new(StaticTokenVerifier::new([(
            "optok".to_string(),
            Identity::new(OPERATOR),
        )]));
        let identity = IdentityStore::new(store.clone(), "eu-central", "cell-1");
        let verifier: Arc<dyn TokenVerifier> =
            Arc::new(StoreTokenVerifier::new(identity).with_fallback(operator));
        let api = Api::new(store.clone(), "eu-central", "cell-1", verifier)
            .with_cell_admins(vec![OPERATOR.to_string()]);
        let token = api
            .create(
                "",
                "nodes",
                &json!({ "id": NODE, "spec": { "schedulable": true } }),
                &Identity::new(OPERATOR),
            )
            .await
            .expect("the operator registers a node")
            .node_token
            .expect("a node registration mints a token");
        let front = Arc::new(Front::default());
        let app = velstra_cloud_api::server(api.clone())
            .layer(middleware::from_fn_with_state(front.clone(), self::front));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Self {
            store,
            api,
            base,
            token,
            front,
        }
    }

    fn node(&self) -> ApiCell {
        ApiCell::for_node(&self.base, &self.token, NODE).unwrap()
    }

    /// A port on this node in all of these groups, so that it is told of them.
    async fn needs_groups(&self, ids: impl Iterator<Item = String>) {
        use velstra_cloud_model::resources::{PortSpec, PortStatus};
        let ids: Vec<String> = ids.collect();
        let edit = |_, port: &mut Resource<PortSpec, PortStatus>| {
            port.spec.node = Some(NODE.into());
            let named = ids
                .iter()
                .map(|id| format!("projects/p1/security-groups/{id}"));
            port.spec.security_groups = named.collect();
        };
        self.fill("projects/p1/", "ports", 9999..10000, edit).await;
    }

    /// Objects `from..to` of a kind, the way they are stored.
    async fn fill<S, T>(
        &self,
        parent: &str,
        kind: &'static str,
        range: std::ops::Range<usize>,
        edit: impl Fn(usize, &mut Resource<S, T>),
    ) where
        S: Serialize + DeserializeOwned + Default + PartialEq + Send + Sync,
        T: Serialize + DeserializeOwned + Default + PartialEq + Observed + Send + Sync,
    {
        let of: TypedStore<S, T> = TypedStore::new(self.store.clone(), "cell-1", kind);
        for n in range {
            let mut object = Resource::new(
                Meta::new(
                    format!("{parent}{kind}/x{n:05}").parse().unwrap(),
                    Placement::new("eu-central", "cell-1"),
                ),
                S::default(),
                T::default(),
            );
            edit(n, &mut object);
            of.create(&object, &Writer::controller("test"))
                .await
                .unwrap();
        }
    }
}

/// Both sides of the API's default page, for every collection a node reads. Each
/// guest needs one object of each kind.
#[tokio::test]
async fn a_node_reads_all_of_every_collection() {
    use velstra_cloud_model as model;
    let cell = Cell::new().await;
    let node = cell.node();
    let mut had = 0;
    for total in [100, 101] {
        let new = had..total;
        had = total;
        macro_rules! check {
            ($parent:literal, $kind:literal, $read:ident, $edit:expr) => {
                cell.fill($parent, $kind, new.clone(), $edit).await;
                let read = CellReader::$read(&node).await.expect($kind);
                assert_eq!(read.len(), total, "{} of {total} {}", read.len(), $kind);
            };
        }
        let its = |kind: &str, n: usize| format!("projects/p1/{kind}/x{n:05}");
        let mine = |n: usize, o: &mut model::resources::Instance| {
            o.spec.node = Some(NODE.into());
            o.spec.image = its("images", n);
        };
        check!("projects/p1/", "instances", instances, mine);
        check!(
            "projects/p1/",
            "ports",
            ports,
            |n, o: &mut model::resources::Port| {
                o.spec.node = Some(NODE.into());
                o.spec.network = its("networks", n);
                o.spec.subnet = its("subnets", n);
                o.spec.security_groups = vec![its("security-groups", n)];
            }
        );
        check!(
            "projects/p1/",
            "attachments",
            attachments,
            |_, o: &mut model::resources::Attachment| { o.spec.node = NODE.into() }
        );
        check!(
            "projects/p1/",
            "migrations",
            migrations,
            |_, o: &mut model::migration::Migration| { o.spec.to_node = NODE.into() }
        );
        check!(
            "projects/p1/",
            "networks",
            networks,
            |_, _: &mut model::resources::Network| {}
        );
        check!(
            "projects/p1/",
            "subnets",
            subnets,
            |_, _: &mut model::resources::Subnet| {}
        );
        check!(
            "projects/p1/",
            "security-groups",
            security_groups,
            |_, _: &mut model::security::SecurityGroup| {}
        );
        check!(
            "projects/p1/",
            "load-balancers",
            load_balancers,
            |n, o: &mut model::loadbalancer::LoadBalancer| {
                o.spec.members = vec![its("ports", n)]
            }
        );
        check!(
            "projects/p1/",
            "floatingips",
            floating_ips,
            |n, o: &mut model::resources::FloatingIp| { o.spec.port = its("ports", n) }
        );
        check!(
            "projects/p1/",
            "images",
            images,
            |_, _: &mut model::resources::Image| {}
        );
        check!(
            "projects/p1/",
            "captures",
            captures,
            |n, o: &mut model::resources::Capture| {
                o.spec.node = NODE.into();
                o.spec.target = format!("backup-targets/x{n:05}");
            }
        );
        check!(
            "",
            "backup-targets",
            backup_targets,
            |_, _: &mut model::resources::BackupTarget| {}
        );
        check!(
            "",
            "bgp-peers",
            bgp_peers,
            |_, o: &mut model::resources::BgpPeer| { o.spec.node = NODE.into() }
        );
        check!(
            "",
            "ceph-clusters",
            ceph_clusters,
            |_, _: &mut model::ceph::CephCluster| {}
        );
        check!(
            "projects/p1/",
            "console-sessions",
            console_sessions,
            |_, o: &mut ConsoleSession| {
                o.spec.node = NODE.into();
                o.spec.expires_at = Timestamp(Timestamp::now().0 + 60_000);
            }
        );

        // The node's own object is one of these.
        cell.fill(
            "",
            "nodes",
            new.start.max(1)..total,
            |_, _: &mut model::resources::Node| {},
        )
        .await;
        assert_eq!(CellReader::nodes(&node).await.unwrap().len(), total);
    }
}

#[tokio::test]
async fn a_pool_reads_all_of_every_collection() {
    use velstra_cloud_model as model;
    let cell = Cell::new().await;
    let pool = ApiCell::for_pool(&cell.base, "optok", "fast").unwrap();
    let mut had = 0;
    for total in [100, 101] {
        let new = had..total;
        had = total;
        macro_rules! check {
            ($parent:literal, $kind:literal, $read:ident, $edit:expr) => {
                cell.fill($parent, $kind, new.clone(), $edit).await;
                let read = PoolReader::$read(&pool).await.expect($kind);
                assert_eq!(read.len(), total, "{} of {total} {}", read.len(), $kind);
            };
        }
        check!(
            "projects/p1/",
            "volumes",
            volumes,
            |_, o: &mut model::resources::Volume| { o.spec.pool = "fast".into() }
        );
        check!(
            "projects/p1/",
            "images",
            images,
            |_, _: &mut model::resources::Image| {}
        );
        check!(
            "",
            "backup-targets",
            backup_targets,
            |_, _: &mut model::resources::BackupTarget| {}
        );
    }
}

/// More than the API gives in one answer, whatever it is asked for: the walk.
/// One collection served from the store and one from the API's own copy.
#[tokio::test]
async fn a_list_longer_than_any_answer_is_walked() {
    use velstra_cloud_model::{resources::Port, security::SecurityGroup};
    let cell = Cell::new().await;
    let node = cell.node();
    cell.fill(
        "projects/p1/",
        "security-groups",
        0..2003,
        |_, _: &mut SecurityGroup| {},
    )
    .await;
    cell.fill("projects/p1/", "ports", 0..2003, |n, o: &mut Port| {
        o.spec.node = Some(NODE.into());
        o.spec.security_groups = vec![format!("projects/p1/security-groups/x{n:05}")];
    })
    .await;

    let names = |read: Vec<String>| read.into_iter().collect::<std::collections::BTreeSet<_>>();
    let groups = node.security_groups().await.unwrap();
    assert_eq!(cell.front.continued.load(Ordering::SeqCst), 2);
    assert_eq!(groups.len(), 2003);
    let groups = names(groups.iter().map(|g| g.meta.name.to_string()).collect());
    assert_eq!(groups.len(), 2003, "an object came twice");
    let ports = node.ports().await.unwrap();
    assert_eq!(cell.front.continued.load(Ordering::SeqCst), 4);
    assert_eq!(ports.len(), 2003);
}

/// The answers before the error are not the collection.
#[tokio::test]
async fn a_page_that_fails_in_the_middle_fails_the_read() {
    use velstra_cloud_model::security::SecurityGroup;
    let cell = Cell::new().await;
    let node = cell.node();
    cell.fill(
        "projects/p1/",
        "security-groups",
        0..3001,
        |_, _: &mut SecurityGroup| {},
    )
    .await;
    cell.needs_groups((0..3001).map(|n| format!("x{n:05}")))
        .await;
    for page in 1..=3 {
        cell.front.continued.store(0, Ordering::SeqCst);
        cell.front.fail.store(page, Ordering::SeqCst);
        let why = node.security_groups().await.unwrap_err().to_string();
        assert!(why.contains("503"), "page {page}: {why}");
    }
    cell.front.fail.store(0, Ordering::SeqCst);
    assert_eq!(node.security_groups().await.unwrap().len(), 3001);
}

/// Objects come and go while the list is being read. What was there all along
/// is in it, once.
#[tokio::test]
async fn what_is_there_throughout_is_in_the_list_whatever_else_changes() {
    use velstra_cloud_model::security::{SecurityGroup, SecurityGroupSpec, SecurityGroupStatus};
    let cell = Cell::new().await;
    cell.fill(
        "projects/p1/",
        "security-groups",
        0..2500,
        |_, _: &mut SecurityGroup| {},
    )
    .await;
    let between = (0..2500).map(|n| format!("x{n:05}-between"));
    cell.needs_groups((0..2500).map(|n| format!("x{n:05}")).chain(between))
        .await;
    let groups: TypedStore<SecurityGroupSpec, SecurityGroupStatus> =
        TypedStore::new(cell.store.clone(), "cell-1", "security-groups");
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let churn = {
        let stop = stop.clone();
        tokio::spawn(async move {
            let mut n = 0;
            while !stop.load(Ordering::SeqCst) {
                n += 1;
                let object = Resource::new(
                    Meta::new(
                        format!("projects/p1/security-groups/x{:05}-between", n * 37 % 2500)
                            .parse()
                            .unwrap(),
                        Placement::new("eu-central", "cell-1"),
                    ),
                    SecurityGroupSpec::default(),
                    SecurityGroupStatus::default(),
                );
                let _ = groups.create(&object, &Writer::controller("test")).await;
                tokio::task::yield_now().await;
                let _ = groups
                    .delete_unreadable(&object.meta.name.to_string())
                    .await;
                tokio::task::yield_now().await;
            }
        })
    };
    let node = cell.node();
    for _ in 0..5 {
        let read = node.security_groups().await.unwrap();
        let stayed = read
            .iter()
            .filter(|g| !g.meta.name.id().ends_with("-between"))
            .count();
        assert_eq!(stayed, 2500);
    }
    stop.store(true, Ordering::SeqCst);
    churn.await.unwrap();
}

/// A session somebody is waiting on is found however many others there are —
/// and the others are not handed out at all.
#[tokio::test]
async fn a_node_is_handed_the_sessions_it_can_still_open_and_no_others() {
    let cell = Cell::new().await;
    let node = cell.node();
    let now = Timestamp::now().0;
    cell.fill(
        "projects/p1/",
        "console-sessions",
        0..433,
        |n, o: &mut ConsoleSession| {
            o.spec.node = if n % 3 == 0 { "node-b" } else { NODE }.into();
            o.spec.expires_at = Timestamp(match n {
                430.. => now + 60_000,
                _ => now - 1,
            });
            if n == 431 {
                o.status.attached_at = Some(Timestamp(now));
            }
        },
    )
    .await;
    // 432 is another node's, 431 has been used, everything below is expired.
    let read = node.console_sessions().await.unwrap();
    let names: Vec<_> = read.iter().map(|s| s.meta.name.id().to_string()).collect();
    assert_eq!(names, ["x00430"]);
    let one = node
        .console_session("projects/p1/console-sessions/x00430")
        .await
        .unwrap();
    assert!(one.is_some());
    let none = node
        .console_session("projects/p1/console-sessions/nobody")
        .await
        .unwrap();
    assert!(none.is_none());
    // An operator still sees the record.
    let all = cell
        .api
        .list_for(
            "",
            "console-sessions",
            &velstra_cloud_api::Filter::none(),
            &Identity::new(OPERATOR),
        )
        .await
        .unwrap();
    assert_eq!(all.items.len(), 433);
}

/// "There is no such object" is the API's sentence. A server error about an
/// object with those digits in its name is not it, nor is somebody else's 404.
#[tokio::test]
async fn only_the_api_saying_so_makes_an_object_absent() {
    async fn answering(status: StatusCode, body: &'static str) -> ApiCell {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let app = axum::Router::new().fallback(move || async move { (status, body) });
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        ApiCell::for_node(&base, "token", NODE).unwrap()
    }
    let name = "projects/p404/instances/i404";
    let says = r#"{"error":{"code":"NOT_FOUND","message":"no such object"}}"#;

    let absent = answering(StatusCode::NOT_FOUND, says).await;
    assert!(absent.instance(name).await.unwrap().is_none());
    let broken = answering(StatusCode::INTERNAL_SERVER_ERROR, "it broke").await;
    assert!(broken.instance(name).await.is_err());
    let elsewhere = answering(StatusCode::NOT_FOUND, "<html>404</html>").await;
    assert!(elsewhere.instance(name).await.is_err());
    // Nor a refusal, nor an answer that is something else, or nothing.
    let refuses = r#"{"error":{"code":"PERMISSION_DENIED","message":"not needed by node-a"}}"#;
    let refused = answering(StatusCode::FORBIDDEN, refuses).await;
    assert!(refused.instance(name).await.is_err());
    for body in ["", "null", "{}", says] {
        let odd = answering(StatusCode::OK, body).await;
        assert!(odd.instance(name).await.is_err(), "{body:?}");
    }
}

/// Objects the API cannot read, one of a kind it answers from the store and one
/// it answers from its own copy: left out, and named to the agent, with all the
/// others there — also where they fill whole pages.
#[tokio::test]
async fn an_agent_is_told_what_a_list_had_to_leave_out() {
    use velstra_cloud_model::{resources::Port, security::SecurityGroup};
    let cell = Cell::new().await;
    cell.fill(
        "projects/p1/",
        "security-groups",
        0..3,
        |_, _: &mut SecurityGroup| {},
    )
    .await;
    cell.fill("projects/p1/", "ports", 0..2, |_, o: &mut Port| {
        o.spec.node = Some(NODE.into())
    })
    .await;
    let unread = (0..1001).map(|n| format!("a{n:05}"));
    cell.needs_groups((0..3).map(|n| format!("x{n:05}")).chain(unread))
        .await;
    // The ports are another project's: one that cannot be read puts the groups
    // of its own project in doubt, which is another test's business.
    for (project, kind) in [("p1", "security-groups"), ("p0", "ports")] {
        for n in 0..1001 {
            let name = format!("projects/{project}/{kind}/a{n:05}");
            cell.store
                .put(
                    &velstra_cloud_store::key_for("cell-1", kind, &name),
                    b"{}".to_vec(),
                    velstra_cloud_store::Expect::Absent,
                )
                .await
                .unwrap();
        }
    }
    let node = cell.node();
    let groups = node.security_groups().await.unwrap();
    assert_eq!((groups.len(), groups.unreadable.len()), (3, 1001));
    assert_eq!(
        groups.unreadable[0].name,
        "projects/p1/security-groups/a00000"
    );
    let ports = node.ports().await.unwrap();
    assert_eq!((ports.len(), ports.unreadable.len()), (3, 1001));
    // By name it is an error, and never "there is no such port".
    assert!(node.port("projects/p0/ports/a00000").await.is_err());
    assert!(
        node.port("projects/p1/ports/nobody")
            .await
            .unwrap()
            .is_none()
    );
}
