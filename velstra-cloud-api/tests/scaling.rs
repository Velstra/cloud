//! What a list costs, as the cell grows.
//!
//! The API computes several fields rather than storing them — an operation's
//! `done`, a migration's `Moved`, which nodes hold an image, whether a security
//! group is in force, how full a subnet is. Each of those is a judgement about
//! *other* objects, and each is right to be computed: a stored copy of a fact
//! about something else goes stale, and an operator believes the stale copy and
//! debugs the wrong thing.
//!
//! What is easy to miss is that the function filling them in runs **per
//! document**. A field that needs a collection scan then costs one scan per
//! item, so listing a thousand security groups in a cell of ten thousand ports
//! was ten million reads — quadratic in the size of the cell, on an ordinary
//! read.
//!
//! This counts the objects the store hands out for one list, at three sizes, and
//! asserts the answer grows with the cell rather than with its square.

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};

use async_trait::async_trait;
use serde_json::json;
use velstra_cloud_api::{Api, Code, Filter, Identity, StaticTokenVerifier, TokenVerifier};
use velstra_cloud_model::meta::Revision;
use velstra_cloud_store::{Entry, Event, Expect, MemoryStore, Store, StoreError};

struct Counting {
    inner: Arc<MemoryStore>,
    entries: AtomicUsize,
    role_reads: AtomicUsize,
    folder_reads: AtomicUsize,
    fail_get: Mutex<Option<String>>,
    silent: std::sync::atomic::AtomicBool,
}

impl Counting {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: Arc::new(MemoryStore::new()),
            entries: AtomicUsize::new(0),
            role_reads: AtomicUsize::new(0),
            folder_reads: AtomicUsize::new(0),
            fail_get: Mutex::new(None),
            silent: false.into(),
        })
    }
    fn reset(&self) {
        self.entries.store(0, Ordering::SeqCst);
        self.role_reads.store(0, Ordering::SeqCst);
        self.folder_reads.store(0, Ordering::SeqCst);
    }
    fn read(&self) -> usize {
        self.entries.load(Ordering::SeqCst)
    }
    fn inner_watchers(&self) -> usize {
        self.inner.watchers()
    }
    fn fail_get(&self, key: Option<&str>) {
        *self.fail_get.lock().unwrap() = key.map(str::to_string);
    }
}

#[async_trait]
impl Store for Counting {
    async fn get(&self, key: &str) -> Result<Option<Entry>, StoreError> {
        if key.contains("/roles/roles/") {
            self.role_reads.fetch_add(1, Ordering::SeqCst);
        }
        if key.contains("/folders/folders/") {
            self.folder_reads.fetch_add(1, Ordering::SeqCst);
        }
        if self.silent.load(Ordering::SeqCst) {
            std::future::pending::<()>().await;
        }
        if self.fail_get.lock().unwrap().as_deref() == Some(key) {
            return Err(StoreError::Backend("policy store unavailable".into()));
        }
        let out = self.inner.get(key).await?;
        self.entries
            .fetch_add(out.is_some() as usize, Ordering::SeqCst);
        Ok(out)
    }
    async fn list(&self, prefix: &str) -> Result<Vec<Entry>, StoreError> {
        let out = self.inner.list(prefix).await?;
        self.entries.fetch_add(out.len(), Ordering::SeqCst);
        Ok(out)
    }
    async fn list_at(&self, prefix: &str) -> Result<(Vec<Entry>, Revision), StoreError> {
        let out = self.inner.list_at(prefix).await?;
        self.entries.fetch_add(out.0.len(), Ordering::SeqCst);
        Ok(out)
    }
    async fn list_page(
        &self,
        prefix: &str,
        after: Option<&str>,
        limit: usize,
    ) -> Result<velstra_cloud_store::Page, StoreError> {
        // Forwarded, not expressed in terms of `list`. A decorator that reached
        // for the whole collection here would make every page cost a cell, and
        // this counter — the one written to prove that cost is gone — would
        // dutifully report it as gone anyway, because it counts what it is
        // handed rather than what was read underneath.
        let out = self.inner.list_page(prefix, after, limit).await?;
        self.entries.fetch_add(out.entries.len(), Ordering::SeqCst);
        Ok(out)
    }
    async fn put(&self, key: &str, value: Vec<u8>, expect: Expect) -> Result<Revision, StoreError> {
        self.inner.put(key, value, expect).await
    }
    async fn put_admitted(
        &self,
        key: &str,
        value: Vec<u8>,
        expect: Expect,
        admission: &velstra_cloud_store::Admission,
    ) -> Result<Revision, StoreError> {
        self.inner.put_admitted(key, value, expect, admission).await
    }
    async fn delete(&self, key: &str, expect: Expect) -> Result<Revision, StoreError> {
        self.inner.delete(key, expect).await
    }
    fn watch(&self, prefix: &str, from: Option<Revision>) -> tokio::sync::mpsc::Receiver<Event> {
        self.inner.watch(prefix, from)
    }
    async fn revision(&self) -> Result<Revision, StoreError> {
        self.inner.revision().await
    }
}

#[tokio::test(start_paused = true)]
async fn readiness_says_no_before_a_probe_gives_up() {
    let store = Counting::new();
    let verifier: Arc<dyn TokenVerifier> = Arc::new(StaticTokenVerifier::single("t"));
    let api = Api::new(store.clone(), "eu-central", "cell-1", verifier);
    assert!(api.store_answers().await);

    store.silent.store(true, Ordering::SeqCst);
    let asked = tokio::time::Instant::now();
    assert!(!api.store_answers().await);
    assert!(asked.elapsed() <= std::time::Duration::from_secs(2));
}

/// A cell with `n` ports spread over `n / 10` subnets, and one security group
/// that every port names.
async fn cell_of(n: usize) -> (Arc<Counting>, Api) {
    let counting = Counting::new();
    let store: Arc<dyn Store> = counting.clone();
    let verifier: Arc<dyn TokenVerifier> = Arc::new(StaticTokenVerifier::single("t"));
    // An operator: this harness creates projects and pools, which are the
    // cell's. What it measures is cost, not permission.
    let api = Api::new(store.clone(), "eu-central", "cell-1", verifier)
        .with_cell_admins(vec!["scaling-test".into()]);
    let who = Identity::new("scaling-test");

    api.create(
        "",
        "projects",
        &json!({"id": "p1", "spec": {"quota": {}}}),
        &who,
    )
    .await
    .unwrap();
    api.create(
        "projects/p1",
        "networks",
        &json!({"id": "n1", "spec": {"vni": 5001, "mtu": 1500}}),
        &who,
    )
    .await
    .unwrap();
    api.create(
        "projects/p1",
        "security-groups",
        &json!({"id": "g1", "spec": {"rules": []}}),
        &who,
    )
    .await
    .unwrap();

    let subnets = (n / 10).max(1);
    for s in 0..subnets {
        api.create(
            "projects/p1",
            "subnets",
            &json!({"id": format!("s{s}"), "spec": {
                "network": "projects/p1/networks/n1",
                "cidr": "10.0.0.0/8",
                "gateway": "10.0.0.1",
                "dns": [],
                "reserved": []
            }}),
            &who,
        )
        .await
        .unwrap();
    }
    for i in 0..n {
        api.create(
            "projects/p1",
            "ports",
            &json!({"id": format!("pt{i}"), "spec": {
                "network": "projects/p1/networks/n1",
                "subnet": format!("projects/p1/subnets/s{}", i % subnets),
                // `security-groups`, as the collection is actually called. This read
                // `securityGroups` under a key the model does not have, so the
                // whole field was dropped and this fixture measured the cost of
                // listing groups over ports that were in none of them.
                "security_groups": ["projects/p1/security-groups/g1"]
            }}),
            &who,
        )
        .await
        .unwrap();
    }
    (counting, api)
}

/// Listing subnets fills in each one's occupancy from the ports on it. What must
/// not happen is that every subnet re-reads every port.
#[tokio::test]
async fn listing_subnets_does_not_read_the_ports_once_per_subnet() {
    let mut measured = Vec::new();
    for n in [20usize, 100, 400] {
        let (counting, api) = cell_of(n).await;
        counting.reset();
        let listing = api.list("projects/p1", "subnets").await.unwrap();
        measured.push((n, listing.items.len(), counting.read()));
    }
    for (n, subnets, cost) in &measured {
        println!("  {n:>4} ports, {subnets:>3} subnets → {cost:>6} objects read for one list");
    }

    // Quadratic would be subnets × ports: 40 × 400 = 16000 at the top size,
    // against 2 × 20 = 40 at the bottom — four hundred times more. Linear is
    // twenty times more, for a cell twenty times bigger.
    let (small, big) = (measured[0].2, measured[2].2);
    let growth = big as f64 / small.max(1) as f64;
    assert!(
        growth < 40.0,
        "one list costs {growth:.0}x more in a 20x bigger cell, so it is reading the ports once \
         per subnet: {measured:?}"
    );

    // And the answer is right, not merely cheap.
    let (_, api) = cell_of(20).await;
    let listing = api.list("projects/p1", "subnets").await.unwrap();
    let first = &listing.items[0];
    assert_eq!(
        first["status"]["allocated"], 0,
        "a subnet with no addresses handed out says otherwise"
    );
    assert!(
        first["status"]["available"].as_u64().unwrap_or(0) > 0,
        "a subnet with a whole /8 free reports none: {first}"
    );
}

/// The same for security groups, which had this shape before subnets did.
#[tokio::test]
async fn listing_security_groups_does_not_read_the_ports_once_per_group() {
    let mut measured = Vec::new();
    for n in [20usize, 100, 400] {
        let (counting, api) = cell_of(n).await;
        counting.reset();
        api.list("projects/p1", "security-groups").await.unwrap();
        measured.push((n, counting.read()));
    }
    for (n, cost) in &measured {
        println!("  {n:>4} ports → {cost:>6} objects read to list the groups");
    }
    let (small, big) = (measured[0].1, measured[2].1);
    assert!((big as f64 / small.max(1) as f64) < 40.0, "{measured:?}");
}

/// A cell of `n` instances spread over `nodes` nodes, each instance holding one
/// port that is carried by the same node.
async fn cell_on_nodes(n: usize, nodes: usize) -> (Arc<Counting>, Api) {
    let counting = Counting::new();
    let store: Arc<dyn Store> = counting.clone();
    let verifier: Arc<dyn TokenVerifier> = Arc::new(StaticTokenVerifier::single("t"));
    // An operator: this harness creates projects and pools, which are the
    // cell's. What it measures is cost, not permission.
    let api = Api::new(store.clone(), "eu-central", "cell-1", verifier)
        .with_cell_admins(vec!["scaling-test".into()]);
    let who = Identity::new("scaling-test");

    api.create(
        "",
        "projects",
        &json!({"id": "p1", "spec": {"quota": {}}}),
        &who,
    )
    .await
    .unwrap();
    api.create(
        "projects/p1",
        "networks",
        &json!({"id": "n1", "spec": {"vni": 5001, "mtu": 1500}}),
        &who,
    )
    .await
    .unwrap();
    api.create(
        "projects/p1",
        "subnets",
        &json!({"id": "s1", "spec": {
            "network": "projects/p1/networks/n1",
            "cidr": "10.0.0.0/8",
            "gateway": "10.0.0.1",
            "dns": [],
            "reserved": []
        }}),
        &who,
    )
    .await
    .unwrap();

    for i in 0..n {
        let node = format!("node-{}", i % nodes);
        api.create(
            "projects/p1",
            "ports",
            &json!({"id": format!("pt{i}"), "spec": {
                "network": "projects/p1/networks/n1",
                "subnet": "projects/p1/subnets/s1",
                "node": node,
                "security_groups": []
            }}),
            &who,
        )
        .await
        .unwrap();
        api.create(
            "projects/p1",
            "instances",
            &json!({"id": format!("i{i}"), "spec": {
                "vcpus": 1, "memory_mib": 512, "root_disk_gib": 1,
                "desired_state": "Running",
                "node": node,
                "ports": [format!("projects/p1/ports/pt{i}")]
            }}),
            &who,
        )
        .await
        .unwrap();
    }
    (counting, api)
}

/// The claim the whole node-agent design rests on: what one node reads does not
/// grow with the cell.
///
/// Ten nodes share the cell, so a node's own share is a tenth of it. Without the
/// filter a node lists everything and the answer grows one-for-one with the
/// cell; with it, a node's list grows with its own objects.
#[tokio::test]
async fn one_node_is_not_handed_the_cell() {
    let mut unfiltered = Vec::new();
    let mut filtered = Vec::new();
    for n in [20usize, 100, 400] {
        let (counting, api) = cell_on_nodes(n, 10).await;

        counting.reset();
        let all = api.list("projects/p1", "instances").await.unwrap();
        unfiltered.push((n, all.items.len(), counting.read()));

        counting.reset();
        let mine = api
            .list_filtered("projects/p1", "instances", &Filter::for_node("node-0"))
            .await
            .unwrap();
        filtered.push((n, mine.items.len(), counting.read()));
    }
    for ((n, all, cost_all), (_, mine, cost_mine)) in unfiltered.iter().zip(&filtered) {
        println!(
            "  cell of {n:>4}: whole cell {all:>4} objects / {cost_all:>5} reads   \
             one node {mine:>3} objects / {cost_mine:>5} reads"
        );
    }

    // The objects a node is handed are its own tenth, at every size.
    for ((n, _, _), (_, mine, _)) in unfiltered.iter().zip(&filtered) {
        assert_eq!(*mine, n / 10, "a node was handed more than its own share");
    }
    // A node's list still *scans* the collection — etcd cannot filter a range
    // read — but what crosses the wire, what gets its computed fields filled in
    // and what the agent then walks is its own share. The scan is the next thing
    // to fix, in the store's key layout; the fan-out is what was making a cell
    // unusable.
    assert!(
        filtered[2].2 <= unfiltered[2].2,
        "filtering cost more than not filtering: {filtered:?}"
    );
}

/// A node is not told about work that is not its own, and *is* told about work
/// it still holds after being re-assigned away from.
#[tokio::test]
async fn the_filter_keeps_the_case_that_makes_it_subtle() {
    let (counting, api) = cell_on_nodes(20, 10).await;
    // The real sequence, and the store enforces it: node-0 takes the guest
    // while it is still node-0's, and only then does a scheduler give it to
    // node-1. Writing the status afterwards is refused — "not your object" —
    // which is the access rule working.
    let store: Arc<dyn Store> = counting.clone();
    let instances: velstra_cloud_store::TypedStore<
        velstra_cloud_model::resources::InstanceSpec,
        velstra_cloud_model::resources::InstanceStatus,
    > = velstra_cloud_store::TypedStore::new(store, "cell-1", "instances");
    let store_name = "projects/p1/instances/i0";
    let mut held = instances.get(store_name).await.unwrap().unwrap();
    held.status.node = Some("node-0".into());
    instances
        .update(&held, &velstra_cloud_model::access::Writer::agent("node-0"))
        .await
        .unwrap();

    api.patch(
        &velstra_cloud_model::meta::ResourceName::parse(store_name).unwrap(),
        &json!({"spec": {"node": "node-1"}}),
        None,
        &Identity::new("scaling-test"),
    )
    .await
    .unwrap();

    let for_zero = api
        .list_filtered("projects/p1", "instances", &Filter::for_node("node-0"))
        .await
        .unwrap();
    assert!(
        for_zero.items.iter().any(|i| crate_name(i) == store_name),
        "the node still running the guest stopped being told about it, so it would never let go"
    );
    let for_one = api
        .list_filtered("projects/p1", "instances", &Filter::for_node("node-1"))
        .await
        .unwrap();
    assert!(
        for_one.items.iter().any(|i| crate_name(i) == store_name),
        "the node it was given to was never told"
    );
    let for_two = api
        .list_filtered("projects/p1", "instances", &Filter::for_node("node-2"))
        .await
        .unwrap();
    assert!(
        !for_two.items.iter().any(|i| crate_name(i) == store_name),
        "a node with no business with the guest was told about it anyway"
    );
}

/// The name as the model shape carries it: a segment list, not a string.
fn crate_name(document: &serde_json::Value) -> String {
    serde_json::from_value::<velstra_cloud_model::meta::ResourceName>(
        document["meta"]["name"].clone(),
    )
    .map(|n| n.to_string())
    .unwrap_or_default()
}

/// The claim the cell's size rests on: with the cache running, what a node reads
/// costs the store **nothing**, whatever size the cell is.
///
/// Before it, every node listed the whole cell on every pass and watched it
/// unfiltered — so a thousand nodes were a thousand watchers on one etcd and
/// every write was delivered a thousand times. That, and not the store's own
/// capacity, was what bounded a cell.
#[tokio::test]
async fn a_node_reading_its_own_share_does_not_touch_the_store() {
    let mut measured = Vec::new();
    for n in [20usize, 100, 400] {
        let (counting, api) = cell_on_nodes(n, 10).await;
        api.serve_agents();
        // One list to settle the cache, which is the cost paid once per process
        // rather than once per node per pass.
        api.list_filtered("projects/p1", "instances", &Filter::for_node("node-0"))
            .await
            .unwrap();

        counting.reset();
        let mine = api
            .list_filtered("projects/p1", "instances", &Filter::for_node("node-0"))
            .await
            .unwrap();
        measured.push((n, mine.items.len(), counting.read()));
    }
    for (n, mine, cost) in &measured {
        println!("  cell of {n:>4}: one node gets {mine:>3} objects for {cost:>3} store reads");
    }
    for (n, mine, cost) in &measured {
        assert_eq!(*mine, n / 10, "a node was handed more than its own share");
        assert_eq!(
            *cost, 0,
            "a node's list still reads the store, so the cell is bounded by its agents"
        );
    }
}

/// However many agents watch, the store sees one watcher per collection.
#[tokio::test]
async fn a_thousand_watchers_are_one_watch_on_the_store() {
    let (counting, api) = cell_on_nodes(40, 10).await;
    api.serve_agents();
    api.list_filtered("projects/p1", "instances", &Filter::for_node("node-0"))
        .await
        .unwrap();
    let before = counting.inner_watchers();

    let mut streams = Vec::new();
    for node in 0..50 {
        streams.push(
            api.watch_filtered(
                "projects/p1",
                "instances",
                None,
                Filter::for_node(format!("node-{node}")),
            )
            .unwrap(),
        );
    }
    assert_eq!(
        counting.inner_watchers(),
        before,
        "fifty agents opened fifty watches on the store"
    );
    drop(streams);
}

/// A cell of `n` volumes spread over `pools` pools, each with one snapshot.
async fn volumes_on_pools(n: usize, pools: usize) -> (Arc<Counting>, Api) {
    let counting = Counting::new();
    let store: Arc<dyn Store> = counting.clone();
    let verifier: Arc<dyn TokenVerifier> = Arc::new(StaticTokenVerifier::single("t"));
    // An operator: this harness creates projects and pools, which are the
    // cell's. What it measures is cost, not permission.
    let api = Api::new(store.clone(), "eu-central", "cell-1", verifier)
        .with_cell_admins(vec!["scaling-test".into()]);
    let who = Identity::new("scaling-test");

    api.create(
        "",
        "projects",
        &json!({"id": "p1", "spec": {"quota": {}}}),
        &who,
    )
    .await
    .unwrap();
    for p in 0..pools {
        api.create(
            "",
            "pools",
            &json!({"id": format!("pool-{p}"), "spec": {"accepting": true, "labels": []}}),
            &who,
        )
        .await
        .unwrap();
    }
    for i in 0..n {
        let pool = format!("pool-{}", i % pools);
        api.create(
            "projects/p1",
            "volumes",
            &json!({"id": format!("v{i}"), "spec": {"size_gib": 1, "pool": pool}}),
            &who,
        )
        .await
        .unwrap();
    }
    (counting, api)
}

/// The storage half of the same claim: a pool is handed what it holds, and it
/// costs the store nothing.
#[tokio::test]
async fn one_pool_is_not_handed_every_volume_in_the_cell() {
    let mut measured = Vec::new();
    for n in [20usize, 100, 400] {
        let (counting, api) = volumes_on_pools(n, 10).await;
        api.serve_agents();
        api.list_filtered("projects/p1", "volumes", &Filter::for_pool("pool-0"))
            .await
            .unwrap();

        counting.reset();
        let mine = api
            .list_filtered("projects/p1", "volumes", &Filter::for_pool("pool-0"))
            .await
            .unwrap();
        measured.push((n, mine.items.len(), counting.read()));
    }
    for (n, mine, cost) in &measured {
        println!("  cell of {n:>4} volumes: one pool gets {mine:>3} for {cost:>3} store reads");
    }
    for (n, mine, cost) in &measured {
        assert_eq!(*mine, n / 10, "a pool was handed more than its own share");
        assert_eq!(*cost, 0, "a pool's list still reads the store");
    }
}

/// A node and a pool are told about different things, through the same API.
#[tokio::test]
async fn a_node_filter_does_not_hand_out_volumes_and_a_pool_filter_does_not_hand_out_guests() {
    let (_counting, api) = volumes_on_pools(20, 2).await;
    api.serve_agents();

    // A pool asking about instances is asking about a collection it is assigned
    // none of, so it gets the collection — which is empty here, and would be the
    // shared collections in a real cell. What must not happen is the reverse:
    // that a *volume* reaches something asking as a node.
    let as_node = api
        .list_filtered("projects/p1", "volumes", &Filter::for_node("pool-0"))
        .await
        .unwrap();
    assert_eq!(
        as_node.items.len(),
        0,
        "a caller asking as a node was handed volumes belonging to a pool of the same name"
    );
    let as_pool = api
        .list_filtered("projects/p1", "volumes", &Filter::for_pool("pool-0"))
        .await
        .unwrap();
    assert_eq!(as_pool.items.len(), 10);
}

/// What a *tenant* pays to look at their own project.
///
/// The gate a non-operator's list goes through asks the authorisation question
/// once per object. That is right — a project's bindings decide, and a filter
/// that guessed would be a leak — but it means the cost of one tenant's board is
/// a function of the whole cell if the bindings are read each time.
///
/// This is the shape that bit the quota controller: correct per object, and
/// quadratic once the cell is real. Measured rather than reasoned about, because
/// the first version of this claim is always wrong.
#[tokio::test]
async fn a_tenant_listing_their_own_project_does_not_pay_for_the_cell() {
    let mut costs = Vec::new();
    for n in [10usize, 40, 160] {
        let (counting, api) = cell_of(n).await;
        // A tenant with a real grant, because that is the path being measured:
        // an editor on p1 and nothing else.
        api.patch(
            &"projects/p1".parse().unwrap(),
            &json!({ "spec": { "bindings": [
                { "role": "editor", "members": ["a-tenant"] }
            ]}}),
            None,
            &Identity::new("scaling-test"),
        )
        .await
        .expect("the operator grants the tenant their project");
        counting.reset();
        let listed = api
            .list_for(
                "projects/p1",
                "ports",
                &velstra_cloud_api::Filter::none(),
                // Not the operator this harness builds the cell as: an operator's
                // list is served whole, and what is being measured is the gate a
                // tenant goes through — one authorisation question per object.
                &Identity::new("a-tenant"),
            )
            .await
            .expect("a tenant lists their own project");
        let reads = counting.read();
        println!(
            "  cell of {n:>4}: {:>4} ports / {reads:>5} reads",
            listed.items.len()
        );
        costs.push((n, reads));
    }

    // Sixteen times the objects must not be anywhere near sixteen times squared
    // the reads. The bar is deliberately loose — this is a shape check, not a
    // budget — and a quadratic would blow through it by an order of magnitude.
    let (small, cheap) = costs[0];
    let (large, dear) = costs[2];
    let growth = dear as f64 / cheap.max(1) as f64;
    let objects = large as f64 / small as f64;
    assert!(
        growth < objects * 3.0,
        "reads grew {growth:.1}x for {objects:.0}x the objects — that is the quadratic \
         shape, not the linear one: {costs:?}"
    );
}

/// A tenant asking about one month's bill must not make the API decode every
/// reading the cell has ever taken.
///
/// A reading is filed under the zero-padded millisecond of its interval, so the
/// lexical order of the names is time order — and until this was read as a key
/// range, `:explainUsage` listed the whole collection. Ninety days hourly is
/// two thousand rows per project; a tenant asking about their own August made
/// the API decode everybody's year.
#[tokio::test]
async fn a_months_bill_reads_a_month_and_not_a_year() {
    let raw = Counting::new();
    let store: Arc<dyn Store> = raw.clone();
    let verifier: Arc<dyn velstra_cloud_api::TokenVerifier> =
        Arc::new(velstra_cloud_api::StaticTokenVerifier::single("t"));
    let api = velstra_cloud_api::Api::new(store.clone(), "eu-central", "cell-1", verifier)
        .with_cell_admins(vec!["ops".to_string()]);
    let who = velstra_cloud_api::Identity::new("ops");
    api.create(
        "",
        "projects",
        &serde_json::json!({"id": "p1", "spec": {"quota": {}}}),
        &who,
    )
    .await
    .unwrap();

    // A year of hourly readings, written past the API the way the controller
    // writes them.
    let usage = velstra_cloud_store::TypedStore::<
        velstra_cloud_model::usage::UsageRecordSpec,
        velstra_cloud_model::usage::UsageRecordStatus,
    >::new(store.clone(), "cell-1", "usage");
    let now = velstra_cloud_model::meta::Timestamp::now();
    let hour = velstra_cloud_model::usage::INTERVAL_MS;
    let year = 365 * 24;
    for i in 0..year {
        let at = velstra_cloud_model::meta::Timestamp(now.0 - i * hour);
        let record = velstra_cloud_model::resources::Resource::new(
            velstra_cloud_model::meta::Meta::new(
                format!(
                    "projects/p1/usage/{}",
                    velstra_cloud_model::usage::id_for(at)
                )
                .parse()
                .unwrap(),
                velstra_cloud_model::meta::Placement::new("eu-central", "cell-1"),
            ),
            velstra_cloud_model::usage::UsageRecordSpec {
                project: "projects/p1".into(),
                at,
                used: Default::default(),
                traffic: Default::default(),
            },
            Default::default(),
        );
        usage
            .create(
                &record,
                &velstra_cloud_model::access::Writer::controller("usage"),
            )
            .await
            .unwrap();
    }

    raw.reset();
    api.explain_usage(&"projects/p1".parse().unwrap(), None, &who)
        .await
        .expect("the month adds up");
    let read = raw.read();

    // A month is at most 744 hourly readings. Anything near the year says the
    // scan is still reading the whole collection.
    assert!(
        read < 2 * 744,
        "a month's bill read {read} entries out of {year} — the scan is still reading the year"
    );
    eprintln!("a month's bill read {read} entries out of {year} in the store");
}

#[tokio::test]
async fn a_policy_store_outage_is_an_error_not_an_empty_project_list() {
    let counting = Counting::new();
    let store: Arc<dyn Store> = counting.clone();
    let verifier: Arc<dyn TokenVerifier> = Arc::new(StaticTokenVerifier::single("t"));
    let api =
        Api::new(store, "eu-central", "cell-1", verifier).with_cell_admins(vec!["ops".into()]);
    let operator = Identity::new("ops");
    api.create("", "roles", &json!({
        "id": "volume-reader", "spec": {"grants": [{"verb": "read", "collections": ["volumes", "projects"]}]}
    }), &operator).await.unwrap();
    api.create(
        "",
        "projects",
        &json!({
            "id": "p1", "spec": {"bindings": [{"role": "roles/volume-reader", "members": ["ada"]}]}
        }),
        &operator,
    )
    .await
    .unwrap();
    let ada = Identity::new("ada");

    counting.fail_get(Some("/cell-1/roles/roles/volume-reader"));
    let error = api.project_access(&ada).await.unwrap_err();
    assert_eq!(
        error.code,
        Code::Internal,
        "a failed role read must not become no grants"
    );
    counting.fail_get(None);
    assert_eq!(
        api.project_access(&ada).await.unwrap().1["p1"]["volumes"],
        vec![velstra_cloud_model::authz::Verb::Read]
    );

    counting.fail_get(Some("/cell-1/projects/projects/p1"));
    let error = api
        .list_for("", "projects", &Filter::none(), &ada)
        .await
        .unwrap_err();
    assert_eq!(
        error.code,
        Code::Internal,
        "an unreadable binding must not make the project list look empty"
    );
    let audit_prefix = velstra_cloud_store::prefix_for("cell-1", "audit");
    let before = counting.inner.list(&audit_prefix).await.unwrap().len();
    let error = api
        .get(&"projects/p1".parse().unwrap(), &ada)
        .await
        .unwrap_err();
    assert_eq!(error.code, Code::Internal);
    assert_eq!(
        counting.inner.list(&audit_prefix).await.unwrap().len(),
        before,
        "a policy backend outage is not an access refusal in the audit"
    );
    counting.fail_get(None);
    assert_eq!(
        api.list_for("", "projects", &Filter::none(), &ada)
            .await
            .unwrap()
            .items
            .len(),
        1
    );

    api.create(
        "",
        "folders",
        &json!({"id": "engineering", "spec": {}}),
        &operator,
    )
    .await
    .unwrap();
    counting.fail_get(Some("/cell-1/folders/folders/engineering"));
    let project = json!({"id": "p2", "spec": {"parent": "folders/engineering"}});
    let error = api
        .create("", "projects", &project, &operator)
        .await
        .err()
        .expect("the failed folder read refuses project creation");
    assert_eq!(
        error.code,
        Code::Internal,
        "a failed folder read is not a missing folder"
    );
    counting.fail_get(None);
    api.create("", "projects", &project, &operator)
        .await
        .unwrap();
}

#[tokio::test]
async fn a_shared_custom_role_is_fetched_once_for_a_multi_project_session() {
    let counting = Counting::new();
    let store: Arc<dyn Store> = counting.clone();
    let verifier: Arc<dyn TokenVerifier> = Arc::new(StaticTokenVerifier::single("t"));
    let api =
        Api::new(store, "eu-central", "cell-1", verifier).with_cell_admins(vec!["ops".into()]);
    let operator = Identity::new("ops");
    api.create(
        "",
        "roles",
        &json!({"id": "reader", "spec": {"grants": [{"verb": "read", "collections": ["projects", "volumes"]}]}}),
        &operator,
    )
    .await
    .unwrap();
    api.create(
        "",
        "folders",
        &json!({"id": "shared", "spec": {}}),
        &operator,
    )
    .await
    .unwrap();
    for n in 0..32 {
        api.create(
            "",
            "projects",
            &json!({"id": format!("p{n}"), "spec": {"parent": "folders/shared", "bindings": [{"role": "roles/reader", "members": ["ada"]}]}}),
            &operator,
        )
        .await
        .unwrap();
    }
    counting.reset();
    let (roles, capabilities) = api.project_access(&Identity::new("ada")).await.unwrap();
    assert_eq!(roles.len(), 32);
    assert_eq!(
        capabilities["p31"]["volumes"],
        vec![velstra_cloud_model::authz::Verb::Read]
    );
    assert_eq!(
        counting.role_reads.load(Ordering::SeqCst),
        1,
        "the shared role is one store read"
    );
    assert_eq!(
        counting.folder_reads.load(Ordering::SeqCst),
        1,
        "the shared ancestor is one store read"
    );
}
