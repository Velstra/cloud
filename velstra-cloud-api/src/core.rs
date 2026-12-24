//! The handlers. Both transports are skins over this file.
//!
//! Everything a caller can ask for is a method here, and neither the REST
//! router nor the gRPC service is allowed to decide anything: they parse a
//! request, call one of these, and render the answer. A rule that lived in one
//! of them — "reject a `status` write", "bump the generation" — would hold on
//! one transport and not the other, and the two would drift apart in the exact
//! place where nobody looks.

use std::{
    collections::BTreeMap,
    sync::{Arc, RwLock},
    time::Duration,
};

use futures::{Stream, StreamExt};
use serde_json::{Map, Value, json};
use velstra_cloud_model::{
    assignment::Assignee,
    authz::{Role, Verb, governing_project, may},
    ceph::{CephClusterSpec, CephClusterStatus},
    identity::{UserSpec, UserStatus},
    loadbalancer::{LoadBalancerSpec, LoadBalancerStatus},
    meta::{
        Condition, ConditionStatus, Meta, Placement, ResourceName, Revision, Timestamp,
        set_condition,
    },
    migration::{Migration, MigrationSpec, MigrationStatus, may_migrate, migration_condition},
    place::CellName,
    reconcile::{TargetView, kind_of, operation_condition, operation_progress, place},
    resources::{
        AttachmentSpec, AttachmentStatus, FloatingIpSpec, FloatingIpStatus, ImageSpec, ImageStatus,
        Instance, InstanceSpec, InstanceStatus, NetworkSpec, NetworkStatus, Node, NodeSpec,
        NodeStatus, OperationSpec, OperationStatus, PoolSpec, PoolStatus, PortSpec, PortStatus,
        Project, ProjectPolicy, ProjectSpec, ProjectStatus, Resource, RouterSpec, RouterStatus,
        SnapshotSpec, SnapshotStatus, SubnetSpec, SubnetStatus, Volume, VolumeSpec, VolumeStatus,
        nodes_holding,
    },
    security::{SecurityGroupSpec, SecurityGroupStatus, group_condition, validate},
    storage::{may_create_volume, may_snapshot},
    unread::Unread,
};
use velstra_cloud_store::{Event, Expect, Refused, Store};

use crate::{
    auth::{Identity, TokenVerifier},
    collection::{Collection, Deleted, DocumentPage, Patch, TypedCollection, merge},
    error::{ApiError, ApiResult, Code},
    json::joined,
    membership::{self, Membership},
    paging::{PageToken, Paging},
    served::{self, Served},
};

mod consoles;
mod fields;
mod half_done;
mod maintenance;
mod places;
mod references;
mod segments;

/// The collections this API serves, in the order `docs/rest-contract.md` lists
/// them. A name that is not here is a 404 rather than an empty list: an
/// interface that answers a typo with `[]` sends somebody looking for their
/// missing objects.
pub const COLLECTIONS: [&str; 37] = [
    "projects",
    "flavors",
    "bgp-peers",
    "folders",
    "roles",
    "users",
    "ceph-clusters",
    "instances",
    "migrations",
    "volumes",
    "snapshots",
    "attachments",
    "networks",
    "routers",
    "floatingips",
    "load-balancers",
    "subnets",
    "ports",
    "security-groups",
    "images",
    "nodes",
    // Beside `nodes`, because an enrolment becomes one. Served rather than
    // hidden like `credentials`: the whole point is a list an operator reads
    // and acts on.
    "enrollments",
    "pools",
    "device-classes",
    "backup-targets",
    "backups",
    "backup-schedules",
    "audit",
    "captures",
    "console-sessions",
    "image-sources",
    "usage",
    "snapshot-schedules",
    "maintenance-windows",
    "releases",
    "rollouts",
    "operations",
];

fn migration_node_is_silent(node: &Node, now: Timestamp) -> bool {
    node.status.last_heartbeat.0 == 0
        || node.status.last_heartbeat.age(now).as_millis()
            > u128::from(velstra_cloud_model::ceph::NODE_STALE_AFTER_MS)
}

/// The API's names for a machine's desired services. The installer keeps its
/// historical seed names (`hypervisor` and `pool`); the cell object uses the
/// shorter names shown to an operator.
fn enrollment_node_roles(
    spec: &velstra_cloud_model::enrollment::EnrollmentSpec,
) -> Vec<&'static str> {
    let mut roles = Vec::new();
    if spec.is_control_plane {
        roles.push("control-plane");
    }
    if spec.runs_guests {
        roles.push("compute");
    }
    if spec.serves_storage {
        roles.push("storage");
    }
    roles
}

/// A bare folder id becomes the full name.
///
/// Two spellings reach this field and both are somebody being reasonable. The
/// console writes every cell-scoped reference bare — `hv-1`, not `nodes/hv-1` —
/// because that is what a node and a device class are called, and a picker that
/// spelled one collection differently would be a picker somebody has to
/// remember. The field itself has said `folders/f2` since long before anything
/// walked it.
///
/// Stored in full, because the *model's* gate is spelled that way: a `parent`
/// of `projects/p1` must not climb sideways into somebody's tenancy, and
/// `hierarchy::folder_above` is what stops it. A bare id carries no kind and so
/// carries no such gate.
fn settle_parent(spec: &mut Value) {
    let Some(parent) = spec.get("parent").and_then(Value::as_str) else {
        return;
    };
    if parent.is_empty() || parent.contains('/') {
        return;
    }
    spec["parent"] = Value::String(format!(
        "{}{parent}",
        velstra_cloud_model::hierarchy::FOLDER_PREFIX
    ));
}

/// Said the same way wherever somebody tries to write a usage record.
///
/// A bill that can be written, edited or deleted through the same door the
/// customer comes in is not a bill. Readings are written by the controller,
/// straight to the store, and this is the whole of the API's part in it: no.
/// The header a client puts a key in to make a create safely retryable.
///
/// The spelling the IETF draft uses, which is also the one every HTTP client
/// library's documentation shows. AWS puts the same idea in the body as a
/// client token and Google as a request id; a header keeps it out of the
/// document, which matters here because the document is fingerprinted and a
/// field that changed per attempt would defeat the check.
pub const IDEMPOTENCY_HEADER: &str = "idempotency-key";

/// Set on an answer that was a record rather than a fresh create.
pub const REPLAYED_HEADER: &str = "x-velstra-idempotent-replay";

/// How many readings one page of the billing scan asks for.
///
/// A month is 744 hourly readings at most, so this is two pages for a full
/// month and one for anything shorter — small enough that a tenant asking
/// about a quiet month decodes almost nothing, large enough that a busy one
/// is not a hundred round trips.
const READINGS_PER_PAGE: usize = 500;

const RECORDS_ARE_NOT_WRITTEN_HERE: &str = "usage records are readings taken by the platform, not documents anybody writes. They cannot \
     be created, changed or deleted here — a record that could be would be a bill nobody can \
     stand behind. They are read with GET, and they go away with their project or with their \
     retention.";

/// How long a spent console session is kept as a record.
///
/// A day. The ticket is dead after a minute; what lives on is the answer to
/// "who opened a console into that machine, and when" — worth keeping for as
/// long as somebody might ask, and not worth keeping for ever. The audit trail
/// proper is `audit`, which has its own retention.
const CONSOLE_RECORD_LIFETIME_MS: u64 = 24 * 60 * 60 * 1000;

/// How long a console session nobody attached to is kept after its ticket has
/// expired.
///
/// It records no visit: the button was pressed and no console came of it. Long
/// enough to look at when somebody says "it did not open", and short enough that
/// a page that asks again and again does not leave a day of them behind.
const UNUSED_CONSOLE_LIFETIME_MS: u64 = 10 * 60 * 1000;

/// What keeps an object from being deleted.
struct Holders {
    /// Objects that name it, or are in it.
    known: Vec<String>,
    /// Objects that cannot be read and may name it.
    possible: Vec<String>,
}

/// One stored maintenance window as the model's decisions see it.
fn window_view(
    w: &velstra_cloud_model::resources::MaintenanceWindow,
) -> velstra_cloud_model::maintenance::WindowView {
    velstra_cloud_model::maintenance::WindowView {
        name: w.meta.name.to_string(),
        node: w.spec.node.clone(),
        starts_at: w.spec.starts_at,
        minutes: w.spec.minutes,
        drain: w.spec.drain,
        note: w.spec.note.clone(),
    }
}

/// One event on a watch, in the shapes the contract defines.
#[derive(Clone, Debug, PartialEq)]
pub enum WatchEvent {
    Put(Value),
    Delete {
        name: String,
        revision: Revision,
    },
    /// What this stream could tell the client is over, and something may have
    /// happened that it was not told about: list again, and watch from the
    /// revision that list reports. Always the last event of a stream that the
    /// server ends — a watch that fell behind, a store watch that ended, a
    /// cache that had to list again, or a `from` older than anything the cache
    /// can replay. A client that never sees one was not lied to by silence.
    Resync,
}

/// What feeds a watch: the store's events, then — once those end — the
/// instruction to list again.
enum Change {
    Event(Event),
    Resync,
}

/// A list, and the revision to watch from so nothing between the two is lost.
#[derive(Debug)]
pub struct Listing {
    pub items: Vec<Value>,
    /// The revision this walk started at — the *first* page's, carried forward
    /// on every page after it. See [`crate::paging`] for why that, and not each
    /// page's own, is what keeps list-then-watch correct.
    pub revision: Revision,
    /// The objects that belong in this list and could not be read.
    ///
    /// Left out of `items`, because there is nothing to put there, and named,
    /// because a reader that removes what is no longer listed would remove
    /// exactly these. An agent is told of the ones that may be its own: all but
    /// those that still say they are somebody else's. Told only to those who
    /// may read the whole collection.
    pub unreadable: Vec<Unread>,
    /// Present exactly when there is more to fetch. Absent means the walk is
    /// over, so a caller loops until it is `None` and never has to guess.
    pub next_page_token: Option<String>,
}

/// What a create produced: the operation to follow, and the object it is about.
pub struct Created {
    pub operation: Value,
    pub target: String,
    /// The per-node agent token, present only when the created object is a node.
    ///
    /// Returned **once**, here and nowhere else: only its digest is stored, so it
    /// cannot be recovered from the cell afterwards. A node agent registered with
    /// `--api` presents this token, and the API serves it only its own objects
    /// and accepts status writes only for them.
    pub node_token: Option<String>,
    /// The same, for a storage pool.
    ///
    /// A separate field rather than one `agentToken`, because the two are
    /// genuinely different things a caller does different work with — unlike a
    /// `role`/`customRole` pair, where both would have named one grant. A
    /// registration answers with exactly one of them, and which one says what
    /// was registered.
    pub pool_token: Option<String>,
    /// The whole hand-off in one string: the token above, plus where this API
    /// answers, its certificate, and which cell and region this is.
    ///
    /// Present only when the API was told what to advertise (`--advertise`)
    /// and serves TLS — a cell that is plaintext on loopback has nothing a
    /// stranger could join. See `docs/joining.md`.
    pub join_token: Option<String>,
}

/// The outcome of a change: the object as it now stands, and the operation
/// minted to follow the work, when there is work.
#[derive(Clone, Debug)]
pub struct Changed {
    pub resource: Value,
    pub operation: Option<String>,
}

/// Which objects a caller is asking for.
///
/// There is exactly one thing to filter on and it is the agent asking, because
/// there is exactly one kind of caller that must not be handed the cell. A
/// console, an operator or a controller is asking about the cell on purpose.
///
/// This is the piece that decides whether a cell is bounded by its store or by
/// the agents around it. Without it every node lists every instance, port,
/// attachment and migration on every pass and every pool lists every volume and
/// snapshot, so load per agent grows with the cell and a thousand agents
/// multiply every write by a thousand. It is the same wall Kubernetes hit, and
/// the same answer: filter in front of the store rather than making the store
/// bigger.
///
/// Applied by the API and never by the caller. A filter the caller applies has
/// already cost the read.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Filter {
    /// Only what this agent has business with — see
    /// [`velstra_cloud_model::assignment`] for what that means and why it is not
    /// simply the assignment.
    pub assignee: Option<Assignee>,
    /// Only objects carrying these labels. Empty matches everything, which is
    /// what "no filter" has to mean — the alternative is a filter box that
    /// empties the list when it is cleared.
    pub labels: Vec<velstra_cloud_model::meta::LabelTerm>,
    /// Only records *about* this resource: operations whose `spec.target` is
    /// it, audit lines whose `spec.target` is it.
    ///
    /// The one filter that is about a field rather than about who is asking,
    /// and it exists because "what has happened to this guest" is the question
    /// every console user has and no listing answered. Without it a console
    /// would fetch every operation in the cell to show six lines about one
    /// object — which is the cost these filters exist to avoid.
    pub target: Option<String>,
    /// Only objects created at or after this moment.
    ///
    /// On `meta.created_at`, which every object has, rather than on a
    /// per-collection timestamp — a range that means something different in
    /// each collection is a range nobody can use across two of them. The
    /// question this exists for is "the refusals of the last hour", and it was
    /// unanswerable: the audit is the collection that grows without bound, and
    /// the only way to read a slice of it was to read all of it.
    pub since: Option<Timestamp>,
    /// Only objects created before this moment. Exclusive, so two adjacent
    /// ranges neither overlap nor skip.
    pub until: Option<Timestamp>,
}

impl Filter {
    pub fn none() -> Self {
        Self::default()
    }

    /// Whether this object carries the labels asked for.
    ///
    /// Read off the document rather than the typed object: this runs before
    /// the expensive half of a listing, and parsing an object to reject it
    /// would be paying exactly the cost this ordering exists to avoid.
    fn labels_admit(&self, document: &Value) -> bool {
        if self.labels.is_empty() {
            return true;
        }
        let labels: std::collections::BTreeMap<String, String> = document
            .get("meta")
            .and_then(|m| m.get("labels"))
            .and_then(|l| serde_json::from_value(l.clone()).ok())
            .unwrap_or_default();
        velstra_cloud_model::meta::labels_match(&labels, &self.labels)
    }

    pub fn for_node(node: impl Into<String>) -> Self {
        Self {
            assignee: Some(Assignee::Node(node.into())),
            ..Self::default()
        }
    }

    pub fn for_pool(pool: impl Into<String>) -> Self {
        Self {
            assignee: Some(Assignee::Pool(pool.into())),
            ..Self::default()
        }
    }

    /// Whether this object was created inside the range asked for.
    ///
    /// Read off the document, like the label check and for the same reason:
    /// this runs before the expensive half of a listing. An object with no
    /// `meta.created_at` — which nothing this platform writes lacks — is
    /// admitted rather than dropped: a range must not swallow a record because
    /// of a field it could not read.
    fn time_admits(&self, document: &Value) -> bool {
        if self.since.is_none() && self.until.is_none() {
            return true;
        }
        let Some(at) = document
            .get("meta")
            .and_then(|m| m.get("created_at"))
            .and_then(Value::as_u64)
        else {
            return true;
        };
        if let Some(since) = self.since
            && at < since.0
        {
            return false;
        }
        if let Some(until) = self.until
            && at >= until.0
        {
            return false;
        }
        true
    }

    /// Whether this record is about the resource that was asked about.
    ///
    /// Read off the document, like the label check and for the same reason:
    /// this runs before the expensive half of a listing.
    fn target_admits(&self, document: &Value) -> bool {
        let Some(wanted) = &self.target else {
            return true;
        };
        document
            .get("spec")
            .and_then(|s| s.get("target"))
            .and_then(Value::as_str)
            == Some(wanted.as_str())
    }

    /// Whether this object passes.
    ///
    /// Three answers, and conflating the last two is a hole rather than a
    /// simplification — see
    /// [`velstra_cloud_model::assignment::is_shared_collection`].
    pub fn admits(&self, kind: &str, document: &Value) -> bool {
        use velstra_cloud_model::assignment as who_reads;
        let Some(who) = &self.assignee else {
            return true;
        };
        if kind == "console-sessions" {
            return may_still_open(document, who, Timestamp::now());
        }
        // Shared: nobody owns one, everybody reads them whole.
        if who_reads::is_shared_collection(kind) {
            return true;
        }
        // Somebody's, but not this kind of agent's. Nothing, not everything.
        if !who_reads::is_assigned_to(kind, who) {
            return false;
        }
        who_reads::concerns_assignee(document, who)
    }

    /// Whether an object nobody could read may be one of those.
    fn may_admit(&self, kind: &str, unread: &Unread) -> bool {
        use velstra_cloud_model::assignment as who_reads;
        let Some(who) = &self.assignee else {
            return true;
        };
        who_reads::is_shared_collection(kind)
            || (who_reads::is_assigned_to(kind, who)
                && who_reads::may_concern_assignee(unread, who))
    }
}

/// Whether an agent has any use for this console session: it is for a guest on
/// that node, and its ticket can still be spent.
///
/// The collection is not a shared one: each session names the one node that can
/// act on it, and after a minute nobody can. The objects are kept longer as a
/// record of who opened what, and that record is for people.
fn may_still_open(document: &Value, who: &Assignee, now: Timestamp) -> bool {
    let Assignee::Node(node) = who else {
        return false;
    };
    document["spec"]["node"].as_str() == Some(node.as_str())
        && document["status"]["attached_at"].is_null()
        && document["spec"]["expires_at"]
            .as_u64()
            .is_some_and(|expires| now.0 < expires)
}

/// What a batch of computed fields needs from *other* collections, read at most
/// once per request.
///
/// Without this, `answer` is per-document and every computed field that needs a
/// collection scan costs one scan **per document** — so listing a thousand
/// security groups in a cell of ten thousand ports was ten million reads, and
/// the same shape would have made a subnet's occupancy worse still. One list per
/// request instead of one per item is the difference between a read that grows
/// with the cell and one that grows with its square.
///
/// Deliberately not a cache that outlives the request. A computed field's whole
/// point is that it cannot disagree with the world, and a value kept between
/// requests can.
#[derive(Default)]
struct Scratch {
    ports: Option<Arc<Vec<velstra_cloud_model::resources::Port>>>,
    nodes: Option<Arc<Vec<Node>>>,
    floating: Option<Arc<Vec<velstra_cloud_model::resources::FloatingIp>>>,
    balancers: Option<Arc<Vec<velstra_cloud_model::loadbalancer::LoadBalancer>>>,
}

impl Scratch {
    async fn ports(
        &mut self,
        api: &Api,
    ) -> ApiResult<Arc<Vec<velstra_cloud_model::resources::Port>>> {
        if let Some(ports) = &self.ports {
            return Ok(ports.clone());
        }
        let ports = Arc::new(api.typed_list("", "ports").await?);
        self.ports = Some(ports.clone());
        Ok(ports)
    }

    async fn floating(
        &mut self,
        api: &Api,
    ) -> ApiResult<Arc<Vec<velstra_cloud_model::resources::FloatingIp>>> {
        if let Some(floating) = &self.floating {
            return Ok(floating.clone());
        }
        let floating = Arc::new(api.typed_list("", "floatingips").await?);
        self.floating = Some(floating.clone());
        Ok(floating)
    }

    async fn balancers(
        &mut self,
        api: &Api,
    ) -> ApiResult<Arc<Vec<velstra_cloud_model::loadbalancer::LoadBalancer>>> {
        if let Some(balancers) = &self.balancers {
            return Ok(balancers.clone());
        }
        let balancers = Arc::new(api.typed_list("", "load-balancers").await?);
        self.balancers = Some(balancers.clone());
        Ok(balancers)
    }

    async fn nodes(&mut self, api: &Api) -> ApiResult<Arc<Vec<Node>>> {
        if let Some(nodes) = &self.nodes {
            return Ok(nodes.clone());
        }
        let nodes = Arc::new(api.typed_list("", "nodes").await?);
        self.nodes = Some(nodes.clone());
        Ok(nodes)
    }
}

/// What this API tells a machine that wants to join it. See `docs/joining.md`.
struct JoinFacts {
    urls: Vec<String>,
    cert_pem: String,
}

/// What an attempt at a create has made before it is known whether the object is
/// admitted. The next attempt goes on with it: a guest made at the second try
/// has the name and the ports of the first, and no second set of either.
#[derive(Clone, Default)]
struct Begun {
    name: Option<ResourceName>,
    ports: Option<Value>,
}

struct Inner {
    /// Where the release controller keeps what it fetched, and where the
    /// files a node or an install medium is served from come from.
    releases_dir: Option<std::path::PathBuf>,
    /// Media cut for one machine each, waiting to be collected once.
    media: std::sync::Mutex<BTreeMap<String, Medium>>,
    /// What this instance has been asked to do, for `/metrics`.
    requests: Requests,
    /// The store itself, beside the typed views over it — for the one job no
    /// collection can carry: compacting the history they all share.
    store: Arc<dyn Store>,
    /// Where the store's snapshots go, when an operator named a place.
    ///
    /// `None` — the default — takes none, which is the honest state of a dev
    /// cell. Named, the sweeper writes one per round and keeps the newest few:
    /// guests survive their control plane dying, but a cell whose store is
    /// gone is a cell nobody will ever manage again. Point it somewhere that
    /// is not this machine's own disk.
    store_backup_dir: Option<std::path::PathBuf>,
    /// Whose certificates to believe when a node serves its console over TLS.
    /// See [`Api::with_console_ca`].
    console_ca: Option<std::path::PathBuf>,
    /// The built console this cell serves, read from disk at startup.
    ///
    /// `None` means there is not one on this machine, and the cell answers
    /// with the page compiled into the binary instead. See
    /// [`crate::console_files`] and [`Api::with_console_dir`].
    console: Option<Arc<crate::console_files::Console>>,
    collections: BTreeMap<&'static str, Arc<dyn Collection>>,
    /// Subjects that may do anything, anywhere in this cell.
    ///
    /// Configuration rather than data, and deliberately: it is what a fresh cell
    /// is bootstrapped from, and a permission stored inside the thing it
    /// protects has no answer for the first request. Empty means **nobody is an
    /// operator**, which is the safe direction — a cell started without one can
    /// be read and written only where a project grants it.
    cell_admins: Vec<String>,
    /// The keys an image's `spec.signature` may verify under. Empty means every
    /// signature is refused, which is what the cell did before verification
    /// existed and what a cell that has named no key should keep doing.
    image_signing_keys: Vec<velstra_cloud_model::images::SigningKey>,
    /// One watch on the store per assigned collection, however many node agents.
    ///
    /// Only the four that grow with the cell, and only reached through a
    /// filtered read — which in this platform means a node agent. Everything
    /// else, including every path a person looks at, goes to the store, because
    /// a cached read is eventually consistent and somebody reading back what
    /// they just changed must not be.
    ///
    /// Empty until [`Api::serve_nodes`] is called, so a process that has no node
    /// agents talking to it — a test, a one-shot tool — pays nothing.
    served: RwLock<BTreeMap<&'static str, Served>>,
    /// Who is in each security group, and at which revision of the ports.
    membership: std::sync::Mutex<Option<(Revision, Arc<Membership>)>>,
    placement: Placement,
    verifier: Arc<dyn TokenVerifier>,
    /// The two collections the API stores and never serves — a user's password
    /// and their live sessions. Held here so the sign-in routes can reach them
    /// and nothing else can: they are not in `collections`, so there is no
    /// route, no list, no watch and no proxy hop that arrives at them.
    identity: crate::sessions::IdentityStore,
    /// What a joining machine is told about this API, or `None` when there is
    /// nothing to tell: no advertised address, or no certificate to verify.
    join: Option<JoinFacts>,
    /// One allowance per caller, for **writes**.
    ///
    /// A mutex rather than anything cleverer: taking a token is a few integer
    /// operations, and a lock held for that long is not the thing that will
    /// ever be slow here. See [`velstra_cloud_model::limit`] for what this is
    /// and — more to the point — what it is not.
    limiter: std::sync::Mutex<velstra_cloud_model::limit::Limiter>,
    /// `None` turns it off entirely, which is what a single-tenant cell and
    /// every test wants: a limiter is about one tenant taking the write path
    /// from another, and a cell with one tenant has no such problem.
    write_rate: Option<velstra_cloud_model::limit::Rate>,
    /// Whose turn it is to have a change judged. See [`crate::turns`].
    turns: crate::turns::Turns,
}

#[derive(Clone)]
pub struct Api {
    inner: Arc<Inner>,
}

/// What the API has been asked to do, counted.
///
/// Latency as a sum and a count rather than a histogram: the two questions an
/// operator actually asks of an API are "is it up" and "did it get slower",
/// and a mean per route answers the second without a bucket layout nobody
/// will tune. A histogram can come later; nothing at all could not.
#[derive(Default)]
pub struct Requests {
    /// `(method, route, status class)` → how many.
    answered: std::sync::Mutex<BTreeMap<(String, String, u16), u64>>,
    /// `(method, route)` → total microseconds, and how many were counted.
    spent: std::sync::Mutex<BTreeMap<(String, String), (u64, u64)>>,
}

impl Requests {
    pub fn record(&self, method: &str, route: &str, status: u16, micros: u64) {
        let class = status / 100 * 100;
        {
            let mut answered = self.answered.lock().unwrap_or_else(|p| {
                self.answered.clear_poison();
                p.into_inner()
            });
            *answered
                .entry((method.to_string(), route.to_string(), class))
                .or_insert(0) += 1;
        }
        let mut spent = self.spent.lock().unwrap_or_else(|p| {
            self.spent.clear_poison();
            p.into_inner()
        });
        let at = spent
            .entry((method.to_string(), route.to_string()))
            .or_insert((0, 0));
        at.0 = at.0.saturating_add(micros);
        at.1 += 1;
    }

    /// The counters, in Prometheus' text format.
    fn text(&self) -> String {
        use std::fmt::Write;
        let mut out = String::new();
        let answered = self.answered.lock().unwrap_or_else(|p| {
            self.answered.clear_poison();
            p.into_inner()
        });
        if !answered.is_empty() {
            let _ = writeln!(out, "# TYPE velstra_api_requests counter");
            for ((method, route, class), count) in answered.iter() {
                let _ = writeln!(
                    out,
                    "velstra_api_requests{{method=\"{method}\",route=\"{route}\",status=\"{class}\"}} {count}"
                );
            }
        }
        let spent = self.spent.lock().unwrap_or_else(|p| {
            self.spent.clear_poison();
            p.into_inner()
        });
        if !spent.is_empty() {
            let _ = writeln!(out, "# TYPE velstra_api_request_seconds_total counter");
            let _ = writeln!(out, "# TYPE velstra_api_requests_timed counter");
            for ((method, route), (micros, count)) in spent.iter() {
                let _ = writeln!(
                    out,
                    "velstra_api_request_seconds_total{{method=\"{method}\",route=\"{route}\"}} {:.6}",
                    *micros as f64 / 1_000_000.0
                );
                let _ = writeln!(
                    out,
                    "velstra_api_requests_timed{{method=\"{method}\",route=\"{route}\"}} {count}"
                );
            }
        }
        out
    }
}

/// The higher of two rungs. A custom role sits between Viewer and Operator:
/// it may admit more than a viewer, and nothing here can say how much more,
/// so beside a named rung the named rung wins and beside Viewer the custom
/// name is reported — the console draws everything for a name it does not
/// know and lets the API refuse.
fn strongest(a: Role, b: Role) -> Role {
    fn rank(r: &Role) -> u8 {
        match r {
            Role::Viewer => 0,
            Role::Custom(_) => 1,
            Role::Operator => 2,
            Role::Editor => 3,
            Role::Admin => 4,
        }
    }
    if rank(&b) > rank(&a) { b } else { a }
}

/// The id of the row a public key gets.
///
/// Derived from the key rather than random, so a machine that re-announces —
/// after a reboot, or because its answer was lost — lands on its own row
/// instead of adding a second one to a list somebody has to read. Announcing
/// in a loop costs one row.
///
/// Truncated to twelve hex characters: this is a name in a URL an operator
/// sometimes types, and collision resistance is not what it is for — the key
/// itself is stored and the signature is checked against that, so two keys
/// landing on one id would be caught as a mismatched signature rather than as
/// a machine let in by accident.
fn enrollment_id(public_key: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(public_key.trim().as_bytes());
    let hex: String = digest.iter().take(6).map(|b| format!("{b:02x}")).collect();
    format!("m-{hex}")
}

/// What an announcing machine is told.
///
/// Its own id, so it knows what to claim, and the two fingerprints it is about
/// to print on its screen: its own, which an operator compares, and the one it
/// saw on the certificate, which the operator compares against the cell's. No
/// credential and no secret — there is nothing here worth keeping from anyone.
fn announced_body(id: &str, status: &velstra_cloud_model::enrollment::EnrollmentStatus) -> Value {
    serde_json::json!({
        "enrollment": format!("enrollments/{id}"),
        "id": id,
        "fingerprint": status.fingerprint,
        "seenCertificate": status.seen_certificate,
        "phase": status.phase,
        "expiresAt": status.expires_at.0,
    })
}

/// Which shape of join artefact a caller asked for.
/// How long a cut medium waits to be collected. A browser follows the link
/// at once; ten minutes is for a `curl` somebody types.
const MEDIUM_TTL_MS: u64 = 10 * 60 * 1000;

/// A medium cut for one machine, waiting under a one-time ticket.
pub struct Medium {
    pub filename: String,
    /// The installer ISO, as the release fetched it.
    pub iso: std::path::PathBuf,
    /// ISO plus trailer, for `Content-Length`.
    pub size: u64,
    /// The join file for this machine, as the bytes that follow the ISO.
    pub trailer: Vec<u8>,
    pub expires: Timestamp,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JoinArtifact {
    /// The file the installer looks for on anything plugged in.
    File,
    /// A `#cloud-config` that writes that file and installs against it.
    CloudInit,
}

/// The file to drop at `velstra/join` on a stick.
///
/// A comment line above the token, because the file will be found by somebody
/// who did not write it — possibly a year later, possibly on a stick with
/// three others on it — and a naked kilobyte of base64 says nothing about
/// which machine it belongs to. The installer reads past comments for exactly
/// this reason.
fn join_file(node: &str, cell: &str, join: &str) -> String {
    format!(
        "# Velstra Cloud join token for node {node} in cell {cell}.\n\
         # Drop this file at velstra/join on any medium you plug into the\n\
         # machine; the installer offers it by name. It is a credential:\n\
         # anything holding it can register as {node}.\n\
         {join}\n"
    )
}

/// The same token, for a machine that boots Debian or Ubuntu and runs
/// cloud-init.
///
/// `write_files` and then the installer against that file — never the token on
/// the command line, which would put it in `ps` for every user on the machine
/// and in cloud-init's own logs. 0600 and owned by root for the same reason.
fn cloud_config(node: &str, join: &str) -> String {
    format!(
        "#cloud-config\n\
         # Velstra Cloud: make this machine node {node}.\n\
         #\n\
         # The package is not installed from here: which repository a fleet\n\
         # takes it from is the fleet's decision, and a cloud-config that\n\
         # pulled a binary from an address this platform chose would be one\n\
         # nobody could audit. Install velstra-cloud first, by whatever means\n\
         # you install packages, then this seeds it.\n\
         write_files:\n\
         \x20 - path: /etc/velstra/join\n\
         \x20   permissions: '0600'\n\
         \x20   owner: root:root\n\
         \x20   content: |\n\
         \x20     {join}\n\
         runcmd:\n\
         \x20 - [ velstra-cloud-node, setup, --join-file, /etc/velstra/join ]\n\
         \x20 - [ shred, -u, /etc/velstra/join ]\n"
    )
}

impl Api {
    pub fn new(
        store: Arc<dyn Store>,
        region: &str,
        cell: &str,
        verifier: Arc<dyn TokenVerifier>,
    ) -> Self {
        let store: Arc<dyn Store> = Arc::new(crate::written::Noting(store));
        macro_rules! collection {
            ($kind:literal, $spec:ty, $status:ty) => {
                (
                    $kind,
                    Arc::new(TypedCollection::<$spec, $status>::new(
                        store.clone(),
                        cell,
                        $kind,
                    )) as Arc<dyn Collection>,
                )
            };
        }
        let collections = BTreeMap::from([
            collection!("projects", ProjectSpec, ProjectStatus),
            collection!(
                "folders",
                velstra_cloud_model::hierarchy::FolderSpec,
                velstra_cloud_model::hierarchy::FolderStatus
            ),
            collection!(
                "roles",
                velstra_cloud_model::hierarchy::RoleSpec,
                velstra_cloud_model::hierarchy::RoleStatus
            ),
            // Servable, unlike `credentials` and `sessions`, which are stored
            // beside it and deliberately have no route at all — see
            // `crate::sessions`. A user record holds no secret, so listing one
            // is an ordinary read; the thing worth protecting is not in it.
            collection!("users", UserSpec, UserStatus),
            // Cell-scoped, and effectively a singleton: a cell has one Ceph
            // cluster or none. Not enforced by the type — the refusal belongs
            // where it can say why, which is `create` below.
            collection!("ceph-clusters", CephClusterSpec, CephClusterStatus),
            collection!(
                "enrollments",
                velstra_cloud_model::enrollment::EnrollmentSpec,
                velstra_cloud_model::enrollment::EnrollmentStatus
            ),
            collection!("instances", InstanceSpec, InstanceStatus),
            collection!("volumes", VolumeSpec, VolumeStatus),
            collection!("snapshots", SnapshotSpec, SnapshotStatus),
            collection!("attachments", AttachmentSpec, AttachmentStatus),
            collection!("networks", NetworkSpec, NetworkStatus),
            collection!("routers", RouterSpec, RouterStatus),
            collection!("floatingips", FloatingIpSpec, FloatingIpStatus),
            collection!("load-balancers", LoadBalancerSpec, LoadBalancerStatus),
            collection!("subnets", SubnetSpec, SubnetStatus),
            collection!("ports", PortSpec, PortStatus),
            collection!("security-groups", SecurityGroupSpec, SecurityGroupStatus),
            collection!("images", ImageSpec, ImageStatus),
            collection!("nodes", NodeSpec, NodeStatus),
            collection!(
                "device-classes",
                velstra_cloud_model::pci::DeviceClassSpec,
                velstra_cloud_model::resources::DeviceClassStatus
            ),
            collection!(
                "flavors",
                velstra_cloud_model::resources::FlavorSpec,
                velstra_cloud_model::resources::FlavorStatus
            ),
            collection!(
                "bgp-peers",
                velstra_cloud_model::resources::BgpPeerSpec,
                velstra_cloud_model::resources::BgpPeerStatus
            ),
            collection!(
                "backup-targets",
                velstra_cloud_model::backup::BackupTargetSpec,
                velstra_cloud_model::backup::BackupTargetStatus
            ),
            collection!(
                "backups",
                velstra_cloud_model::backup::BackupSpec,
                velstra_cloud_model::backup::BackupStatus
            ),
            collection!(
                "snapshot-schedules",
                velstra_cloud_model::storage::SnapshotScheduleSpec,
                velstra_cloud_model::storage::SnapshotScheduleStatus
            ),
            collection!(
                "captures",
                velstra_cloud_model::capture::CaptureSpec,
                velstra_cloud_model::capture::CaptureStatus
            ),
            collection!(
                "console-sessions",
                velstra_cloud_model::console::ConsoleSessionSpec,
                velstra_cloud_model::console::ConsoleSessionStatus
            ),
            collection!(
                "image-sources",
                velstra_cloud_model::images::ImageSourceSpec,
                velstra_cloud_model::images::ImageSourceStatus
            ),
            collection!(
                "usage",
                velstra_cloud_model::usage::UsageRecordSpec,
                velstra_cloud_model::usage::UsageRecordStatus
            ),
            collection!(
                "audit",
                velstra_cloud_model::audit::AuditSpec,
                velstra_cloud_model::audit::AuditStatus
            ),
            collection!(
                "backup-schedules",
                velstra_cloud_model::backup::BackupScheduleSpec,
                velstra_cloud_model::backup::BackupScheduleStatus
            ),
            collection!(
                "releases",
                velstra_cloud_model::release::ReleaseSpec,
                velstra_cloud_model::release::ReleaseStatus
            ),
            collection!(
                "rollouts",
                velstra_cloud_model::rollout::RolloutSpec,
                velstra_cloud_model::rollout::RolloutStatus
            ),
            collection!(
                "maintenance-windows",
                velstra_cloud_model::maintenance::MaintenanceWindowSpec,
                velstra_cloud_model::maintenance::MaintenanceWindowStatus
            ),
            collection!("pools", PoolSpec, PoolStatus),
            collection!("operations", OperationSpec, OperationStatus),
            collection!("migrations", MigrationSpec, MigrationStatus),
        ]);
        Self {
            inner: Arc::new(Inner {
                releases_dir: None,
                media: std::sync::Mutex::new(BTreeMap::new()),
                // Named afterwards with `with_console_dir`, if this machine
                // has one. A cell with none serves its built-in page.
                console: None,
                requests: Requests::default(),
                store: store.clone(),
                store_backup_dir: None,
                console_ca: None,
                collections,
                cell_admins: Vec::new(),
                image_signing_keys: Vec::new(),
                served: RwLock::new(BTreeMap::new()),
                membership: std::sync::Mutex::new(None),
                placement: Placement::new(region, cell),
                verifier: verifier.clone(),
                identity: crate::sessions::IdentityStore::new(store.clone(), region, cell),
                join: None,
                limiter: std::sync::Mutex::new(velstra_cloud_model::limit::Limiter::new()),
                // Off unless a caller asks for it: a limiter is about one
                // tenant taking the write path from another, and a cell with
                // one tenant has no such problem.
                write_rate: None,
                turns: Default::default(),
            }),
        }
    }

    pub fn verifier(&self) -> &Arc<dyn TokenVerifier> {
        &self.inner.verifier
    }

    /// The sign-in surface. Everything that touches a password or a session goes
    /// through this one handle, which is what keeps that list auditable.
    pub fn identity(&self) -> &crate::sessions::IdentityStore {
        &self.inner.identity
    }

    /// Every guest in the cell that has a name and an address.
    ///
    /// Three fields per port: the guest's own name, the subnet it is on, and
    /// the address. Nothing else — not the spec, not the state, not who owns
    /// it. It is what a resolver needs and no more, and every guest on a
    /// subnet can already learn all three by scanning it.
    pub async fn directory(&self) -> ApiResult<Vec<Value>> {
        let instances: Vec<Instance> = self.typed_list("", "instances").await?;
        let ports: Vec<velstra_cloud_model::resources::Port> = self.typed_list("", "ports").await?;
        let by_name: BTreeMap<String, &velstra_cloud_model::resources::Port> =
            ports.iter().map(|p| (p.meta.name.to_string(), p)).collect();
        let mut out = Vec::new();
        for instance in &instances {
            if instance.meta.is_deleting() {
                continue;
            }
            for port in &instance.spec.ports {
                let Some(port) = by_name.get(port.as_str()) else {
                    continue;
                };
                let Some(address) = port.spec.address.as_deref() else {
                    continue;
                };
                out.push(serde_json::json!({
                    "hostname": instance.meta.name.id(),
                    "subnet": port.spec.subnet,
                    "address": address.split('/').next().unwrap_or(address),
                }));
            }
        }
        Ok(out)
    }

    /// Whether the store answers, for a readiness probe.
    ///
    /// A read of one key that is not expected to exist: it costs a round trip
    /// and no decode, and it distinguishes the two states a load balancer
    /// cares about — the process is up but cannot reach etcd, versus the
    /// process is serving. Not "is there a leader" and not "is the cell
    /// healthy": readiness is about this instance's ability to answer, and an
    /// API that reported the cell's health would take every replica out of
    /// rotation for one bad node.
    ///
    /// Within a second and a half. A read goes on looking for a member that
    /// answers for longer than a probe waits, and a probe that gave up reports
    /// a timeout where it should have reported a "no".
    pub async fn store_answers(&self) -> bool {
        const PROBE_ANSWER: std::time::Duration = std::time::Duration::from_millis(1500);
        let key = velstra_cloud_store::key_for(&self.inner.placement.cell, "readiness", "probe");
        tokio::time::timeout(PROBE_ANSWER, self.inner.store.get(&key))
            .await
            .is_ok_and(|answer| answer.is_ok())
    }

    /// Whether `who` may administer the cell — either from the started-with
    /// operator list or from their own user record.
    /// Which cell this is, for a client that has only a token and an address.
    ///
    /// The cell's own name and region, which every object carries in
    /// `meta.placement` and which a caller therefore already sees on anything
    /// it reads — but a machine being joined has read nothing yet. It has an
    /// address and a registration token, and asking it to *type* the region and
    /// the cell as well is asking it to repeat two facts the answer to this
    /// question already contains. A wrong answer there produces a machine that
    /// comes up, registers nowhere, and is found weeks later.
    pub fn placement(&self) -> &Placement {
        &self.inner.placement
    }

    pub fn is_operator(&self, who: &Identity) -> bool {
        self.inner.cell_admins.contains(&who.subject) || crate::sessions::is_cell_admin(who)
    }

    fn collection(&self, kind: &str) -> ApiResult<Arc<dyn Collection>> {
        self.inner.collections.get(kind).cloned().ok_or_else(|| {
            ApiError::new(
                Code::NotFound,
                format!("there is no collection called {kind}"),
            )
        })
    }

    // ---- reads ------------------------------------------------------------

    /// One object, by name.
    pub async fn get(&self, name: &ResourceName, who: &Identity) -> ApiResult<Value> {
        places::in_place(name)?;
        // A family is derived — grouped out of the images on the way out — so
        // there is no collection to read it from. It still has a name, the
        // listing hands that name out, and a name a listing hands out is one a
        // client will `GET`: found live, where the console linked to
        // `families/debian-13` and was told there is no such collection.
        if name.collection() == velstra_cloud_model::resources::FAMILIES {
            let parent = name.parent().map(|p| p.to_string()).unwrap_or_default();
            // A family is listed by its portable reference (`families/name`),
            // even in a project-scoped catalogue. The project in the GET path
            // selects which image wins; it is not part of the listed name.
            let wanted = format!("{}/{}", velstra_cloud_model::resources::FAMILIES, name.id());
            return self
                .list_families(&parent, who)
                .await?
                .items
                .into_iter()
                .find(|item| item["meta"]["name"].as_str() == Some(wanted.as_str()))
                .ok_or_else(|| ApiError::not_found(name));
        }
        // An audit record is judged by what it is about, and an image by whom
        // its owner shared it with, so both decisions need the record — see
        // `may_read`. Reading it first is safe: a refusal is still a refusal,
        // and the object's existence was already implied by the caller naming
        // it.
        let collection = self.collection(name.collection())?;
        if matches!(name.collection(), "audit" | "images") {
            let document = collection
                .get(&name.to_string())
                .await?
                .ok_or_else(|| ApiError::not_found(name))?;
            if !self.may_read(who, name, &document).await? {
                return Err(self.refuse_a_read(who, name).await);
            }
            let mut document = document;
            if crate::sessions::agent_node(who).is_none() {
                self.answer(&mut document, &mut Scratch::default()).await?;
            }
            self.redact_for(who, name.collection(), &mut document);
            return Ok(document);
        }
        self.authorize(who, Verb::Read, name).await?;
        let mut document = collection
            .get(&name.to_string())
            .await?
            .ok_or_else(|| ApiError::not_found(name))?;
        // Raw for a machine, for the reason `Gate::Machine` gives: an agent
        // that reads a decorated object writes its own undecorated one back,
        // every pass, for ever.
        if crate::sessions::agent_node(who).is_none() {
            self.answer(&mut document, &mut Scratch::default()).await?;
        } else if name.collection() == membership::GROUPS {
            document = self.membership().await?.tell(document).map_err(|name| {
                ApiError::internal(format!(
                    "who is in {name} cannot be told: a port of its project cannot be read"
                ))
            })?;
        }
        self.redact_for(who, name.collection(), &mut document);
        Ok(document)
    }

    /// Whether this caller is one of the parties the cell's machine names are
    /// for: an operator, or an agent reporting on its own work.
    ///
    /// One predicate, because the rule has two halves that drifted apart. The
    /// read side ([`Api::redact_for`]) takes the names off every answer a
    /// tenant gets, and shut six doors doing it — and then two *refusals* put
    /// a name straight back into a sentence, which no amount of trimming the
    /// documents can catch. A tenant told "runs on peter" in an error has
    /// learned precisely what the redaction exists to withhold, so the two
    /// halves now ask the same question in the same place.
    fn may_see_machines(&self, who: &Identity) -> bool {
        self.is_operator(who) || crate::sessions::agent_node(who).is_some()
    }

    /// Take the cell's machine names off an answer that is leaving for a tenant.
    ///
    /// Hosts are not part of a project's view — a tenant cannot list them, and a
    /// migration is refused to them whole — yet `status.node` on every instance
    /// and attachment named the machine anyway, so the console dutifully showed
    /// a customer which hypervisor runs their guest. What a tenant needs from
    /// those fields is nothing: placement is the cell's business, and where the
    /// guest is running is not something they can act on.
    ///
    /// Removed rather than blanked (`skip_serializing_if` keeps an absent field
    /// absent), on the way *out* only: agents and operators read the same
    /// objects unredacted, and nothing stored changes.
    fn redact_for(&self, who: &Identity, kind: &str, document: &mut Value) {
        if self.may_see_machines(who) {
            return;
        }
        // The client keyring is published on the cluster's status so every
        // hypervisor can read it; it is still a credential, and nobody who is
        // not an operator has a use for it.
        if kind == "ceph-clusters"
            && let Some(status) = document.get_mut("status").and_then(Value::as_object_mut)
        {
            status.remove("clientKeyring");
        }
        // `captures` is the sixth door: the API itself writes the guest's
        // machine onto `spec.node` (it is the assignee — only the machine with
        // the disk can copy it), and the agent claims `status.node`. Both
        // right, both the cell's, and both were served to the tenant who asked
        // for the template.
        if !matches!(
            kind,
            "instances" | "attachments" | "console-sessions" | "ports" | "captures"
        ) {
            return;
        }
        for half in ["spec", "status"] {
            if let Some(part) = document.get_mut(half).and_then(Value::as_object_mut) {
                part.remove("node");
            }
        }
        // A guest sees its own hardware, so the machine type stays. Which
        // release the cell runs is for those who upgrade it.
        if let Some(process) = document
            .pointer_mut("/status/hypervisor")
            .and_then(Value::as_object_mut)
        {
            process.remove("version");
        }
        // The fifth door, found live in a tenant's own list after the other
        // four were shut: a port carries the machine's name twice — the two
        // `node` fields above, and again in the words of the computed Ready
        // condition ("carried by horst"). The fields go the same way as an
        // instance's; the sentence is rewritten without the name, keeping the
        // status and reason a tenant legitimately reads.
        if kind == "ports" {
            if let Some(conditions) = document
                .pointer_mut("/status/conditions")
                .and_then(Value::as_array_mut)
            {
                for c in conditions.iter_mut() {
                    if c.get("kind").and_then(Value::as_str) != Some("Ready") {
                        continue;
                    }
                    let message = match c.get("reason").and_then(Value::as_str) {
                        Some("Programmed") => "programmed and carried",
                        Some("NotProgrammed") => "the guest that uses it is not up yet",
                        _ => continue,
                    };
                    c["message"] = json!(message);
                }
            }
        }
    }

    /// Everything in a collection under `parent`, plus the revision the list is
    /// good from.
    ///
    /// The revision is taken **before** the read, so a watch started from it
    /// may repeat an event but can never skip one. The other order loses
    /// whatever was written while the list was being assembled, which is the
    /// bug that makes a console quietly stale until somebody reloads it.
    /// Name the subjects that may do anything anywhere in this cell.
    ///
    /// Called by the server process from its own configuration. A cell with none
    /// is not broken: it simply has no operator, and every request is decided by
    /// the bindings on the project it touches. What it cannot do is register a
    /// node or create a project, which is the honest consequence of nobody
    /// having been made responsible for the cell.
    /// Read the built console out of a directory, if there is one there.
    ///
    /// Named by the caller rather than read from the environment inside the
    /// handler, so a test can serve a console it wrote itself and two tests in
    /// the same process cannot disagree about which one this is.
    /// Tell this API what to say to a machine that wants to join.
    ///
    /// `urls` are tried in order by the joiner and must be names the
    /// certificate at `cert_pem` verifies for. They are, because the code that
    /// writes `VELSTRA_ADVERTISE` is the code that chose the certificate's
    /// names — one list, two consumers, and nothing here parses X.509 to check.
    pub fn with_join_facts(mut self, urls: Vec<String>, cert_pem: String) -> Self {
        let urls: Vec<String> = urls
            .into_iter()
            .map(|u| u.trim().to_string())
            .filter(|u| !u.is_empty())
            .collect();
        if !urls.is_empty() && !cert_pem.trim().is_empty() {
            Arc::get_mut(&mut self.inner)
                .expect("with_join_facts is called before the Api is shared")
                .join = Some(JoinFacts { urls, cert_pem });
        }
        self
    }

    /// The join token for a freshly issued credential, or `None` when this
    /// API has nothing a stranger could reach.
    fn join_token(
        &self,
        id: &str,
        node_token: Option<&str>,
        pool: Option<(&str, &str)>,
    ) -> Option<String> {
        let facts = self.inner.join.as_ref()?;
        Some(
            velstra_cloud_wire::join::JoinToken {
                v: 1,
                region: self.inner.placement.region.clone(),
                cell: self.inner.placement.cell.clone(),
                node: id.to_string(),
                urls: facts.urls.clone(),
                ca: facts.cert_pem.clone(),
                token: node_token.unwrap_or_default().to_string(),
                pool: pool.map(|(id, token)| velstra_cloud_wire::join::PoolJoin {
                    id: id.to_string(),
                    token: token.to_string(),
                }),
            }
            .encode(),
        )
    }

    pub fn with_console_dir(mut self, dir: &std::path::Path) -> Self {
        let read = crate::console_files::Console::read(dir).map(Arc::new);
        let inner =
            Arc::get_mut(&mut self.inner).expect("the console is named before the API is shared");
        inner.console = read;
        self
    }

    /// The built console, or `None` when this machine has none.
    pub fn console(&self) -> Option<&crate::console_files::Console> {
        self.inner.console.as_deref()
    }

    pub fn with_cell_admins(mut self, admins: Vec<String>) -> Self {
        let inner =
            Arc::get_mut(&mut self.inner).expect("cell admins are named before the API is shared");
        inner.cell_admins = admins;
        self
    }

    /// Name the keys an image signature may verify under.
    ///
    /// Without any, `spec.signature` is refused at admission, as it always was.
    /// With them, a signature that verifies is stored and one that does not is
    /// refused with the reason — so a stored signature is a verified one, which
    /// is what lets the console show *verified* honestly.
    pub fn with_image_signing_keys(
        mut self,
        keys: Vec<velstra_cloud_model::images::SigningKey>,
    ) -> Self {
        let inner =
            Arc::get_mut(&mut self.inner).expect("signing keys are named before the API is shared");
        inner.image_signing_keys = keys;
        self
    }

    /// Where releases live on this machine. See `install_medium` and
    /// `release_file`.
    pub fn with_releases_dir(mut self, dir: std::path::PathBuf) -> Self {
        let inner = Arc::get_mut(&mut self.inner)
            .expect("the releases dir is named before the API is shared");
        inner.releases_dir = Some(dir);
        self
    }

    /// Name where the store's snapshots go. See `Inner::store_backup_dir`.
    pub fn with_store_backups(mut self, dir: std::path::PathBuf) -> Self {
        let inner = Arc::get_mut(&mut self.inner)
            .expect("the backup dir is named before the API is shared");
        inner.store_backup_dir = Some(dir);
        self
    }

    /// Whose certificates to believe when a node serves its console over TLS.
    ///
    /// A cell's nodes carry certificates its own authority signed, not ones a
    /// public root vouches for. Without this the console proxy falls back to
    /// the public roots, which answer "unknown issuer" to every node in a
    /// private cell — so a node that went to the trouble of serving TLS would
    /// be one nobody could attach to.
    pub fn with_console_ca(mut self, ca: std::path::PathBuf) -> Self {
        let inner = Arc::get_mut(&mut self.inner)
            .expect("the console CA is named before the API is shared");
        inner.console_ca = Some(ca);
        self
    }

    /// The CA a console stream is verified against, if one was named.
    pub fn console_ca(&self) -> Option<&std::path::Path> {
        self.inner.console_ca.as_deref()
    }

    /// Cap how fast one caller may **write**.
    ///
    /// Off unless asked for. What it stops is the ordinary accident — a script
    /// in a loop, a controller with no backoff — taking the cell's write path
    /// from everybody else; it is not a security boundary and does not pretend
    /// to be one.
    pub fn with_write_rate(mut self, rate: velstra_cloud_model::limit::Rate) -> Self {
        let inner =
            Arc::get_mut(&mut self.inner).expect("a write rate is set before the API is shared");
        inner.write_rate = Some(rate);
        self
    }

    /// Take one caller's write token, or say how long to wait.
    ///
    /// Node agents are exempt, and that is not a convenience: an agent reports
    /// when something changed, and something changing is not something it can
    /// defer. Refusing one would make it retry, fall behind, and eventually be
    /// judged unreachable by the control plane that was itself the reason.
    pub fn may_write_now(&self, who: &Identity) -> ApiResult<()> {
        let Some(rate) = self.inner.write_rate else {
            return Ok(());
        };
        if crate::sessions::agent_node(who).is_some() {
            return Ok(());
        }
        let now = velstra_cloud_model::meta::Timestamp::now();
        let verdict = {
            let mut limiter = self.inner.limiter.lock().unwrap();
            // Swept here rather than on a timer: the map only grows when
            // somebody is spending, and this runs exactly then.
            limiter.forget_idle(rate, now);
            limiter.take(&who.subject, rate, now)
        };
        match verdict {
            velstra_cloud_model::limit::Verdict::Allowed => Ok(()),
            velstra_cloud_model::limit::Verdict::Wait { millis } => Err(ApiError::new(
                Code::ResourceExhausted,
                format!(
                    "too many writes at once; this one would be the {} in a second. Try again in \
                     {millis} ms — the same request, unchanged, will be accepted then.",
                    rate.per_second + 1
                ),
            )
            .retry_after(millis)),
        }
    }

    /// Whether `who` may `verb` `name`, from the bindings on the project that
    /// governs it — or from the operator list, for anything outside every
    /// project.
    ///
    /// One function, called at the top of every entry point, because an
    /// authorisation rule spread across eleven call sites is an authorisation
    /// rule with a hole in it.
    /// The gate every request passes, and the one place a refusal is recorded.
    ///
    /// Wrapped rather than scattered: a refusal written at each call site is a
    /// refusal somebody forgets to write at the next one, and the call site
    /// that forgets is the one an audit is eventually about.
    async fn authorize(&self, who: &Identity, verb: Verb, name: &ResourceName) -> ApiResult<()> {
        self.authorize_for(who, verb, name, name.collection()).await
    }

    /// The same, asking about a collection the name does not itself carry.
    ///
    /// One case: **listing**. `GET /projects/p1/instances` authorises Read on
    /// `projects/p1`, and asking that as a question about *projects* was
    /// harmless while every role was a rung — a viewer reads everything, so the
    /// answer was the same either way. It stops being harmless the moment a role
    /// can name collections: somebody granted `operate` on `instances` could not
    /// list them, because the question asked was whether they may read the
    /// project object, and their role says nothing about projects.
    ///
    /// So the list path asks about what is being listed. Nothing else changes:
    /// reading one object already asks about that object's own kind.
    async fn authorize_for(
        &self,
        who: &Identity,
        verb: Verb,
        name: &ResourceName,
        kind: &str,
    ) -> ApiResult<()> {
        let verdict = self.judge(who, verb, name, kind).await;
        // A broken policy store is an outage, not a decision to deny this
        // person. Recording it as an access refusal misleads the audit reader.
        if let Err(refusal) = &verdict
            && refusal.code == Code::PermissionDenied
        {
            self.record_refusal(who, verb, name, &refusal.to_string())
                .await;
        }
        verdict
    }

    /// Note that somebody was told no.
    ///
    /// Best-effort on purpose. A refusal that could not be written is still a
    /// refusal, and failing the request because the record failed would turn a
    /// full disk into an outage — while *granting* it would be worse. So the
    /// answer is unchanged either way and the miss is logged.
    ///
    /// The id collapses repeats within a minute (see
    /// [`velstra_cloud_model::audit::record_id`]), which is what stops somebody
    /// filling the store by hammering a forbidden path.
    async fn record_refusal(&self, who: &Identity, verb: Verb, name: &ResourceName, detail: &str) {
        let spelled = match verb {
            Verb::Read => "read",
            Verb::Operate => "operate",
            Verb::Write => "write",
            Verb::Administer => "administer",
        };
        self.record(
            velstra_cloud_model::audit::AuditKind::Refused,
            &who.subject,
            spelled,
            &name.to_string(),
            detail,
        )
        .await;
    }

    /// Note that somebody changed something.
    ///
    /// Called after the change is written, not before: an audit line for a
    /// change that was then refused would be a lie, and the refusal has its
    /// own line. Best-effort like the refusal above, and for the same reason —
    /// a full disk must not turn a working cell into an outage.
    pub async fn record_change(&self, who: &Identity, verb: &str, name: &ResourceName) {
        // A sentence, like every other line in this collection carries. It is
        // not decoration: `detail` is the column a console renders, and a kind
        // of line that left it empty would be a blank row beside full ones.
        let said = match verb {
            "create" => "created it",
            "update" => "changed it",
            "delete" => "asked for it to be deleted",
            other => other,
        };
        self.record(
            velstra_cloud_model::audit::AuditKind::Changed,
            &who.subject,
            verb,
            &name.to_string(),
            said,
        )
        .await;
    }

    /// Note that a session began or ended.
    ///
    /// `subject` rather than an `Identity`, because a failed sign-in has no
    /// identity — and the failures are the half of this an operator needs when
    /// they are asked whether an account was under attack.
    pub async fn record_session(
        &self,
        kind: velstra_cloud_model::audit::AuditKind,
        subject: &str,
        detail: &str,
    ) {
        self.record(kind, subject, "", "", detail).await;
    }

    /// One line in the audit, whatever kind it is.
    async fn record(
        &self,
        kind: velstra_cloud_model::audit::AuditKind,
        subject: &str,
        verb: &str,
        target: &str,
        detail: &str,
    ) {
        use velstra_cloud_model::audit::{AuditSpec, AuditStatus, record_id};

        let at = velstra_cloud_model::meta::Timestamp::now();
        let spelled = verb;
        let who = Identity::new(subject);
        let name_string = target.to_string();
        let id = record_id(kind, &who.subject, spelled, &name_string, at);
        let Ok(record_name) = ResourceName::parse(&format!("audit/{id}")) else {
            return;
        };
        let Ok(collection) = self.collection("audit") else {
            return;
        };
        let spec = AuditSpec {
            kind,
            subject: who.subject.clone(),
            target: name_string.clone(),
            verb: spelled.to_string(),
            // The same sentence the caller was given. A paraphrase is one an
            // operator has to correlate by hand against what the person
            // actually saw.
            detail: detail.to_string(),
            at,
        };
        let meta = velstra_cloud_model::meta::Meta::new(record_name, self.inner.placement.clone());
        let (Ok(meta), Ok(spec)) = (serde_json::to_value(&meta), serde_json::to_value(&spec))
        else {
            return;
        };
        // An id already taken means this was noted within the last minute.
        // That is the flood defence working, not a failure.
        if let Err(e) = collection.create(meta, spec).await {
            if e.code != Code::AlreadyExists {
                tracing::warn!(error = %e.message, "could not record an audit line");
            }
        }
        let _ = AuditStatus::default();
    }

    /// The refusal a read gets, recorded as one — the same sentence `authorize`
    /// would have produced, so a caller cannot tell the two paths apart and the
    /// audit carries one shape of line for "was told no".
    async fn refuse_a_read(&self, who: &Identity, name: &ResourceName) -> ApiError {
        match self.authorize(who, Verb::Read, name).await {
            Err(e) => e,
            // Reached only if the ordinary rule would have allowed it, which
            // `may_read` already tried. Refusing anyway would be a lie; this is
            // the branch that cannot happen, spelled out rather than unwrapped.
            Ok(()) => ApiError::forbidden("this record is not yours to read"),
        }
    }

    /// Whether this caller may read this object, given the object itself.
    ///
    /// Ordinarily this is `judge` on the name and nothing more. The exception
    /// is an **audit record**, which is a cell-wide object *about* something
    /// else — and judging it by its own name means only a cell operator ever
    /// sees one. That left the person whose request was refused unable to read
    /// the sentence explaining it, which is precisely backwards: "I clicked
    /// delete and nothing happened" is answered by a record they may not open.
    ///
    /// So a record is readable by anyone who may read **what it is about**, and
    /// by **the person it is about**. Neither leaks: the first already reads
    /// the target, and the second is their own refusal. Everything else about
    /// the cell — who else was refused what — stays an operator's.
    /// A storage failure while checking bindings is an error, not a hidden
    /// row in a list that falsely claims to be complete.
    async fn may_read(
        &self,
        who: &Identity,
        name: &ResourceName,
        document: &Value,
    ) -> ApiResult<bool> {
        match self.judge(who, Verb::Read, name, name.collection()).await {
            Ok(()) => return Ok(true),
            Err(error) if error.code == Code::PermissionDenied => {}
            Err(error) => return Err(error),
        }
        // An image its owner shared. A one-way grant: whoever receives it may
        // read and boot, and this is a *read* check — editing, retiring and
        // deleting still go through `authorize`, which knows nothing about
        // sharing and refuses as it always did.
        //
        // Read off the document rather than by fetching the image: the
        // document is what the caller already has, and a second read here
        // would be one per row of a listing.
        //
        // The question asked of each named project is the ordinary one — "may
        // this caller read images *there*" — so sharing grants nothing a
        // person did not already hold somewhere; it only says which image
        // their existing access now reaches.
        if name.collection() == "images"
            && let Some(shared) = document["spec"]["shared_with"].as_array()
        {
            for entry in shared.iter().filter_map(Value::as_str) {
                // Shared with the cell. Any caller who got this far is
                // authenticated, which is what "every project" means: a golden
                // image a provider publishes once instead of copying it into
                // every tenant.
                if entry == velstra_cloud_model::resources::SHARED_WITH_EVERY_PROJECT {
                    return Ok(true);
                }
                let project = entry.strip_prefix("projects/").unwrap_or(entry);
                // Any well-formed name in that project's images: the question
                // is about the collection, and `judge` reads the project's
                // bindings rather than going looking for the object.
                let Ok(there) = ResourceName::parse(&format!("projects/{project}/images/any"))
                else {
                    continue;
                };
                match self.judge(who, Verb::Read, &there, "images").await {
                    Ok(()) => return Ok(true),
                    Err(error) if error.code == Code::PermissionDenied => {}
                    Err(error) => return Err(error),
                }
            }
        }
        if name.collection() != "audit" {
            return Ok(false);
        }
        let spec = &document["spec"];
        if spec.get("subject").and_then(Value::as_str) == Some(who.subject.as_str())
            && !who.subject.is_empty()
        {
            return Ok(true);
        }
        let Some(target) = spec.get("target").and_then(Value::as_str) else {
            return Ok(false);
        };
        let Ok(target) = ResourceName::parse(target) else {
            return Ok(false);
        };
        // A record of somebody asking for a thing there cannot be.
        if places::in_place(&target).is_err() {
            return Ok(false);
        }
        match self
            .judge(who, Verb::Read, &target, target.collection())
            .await
        {
            Ok(()) => Ok(true),
            Err(error) if error.code == Code::PermissionDenied => Ok(false),
            Err(error) => Err(error),
        }
    }

    /// Project membership and effective permissions for a session. The
    /// display role is retained for older clients, but it cannot express two
    /// additive bindings or a custom role's collection-specific grants.
    pub async fn project_access(
        &self,
        who: &Identity,
    ) -> ApiResult<(
        BTreeMap<String, String>,
        BTreeMap<String, BTreeMap<String, Vec<Verb>>>,
    )> {
        let mut roles = BTreeMap::new();
        let mut capabilities = BTreeMap::new();
        let projects = self
            .typed_list::<ProjectSpec, ProjectStatus>("", "projects")
            .await?;
        let mut memberships = Vec::new();
        let mut ancestor_bindings: BTreeMap<String, Vec<velstra_cloud_model::authz::Binding>> =
            BTreeMap::new();
        for project in projects {
            if project.meta.is_deleting() {
                continue;
            }
            let mut bindings = project.spec.bindings.clone();
            let inherited = if let Some(cached) = ancestor_bindings.get(&project.spec.parent) {
                cached.clone()
            } else {
                let inherited = self.bindings_above(&project.spec.parent).await?;
                ancestor_bindings.insert(project.spec.parent.clone(), inherited.clone());
                inherited
            };
            bindings.extend(inherited);
            let held = bindings
                .iter()
                .filter(|b| b.members.iter().any(|m| m == &who.subject))
                .map(|b| b.role.clone());
            let mut best: Option<Role> = None;
            for role in held {
                best = Some(match best {
                    None => role,
                    Some(have) => strongest(have, role),
                });
            }
            if let Some(role) = best {
                memberships.push((project.meta.name.id().to_string(), bindings, role));
            }
        }
        // A role shared by many projects is one definition. Resolve the union
        // once per session request instead of fetching it for every project.
        let all_bindings: Vec<_> = memberships
            .iter()
            .flat_map(|(_, bindings, _)| bindings.iter().cloned())
            .collect();
        let defined = self.defined_roles(&all_bindings).await?;
        for (project, bindings, role) in memberships {
            let mut permitted = BTreeMap::new();
            for collection in velstra_cloud_console::COLLECTIONS {
                if collection.scope != velstra_cloud_console::Scope::Project
                    || collection.id == "migrations"
                {
                    continue;
                }
                let verbs: Vec<Verb> = [Verb::Read, Verb::Operate, Verb::Write, Verb::Administer]
                    .into_iter()
                    .filter(|verb| {
                        may(
                            &who.subject,
                            &self.inner.cell_admins,
                            &bindings,
                            *verb,
                            collection.id,
                            &defined,
                        )
                        .is_ok()
                    })
                    .collect();
                if !verbs.is_empty() {
                    permitted.insert(collection.id.to_string(), verbs);
                }
            }
            let project_verbs: Vec<Verb> =
                [Verb::Read, Verb::Operate, Verb::Write, Verb::Administer]
                    .into_iter()
                    .filter(|verb| {
                        may(
                            &who.subject,
                            &self.inner.cell_admins,
                            &bindings,
                            *verb,
                            "projects",
                            &defined,
                        )
                        .is_ok()
                    })
                    .collect();
            if !project_verbs.is_empty() {
                permitted.insert("projects".to_string(), project_verbs);
            }
            capabilities.insert(project.clone(), permitted);
            roles.insert(project, role.to_string());
        }
        Ok((roles, capabilities))
    }

    async fn judge(
        &self,
        who: &Identity,
        verb: Verb,
        name: &ResourceName,
        kind: &str,
    ) -> ApiResult<()> {
        places::in_place(name)?;
        // Two ways to be an operator, and both are checked here so no call site
        // has to remember either. The started-with list is configuration and
        // cannot be revoked from inside the cell — it is the escape hatch for an
        // installation whose stored administrators are all disabled. The scope
        // is a fact about the signed-in user, resolved once at authentication,
        // and it is what lets an operator be *appointed* without a restart.
        if self.is_operator(who) {
            return Ok(());
        }
        // A node agent may **read** the cell, and only read it. A node needs
        // tenant network config, images and the node list to run its guests, and
        // it reads all of that the way it always has — the change per-node
        // identity makes is not to what a node may see but to what it may write.
        // Its one write is a status report, which does not come through here at
        // all: it goes through `report_status`, authorised by the ownership rule
        // in `judge` rather than by a project binding. So a node's `Read` is
        // granted and its `Write`/`Administer` fall through to the ordinary rules
        // below, which refuse it — a node holds no binding anywhere.
        if verb == Verb::Read && crate::sessions::agent_node(who).is_some() {
            if velstra_cloud_model::authz::a_machine_may_read(kind) {
                return Ok(());
            }
            // The cell's accounts are not the machine room. This used to be
            // granted here and refused one screen away, in the list path — so a
            // pool agent's token was told no for `/users` and handed
            // `/users/admin`. Whichever of the two was right, having both was
            // not.
            return Err(ApiError::forbidden(format!(
                "{kind} are the cell's own. A machine agent reads what it runs on —                  nodes, pools, backup targets, Ceph clusters — and not this."
            )));
        }
        // A migration is about machines, whoever's project holds the record.
        // Its spec names two hosts, and hosts are invisible to a tenant by
        // design — so the object is the operator's whole, reads included. The
        // guest's own sheet tells a tenant everything they were ever going to
        // learn from it: where their machine is running is not on it.
        //
        // Below the agent pass, above the project bindings: node agents read
        // migrations to do the moving, and a project editor must not.
        if kind == "migrations" {
            return Err(ApiError::forbidden(
                "migrations are a cell operator's: they name the machines a guest moves \
                 between, and machines are not part of a project's view",
            ));
        }
        // The image catalogue: cell-scoped images are the cell's *published*
        // ones, and everybody in it may read them.
        //
        // Without this rule the platform has no notion of a public image at all.
        // Images live under projects, so an operator who registers Debian once
        // has registered it for one tenant; every other project has to fetch and
        // store its own copy of the same bytes, and nobody browsing the console
        // can see what is on offer before they have already put something there.
        //
        // Read, and only read. Creating outside a project is already an
        // operator's alone (see `create`), which is exactly the rule worth
        // having: anybody may boot from the catalogue, only the cell may put
        // something in it. A tenant that wants a private image still makes one
        // under its own project, where its own bindings govern it.
        if verb == Verb::Read && name.collection() == "images" && name.parent().is_none() {
            return Ok(());
        }
        // The size menu, by the same argument again: a tenant picks a flavor
        // by name, so they must be able to read the list of them. Read, and
        // only read — defining a size is capacity planning, and that is the
        // cell's.
        if verb == Verb::Read && name.collection() == "flavors" {
            return Ok(());
        }
        // The cell's public networks, by the same argument as the catalogue.
        //
        // A public address pool is an external network the operator made at
        // cell scope, with real prefixes on its subnets. A tenant assigns an
        // address out of it to their guest — which means they have to be able
        // to *see* the pool: its name to write into a floating IP, its subnets
        // to know whether the cell offers v4, v6 or both. Read, and only read:
        // creating at cell scope is already an operator's alone, which is
        // exactly the split — anybody may draw from the pool, only the cell
        // may declare one.
        if verb == Verb::Read
            && matches!(name.collection(), "networks" | "subnets")
            && name.parent().is_none()
        {
            return Ok(());
        }
        // A folder is governed by itself and by the folders above it: granting
        // somebody Admin on `folders/eng` is what lets them manage `eng`, the
        // same way a project governs itself.
        if name.collection() == "folders" && name.parent().is_none() {
            let bindings = self.bindings_from(&name.to_string()).await?;
            let defined = self.defined_roles(&bindings).await?;
            return may(
                &who.subject,
                &self.inner.cell_admins,
                &bindings,
                verb,
                kind,
                &defined,
            )
            .map_err(|denied| ApiError::forbidden(denied.to_string()));
        }
        let Some(project) = governing_project(name) else {
            // Outside every project: a node, a pool, the projects collection.
            // These are the cell's, and only an operator has the cell.
            return Err(ApiError::forbidden(
                "this is a cell-wide resource; only a cell operator may touch it",
            ));
        };
        // Read the project's bindings, then the bindings of every folder above
        // it. A project that is not there refuses in the same words as one that
        // refuses, so the error is not an oracle for which projects exist.
        let mut bindings = Vec::new();
        let mut parent = String::new();
        if let Some(p) = self.typed_project(&project).await? {
            bindings = p.spec.bindings;
            parent = p.spec.parent;
        }
        bindings.extend(self.bindings_above(&parent).await?);
        let defined = self.defined_roles(&bindings).await?;
        may(
            &who.subject,
            &self.inner.cell_admins,
            &bindings,
            verb,
            kind,
            &defined,
        )
        .map_err(|denied| ApiError::forbidden(denied.to_string()))
    }

    /// Whether `who` may follow the references a spec carries out of its own
    /// project.
    ///
    /// [`crate::refs::check`] says a reference is *well-formed*. It says nothing
    /// about who may follow it, and for a long time nothing else did either: a
    /// write was authorised against the project the object lives in, and then
    /// the object was allowed to name whatever it liked. A tenant could create a
    /// volume in their own project whose `sourceSnapshot` pointed at another
    /// tenant's snapshot — every check passed, and the pool then cloned somebody
    /// else's bytes into a volume the caller owns. `image`, `volume` and
    /// `instance` are the same shape.
    ///
    /// A reference that stays inside the object's own project costs nothing at
    /// all: the projects match and no binding is read, which is every ordinary
    /// request. Only crossing a boundary is a question worth asking.
    ///
    /// The question is asked of the *project*, never of the object being named:
    /// [`Api::authorize`] reads the governing project's bindings and never goes
    /// looking for the reference itself. So the fields that are deliberately
    /// shape-only — a port's `security_groups`, a router's `networks`, a
    /// floating IP's `port` — stay shape-only, and naming something that does
    /// not exist yet is still allowed. It also means a caller who is refused is
    /// refused in the same words whether the thing they named is there or not,
    /// so this cannot be used to find out what another tenant has.
    /// What the project this request lands in is allowed to reach for.
    ///
    /// Read once per request that needs it. A project that is not there — or
    /// cannot be read — answers with the closed policy, which is the safe
    /// direction: a permission question whose input is missing must not resolve
    /// to yes.
    async fn policy_of(&self, project: Option<&str>) -> ProjectPolicy {
        let Some(project) = project else {
            return ProjectPolicy::default();
        };
        match self.typed_project(project).await {
            Ok(Some(p)) => p.spec.policy,
            _ => ProjectPolicy::default(),
        }
    }

    /// Whether this caller may put a network on the bridge it named.
    ///
    /// Three answers in one place, in this order:
    ///
    /// * an empty bridge is a logical network and is nobody's business;
    /// * a cell operator may name anything — they are the provider;
    /// * anybody else may name a bridge **their project was given**.
    ///
    /// That last one is the whole point of a per-project policy: "may use host
    /// bridges" is not a thing anybody means. What they mean is *this* VLAN, the
    /// one that customer's cage is on, and the cell says which per customer.
    async fn refuse_a_bridge_this_project_was_not_given(
        &self,
        spec: &Value,
        project: Option<&str>,
        who: &Identity,
    ) -> ApiResult<()> {
        let bridge = spec
            .get("host_bridge")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if bridge.is_empty() || self.is_operator(who) {
            return Ok(());
        }
        let policy = self.policy_of(project).await;
        if policy.may_use_bridge(bridge) {
            return Ok(());
        }
        Err(ApiError::forbidden(if policy.host_bridges.is_empty() {
            format!(
                "this project may not put a network on a host bridge, so `{bridge}` is not \
                 something it can ask for. A guest on one is on whatever the machine is on, past \
                 this platform's addressing and its security groups — which is why it is granted \
                 per project by whoever runs the cell, on `spec.policy.hostBridges`."
            )
        } else {
            format!(
                "this project was given {}, not `{bridge}`. Host bridges are granted by name \
                 because what anybody means by one is a particular wire, not the ability to \
                 name wires.",
                policy
                    .host_bridges
                    .iter()
                    .map(|b| format!("`{b}`"))
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        })
        .at("spec.hostBridge"))
    }

    /// Whether this caller may hand a guest a piece of the host.
    async fn refuse_a_device_this_project_was_not_given(
        &self,
        spec: &Value,
        project: Option<&str>,
        who: &Identity,
    ) -> ApiResult<()> {
        let wants = spec
            .get("devices")
            .and_then(Value::as_array)
            .is_some_and(|d| !d.is_empty());
        if !wants || self.is_operator(who) || self.policy_of(project).await.device_passthrough {
            return Ok(());
        }
        Err(ApiError::forbidden(
            "this project may not pass hardware through to a guest. A passed-through device is a \
             physical thing one guest holds and no other guest can have, so it is granted per \
             project by whoever runs the cell, on `spec.policy.devicePassthrough`.",
        )
        .at("spec.devices"))
    }

    /// The same for a guest that is there. What it has already stays, also after
    /// the leave was taken back, and may be given up one by one.
    async fn refuse_hardware_added_without_leave(
        &self,
        name: &ResourceName,
        spec: &Value,
        who: &Identity,
    ) -> ApiResult<()> {
        let Some(asked) = spec.get("devices").filter(|devices| !devices.is_null()) else {
            return Ok(());
        };
        let stored: Instance = self.typed(name).await?;
        let mut has = stored.spec.devices;
        let asked = asked.as_array().map(Vec::as_slice).unwrap_or_default();
        let is_more = asked.iter().any(|class| {
            let kept = has.iter().position(|one| class == one);
            kept.map(|at| has.swap_remove(at)).is_none()
        });
        if !is_more {
            return Ok(());
        }
        let project = governing_project(name);
        self.refuse_a_device_this_project_was_not_given(spec, project.as_deref(), who)
            .await
    }

    /// Whether this change gives a guest other numbers than it has.
    async fn is_another_size(&self, name: &ResourceName, spec: &Value) -> ApiResult<bool> {
        let sizes = ["vcpus", "memory_mib", "root_disk_gib"];
        if sizes.iter().all(|size| spec.get(size).is_none()) {
            return Ok(false);
        }
        let stored: Instance = self.typed(name).await?;
        let stored = json!(stored.spec);
        Ok(sizes
            .iter()
            .any(|size| spec.get(size).is_some_and(|asked| *asked != stored[*size])))
    }

    /// A guest that is made on a node of the operator's choice passes the
    /// scheduler by, which gives the others their machine type. Without a node
    /// that says what it has, it keeps the one it is started with.
    async fn settle_machine_type(&self, spec: &mut Value) {
        let has = |field: &str| spec.get(field).is_some_and(|value| !value.is_null());
        if !has("node") || has("machine_type") {
            return;
        }
        let nodes: Vec<Node> = self.typed_list("", "nodes").await.unwrap_or_default();
        if let Some(newest) = velstra_cloud_model::hypervisor::newest_shared(&nodes) {
            spec["machine_type"] = json!(newest);
        }
    }

    /// Whether this caller may claim an address the world can reach.
    async fn refuse_a_public_address_this_project_was_not_given(
        &self,
        project: Option<&str>,
        who: &Identity,
    ) -> ApiResult<()> {
        if self.is_operator(who) || self.policy_of(project).await.floating_ips {
            return Ok(());
        }
        Err(ApiError::forbidden(
            "this project may not hold public addresses. They are a claim on address space the \
             cell was given by whoever is above it, so they are granted per project by whoever \
             runs the cell, on `spec.policy.floatingIps`.",
        )
        .at("spec"))
    }

    /// Resolve a named size into the three numbers everything else reads.
    ///
    /// `flavor: m1-small` (or `flavors/m1-small` — both spellings, like every
    /// cell-scoped reference) copies the flavor's vcpus, memory and root disk
    /// into the spec, overwriting whatever was typed beside it: a guest that
    /// says `m1-small` *is* one, and two of the fields disagreeing with the
    /// name would be a label, not a size. Stored with the name kept, so a
    /// person can see what was picked.
    async fn settle_flavor(&self, spec: &mut Value) -> ApiResult<()> {
        let Some(named) = spec
            .get("flavor")
            .and_then(Value::as_str)
            .map(str::to_string)
        else {
            return Ok(());
        };
        if named.is_empty() {
            spec.as_object_mut().map(|m| m.remove("flavor"));
            return Ok(());
        }
        let full = if named.starts_with("flavors/") {
            named.clone()
        } else {
            format!("flavors/{named}")
        };
        let flavor: velstra_cloud_model::resources::Flavor = self
            .typed(&ResourceName::parse(&full).map_err(ApiError::from)?)
            .await
            .map_err(|_| {
                ApiError::invalid(format!(
                    "{named} is not a flavor this cell offers — the flavors list says what is"
                ))
                .at("spec.flavor")
            })?;
        spec["flavor"] = json!(full);
        spec["vcpus"] = json!(flavor.spec.vcpus);
        spec["memory_mib"] = json!(flavor.spec.memory_mib);
        spec["root_disk_gib"] = json!(flavor.spec.root_disk_gib);
        Ok(())
    }

    /// Hand-sized guests are a project privilege once the cell has a menu.
    ///
    /// A cell with no flavors has no menu to hold anybody to — refusing every
    /// size then would be a cell where nothing can be made — so the rule only
    /// exists once the operator has defined at least one. From then on a
    /// tenant picks by name unless their project was opened for custom sizes,
    /// which is the same deliberate, recorded act as opening floating IPs.
    async fn refuse_a_hand_sized_guest_without_leave(
        &self,
        spec: &Value,
        project: Option<&str>,
        who: &Identity,
    ) -> ApiResult<()> {
        if self.is_operator(who) {
            return Ok(());
        }
        if spec
            .get("flavor")
            .and_then(Value::as_str)
            .is_some_and(|f| !f.is_empty())
        {
            return Ok(());
        }
        if self.policy_of(project).await.custom_sizes {
            return Ok(());
        }
        let offered: Vec<velstra_cloud_model::resources::Flavor> =
            self.typed_list("", "flavors").await.unwrap_or_default();
        if offered.is_empty() {
            return Ok(());
        }
        Err(ApiError::forbidden(
            "this project sizes guests by flavor: pick one from the flavors list. Sizing by \
             hand is granted per project by whoever runs the cell, on `spec.policy.customSizes`.",
        )
        .at("spec.flavor"))
    }

    /// A port belongs to one guest.
    ///
    /// Nothing used to say so, and the consequence was silent and total: two
    /// instances naming one port claim one MAC on one tap, the node sees the
    /// clash and — correctly — answers DHCP for **neither**, so *both* guests
    /// boot with no address, no metadata, no user and no SSH key. The node says
    /// so in its journal and nowhere else, so what an operator sees is two
    /// machines that run and cannot be reached, with nothing on either object
    /// to explain it.
    ///
    /// Refused here instead, where the second instance is still a request
    /// somebody is making, and the sentence can name the guest that already has
    /// it. A port with no guest is the ordinary case and costs one list.
    /// Refuse an address the subnet named cannot give.
    ///
    /// **Pinning is real, and unjudged it was a way to take somebody's
    /// address.** `ipam::assign` returns the moment it sees a pinned address —
    /// by design, because an address once given is never moved — and nothing
    /// upstream asked whether the pin was one the subnet could honour. So a
    /// tenant could write another port's address, a floating IP's, a VIP, the
    /// gateway itself, or an address from a different range entirely; two
    /// guests came up on one address with no object anywhere saying so.
    ///
    /// Asked of `ipam::taken`, not re-derived: that is the one count of what a
    /// subnet has already promised, and two counts would eventually disagree.
    ///
    /// A pin whose subnet does not exist yet is **not** refused here. Creating
    /// a port before its subnet is a legal ordering and the controller already
    /// says so on the object; turning it into an error at the door would break
    /// a shape somebody is using.
    async fn refuse_an_address_this_subnet_cannot_give(
        &self,
        name: &ResourceName,
        spec: &Value,
    ) -> ApiResult<Option<velstra_cloud_store::Admission>> {
        use velstra_cloud_model::network::Cidr;

        // Which field carries the pin here — a port's address, a floating IP's,
        // a balancer's VIP. All three are pinnable and all three are counted by
        // `taken`, so all three go through this door.
        let (field, wire) = match name.collection() {
            "ports" => ("address", "spec.address"),
            "floatingips" => ("address", "spec.address"),
            "load-balancers" => ("vip", "spec.vip"),
            _ => return Ok(None),
        };
        let Some(pinned) = spec
            .get(field)
            .and_then(Value::as_str)
            .filter(|a| !a.is_empty())
        else {
            return Ok(None);
        };
        let Ok(wanted) = pinned.parse::<std::net::IpAddr>() else {
            // Not an address at all. `check_port` refuses that for a port with
            // a better sentence; nothing to add here.
            return Ok(None);
        };
        let Some(subnet_name) = spec
            .get("subnet")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            return Ok(None);
        };
        let project = name.parent().map(|p| p.to_string()).unwrap_or_default();
        let Ok(subnet) = self
            .typed::<velstra_cloud_model::resources::SubnetSpec,
                     velstra_cloud_model::resources::SubnetStatus>(
                &ResourceName::parse(subnet_name).map_err(ApiError::from)?,
            )
            .await
        else {
            return Ok(None);
        };

        if let Ok(range) = Cidr::parse(&subnet.spec.cidr)
            && !range.contains(wanted)
        {
            return Err(ApiError::invalid(format!(
                "{pinned} is not inside {}, which is what {subnet_name} holds. An address from \
                 another range is one nothing on this segment can reach and nothing here can \
                 route to.",
                subnet.spec.cidr
            ))
            .at(wire));
        }

        // The range's watermark, read before anything is counted against it,
        // and handed back for the write to commit against. The address
        // allocators commit against the same one, so a pin and an allocation
        // that both find this address free cannot both be written.
        let range = velstra_cloud_store::Admission::ipam(
            self.inner.store.as_ref(),
            &self.inner.placement.cell,
            subnet_name,
        )
        .await?;
        let ports: Vec<velstra_cloud_model::resources::Port> =
            self.typed_list(&project, "ports").await?;
        let floating: Vec<velstra_cloud_model::resources::FloatingIp> =
            self.typed_list(&project, "floatingips").await?;
        let balancers: Vec<velstra_cloud_model::loadbalancer::LoadBalancer> =
            self.typed_list(&project, "load-balancers").await?;
        // Its own address is not a clash: a client reading an object and
        // writing part of it back carries the address it already holds.
        let mine = name.to_string();
        let holder = ports
            .iter()
            .find(|p| {
                p.meta.name.to_string() != mine
                    && p.spec.subnet == subnet_name
                    && p.spec.address.as_deref().and_then(|a| a.parse().ok()) == Some(wanted)
            })
            .map(|p| p.meta.name.to_string())
            .or_else(|| {
                floating
                    .iter()
                    .find(|f| {
                        f.meta.name.to_string() != mine
                            && f.spec.subnet == subnet_name
                            && f.spec.address.as_deref().and_then(|a| a.parse().ok())
                                == Some(wanted)
                    })
                    .map(|f| f.meta.name.to_string())
            })
            .or_else(|| {
                balancers
                    .iter()
                    .find(|l| {
                        l.meta.name.to_string() != mine
                            && l.spec.subnet == subnet_name
                            && l.spec.vip.as_deref().and_then(|a| a.parse().ok()) == Some(wanted)
                    })
                    .map(|l| l.meta.name.to_string())
            });
        if let Some(holder) = holder {
            return Err(ApiError::new(
                Code::FailedPrecondition,
                format!(
                    "{pinned} is already {holder}'s. One address belongs to one thing on a \
                     segment — two would answer for each other's traffic, and neither reliably."
                ),
            )
            .at(wire));
        }
        // The gateway and whatever the subnet reserved. Counted by `taken`
        // alongside the three lists above, so the same question answers both.
        let held = velstra_cloud_model::ipam::taken(&subnet, &ports, &floating, &balancers);
        if held.contains(&wanted) && subnet.spec.gateway.parse::<std::net::IpAddr>() == Ok(wanted) {
            return Err(ApiError::new(
                Code::FailedPrecondition,
                format!(
                    "{pinned} is {subnet_name}'s own gateway. A guest holding it is a guest \
                     answering for the way off the segment, which takes the segment down."
                ),
            )
            .at(wire));
        }
        if held.contains(&wanted) && subnet.spec.reserved.iter().any(|r| r == pinned) {
            return Err(ApiError::new(
                Code::FailedPrecondition,
                format!("{pinned} is one of {subnet_name}'s reserved addresses."),
            )
            .at(wire));
        }
        Ok(Some(range))
    }

    async fn refuse_a_port_two_guests_would_share(
        &self,
        name: &ResourceName,
        spec: &Value,
    ) -> ApiResult<()> {
        let wanted: Vec<String> = spec
            .get("ports")
            .and_then(Value::as_array)
            .map(|ports| {
                ports
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        if wanted.is_empty() {
            return Ok(());
        }
        let mine = name.to_string();
        let instances: Vec<Instance> = self.typed_list("", "instances").await?;
        for other in instances {
            let theirs = other.meta.name.to_string();
            // Its own ports are not a clash, and neither are those of an
            // instance on its way out: a port is released when the guest
            // holding it is gone, and refusing until then would make replacing
            // a machine a two-step wait.
            if theirs == mine || other.meta.is_deleting() {
                continue;
            }
            for port in &wanted {
                if other.spec.ports.iter().any(|held| held == port) {
                    return Err(ApiError::new(
                        Code::FailedPrecondition,
                        format!(
                            "{port} is already {theirs}'s. A port is one guest's NIC — two \
                             guests holding it would share a MAC on one wire, and this node \
                             would answer DHCP for neither, so both would come up with no \
                             address at all. Give this guest its own port."
                        ),
                    )
                    .at("spec.ports"));
                }
            }
        }
        Ok(())
    }

    async fn authorize_references(
        &self,
        who: &Identity,
        kind: &str,
        spec: &Value,
        home: Option<&str>,
    ) -> ApiResult<()> {
        for text in crate::refs::names_to_authorize(kind, spec) {
            // Anything unparseable was already refused by `refs::check`, which
            // says which field it was; re-refusing it here in worse words helps
            // nobody.
            let Ok(name) = ResourceName::parse(&text) else {
                continue;
            };
            if governing_project(&name).as_deref() == home {
                continue;
            }
            if let Err(refused) = self.authorize(who, Verb::Read, &name).await {
                // An image its owner shared. Sharing is a *read* grant, and it
                // is decided from the object's own `shared_with` — so it lives
                // in `may_read`, which has the document, and not in `judge`,
                // which does not. This path asked `judge` and nothing else, so
                // a shared image could be read and never booted: the grant let
                // a tenant see the bytes on offer and refused every instance
                // that named them.
                //
                // Claimed in `docs/rest-contract.md`, on `ImageSpec` and in
                // `may_read`'s own comment ("read and boot"); tested nowhere,
                // because the test that covers sharing never made an instance.
                //
                // One extra read, on the refusal path only, for images only.
                if name.collection() != "images" {
                    return Err(refused);
                }
                let Some(document) = self.collection("images")?.get(&name.to_string()).await?
                else {
                    return Err(refused);
                };
                if !self.may_read(who, &name, &document).await? {
                    return Err(refused);
                }
            }
        }
        Ok(())
    }

    /// Every binding that governs something whose parent is `parent`.
    ///
    /// The walk upward, and the whole of what a folder does. Bounded by
    /// [`velstra_cloud_model::hierarchy::MAX_DEPTH`] and by having seen a name
    /// before, because this is a *permission check*: it has to answer with
    /// whatever the store holds rather than be the place a bad store is found.
    ///
    /// One read per folder in the chain, which is one or two in every cell
    /// anybody has drawn, and none at all for a project at the top — the
    /// ordinary case costs exactly what it cost before folders existed.
    async fn bindings_above(
        &self,
        parent: &str,
    ) -> ApiResult<Vec<velstra_cloud_model::authz::Binding>> {
        use velstra_cloud_model::hierarchy::{FOLDER_PREFIX, MAX_DEPTH, folder_above};

        let mut out = Vec::new();
        let mut seen: Vec<String> = Vec::new();
        let mut here = folder_above(parent).map(str::to_string);
        while let Some(name) = here {
            if seen.contains(&name) || seen.len() >= MAX_DEPTH {
                break;
            }
            seen.push(name.clone());
            let Some(folder) = self.typed_folder_checked(&name).await? else {
                // A folder that is not there grants nothing and ends the walk.
                // A project whose folder was deleted is a project whose own
                // bindings still govern it: an outage caused by housekeeping
                // above somebody is the wrong answer.
                break;
            };
            out.extend(folder.spec.bindings);
            here = folder_above(&folder.spec.parent).map(str::to_string);
        }
        let _ = FOLDER_PREFIX;
        Ok(out)
    }

    /// A folder's own bindings, plus those of every folder above it.
    async fn bindings_from(
        &self,
        folder: &str,
    ) -> ApiResult<Vec<velstra_cloud_model::authz::Binding>> {
        let mut out = Vec::new();
        if let Some(here) = self.typed_folder_checked(folder).await? {
            out.extend(here.spec.bindings);
            out.extend(self.bindings_above(&here.spec.parent).await?);
        }
        Ok(out)
    }

    /// The roles these bindings actually name, read once.
    ///
    /// Only the ones named: a cell with forty roles and a project that uses one
    /// reads one object, not forty. Nothing at all for the ordinary case, where
    /// every binding carries a rung — which is the case this must not make
    /// slower, because it is every request.
    async fn defined_roles(
        &self,
        bindings: &[velstra_cloud_model::authz::Binding],
    ) -> ApiResult<Vec<velstra_cloud_model::authz::CustomRole>> {
        use velstra_cloud_model::authz::Role;

        let mut wanted: Vec<&str> = bindings
            .iter()
            .filter_map(|b| match &b.role {
                Role::Custom(name) => Some(name.as_str()),
                _ => None,
            })
            .collect();
        wanted.sort();
        wanted.dedup();
        let collection = self.collection("roles")?;
        let mut out = Vec::new();
        for name in wanted {
            let Some(document) = collection.get(name).await? else {
                continue;
            };
            let object =
                serde_json::from_value::<velstra_cloud_model::hierarchy::RoleObject>(document)?;
            out.push(velstra_cloud_model::authz::CustomRole {
                name: name.to_string(),
                grants: object.spec.grants,
            });
        }
        Ok(out)
    }

    async fn typed_folder_checked(
        &self,
        name: &str,
    ) -> ApiResult<Option<velstra_cloud_model::hierarchy::Folder>> {
        let collection = self.collection("folders")?;
        match collection.get(name).await? {
            Some(document) => Ok(Some(serde_json::from_value(document)?)),
            None => Ok(None),
        }
    }

    async fn typed_project(&self, name: &str) -> ApiResult<Option<Project>> {
        let collection = self.collection("projects")?;
        match collection.get(name).await? {
            Some(document) => Ok(Some(serde_json::from_value(document)?)),
            None => Ok(None),
        }
    }

    /// Start serving agents — nodes and pools — from one watch per collection
    /// instead of one per agent.
    ///
    /// Called by the server process, not by a test or a one-shot tool: it spawns
    /// a task per agent-facing collection that holds a copy of it in memory for as
    /// long as the process lives. What it buys is the difference between an etcd
    /// cluster with one watcher per collection and one with a thousand.
    pub fn serve_agents(&self) {
        let mut served = self.inner.served.write().unwrap();
        for (kind, collection) in &self.inner.collections {
            if velstra_cloud_model::assignment::is_assigned_collection(kind)
                || velstra_cloud_model::assignment::is_pooled_collection(kind)
            {
                served.insert(kind, Served::start(collection.clone()));
            }
        }
    }

    /// The cache for a collection, if a filtered caller may be served from one.
    ///
    /// An unfiltered read is never served from here — see the field's own note.
    fn served(&self, kind: &str, filter: &Filter) -> Option<Served> {
        filter.assignee.as_ref()?;
        self.inner.served.read().unwrap().get(kind).cloned()
    }

    /// Who is in each security group, from the ports of the whole cell — from
    /// memory where this process keeps them, because every node asks.
    ///
    /// And once per revision rather than once per node: it is the same answer
    /// for all of them, worked out from every port there is.
    async fn membership(&self) -> ApiResult<Arc<Membership>> {
        let served = self.inner.served.read().unwrap().get("ports").cloned();
        let Some(ports) = served else {
            let page = self.collection("ports")?.list_accounted().await?;
            return Ok(Arc::new(Membership::of(&page.documents, &page.unreadable)));
        };
        let view = ports.all().await?;
        if let Some((at, known)) = &*self.inner.membership.lock().unwrap()
            && *at == view.revision
        {
            return Ok(known.clone());
        }
        let now = Arc::new(Membership::of(
            view.objects.iter().map(AsRef::as_ref),
            &view.unreadable,
        ));
        *self.inner.membership.lock().unwrap() = Some((view.revision, now.clone()));
        Ok(now)
    }

    pub async fn list(&self, parent: &str, kind: &str) -> ApiResult<Listing> {
        self.list_filtered(parent, kind, &Filter::none()).await
    }

    /// A list as a caller may see it.
    ///
    /// **Filtered, not refused**, and the difference matters: a caller asking
    /// for their projects has no permission on the collection as a whole, and
    /// answering `403` would mean nobody could ever find the projects they do
    /// have. So a listing under no parent — or under a parent they may not
    /// read — comes back containing exactly the objects they may read, which
    /// for most callers is a short list and for none of them is an oracle.
    ///
    /// A list *under* a parent they may read is authorised once, on the parent,
    /// and then served whole: everything under a project is that project's.
    pub async fn list_for(
        &self,
        parent: &str,
        kind: &str,
        filter: &Filter,
        who: &Identity,
    ) -> ApiResult<Listing> {
        self.list_page_for(parent, kind, filter, &Paging::unpaged(), who)
            .await
    }

    /// [`Self::list_for`], a page at a time.
    ///
    /// The per-object permission check runs **inside** the page loop, and that
    /// is a fix rather than a refactor. It used to run over a finished listing,
    /// which meant every derived field of every object in the cell was computed
    /// and then thrown away for the ones the caller could not see — the whole
    /// cost of a cell-wide read to answer a tenant who owns three machines. It
    /// also meant a paged answer would come back short, or empty, while claiming
    /// to be a full page, because the trimming happened after the page was cut.
    pub async fn list_page_for(
        &self,
        parent: &str,
        kind: &str,
        filter: &Filter,
        paging: &Paging,
        who: &Identity,
    ) -> ApiResult<Listing> {
        if kind == velstra_cloud_model::resources::FAMILIES {
            return self.list_families(parent, who).await;
        }
        if !parent.is_empty() {
            let name = ResourceName::parse(parent).map_err(ApiError::from)?;
            places::can_be_under(parent, kind)?;
            self.authorize_for(who, Verb::Read, &name, kind).await?;
            // Raw for a machine here too — a project-scoped list is the same
            // pass an agent builds its view from. See `Gate::Machine`.
            let gate = if crate::sessions::agent_node(who).is_some() {
                Gate::Machine
            } else {
                Gate::Everything
            };
            let mut listing = self.list_gated(parent, kind, filter, paging, &gate).await?;
            // The third door, after the read and the watch. A project list is
            // authorised at the parent and served whole — and it was serving
            // the machine names the other two doors had already stopped, which
            // is where the tenant's board actually got them from.
            for item in &mut listing.items {
                self.redact_for(who, kind, item);
            }
            return Ok(listing);
        }
        // No parent: a cell-wide collection. An operator sees it whole;
        // everybody else sees the objects they may read, one decision each.
        //
        // Except where no object will ever pass, in which case filtering states
        // an untruth: a customer asking for `/nodes` was answered "zero
        // machines" by a cell that has one. "You may not look" and "there is
        // nothing there" lead to different next steps, and only one of them is
        // true.
        // A node agent is not a customer, and the refusal below says something
        // false to it: "there may be plenty, and they are not yours" — some of
        // them are. A machine in the machine room reads the machine room, gated
        // per object like anybody else.
        //
        // Found on a live cell, in the node agent's own log, four times a second
        // for as long as the service ran: the agent looks itself up in `/nodes`,
        // and this refusal cut it off from its own object. The refusal was
        // written for the customer's seat and applied to every seat that is not
        // an operator's, which is one seat too many.
        let a_machine = crate::sessions::agent_node(who).is_some();
        let its_own_pass = a_machine && velstra_cloud_model::authz::a_node_reads_the_cells(kind);
        if !self.is_operator(who)
            && !its_own_pass
            && velstra_cloud_model::authz::belongs_to_the_cell(kind)
        {
            return Err(ApiError::new(
                Code::PermissionDenied,
                format!(
                    "{kind} are the cell's own, and reading them is a cell operator's. \
                     This is not an empty list: there may be plenty, and they are not yours."
                ),
            ));
        }
        let gate = if a_machine {
            Gate::Machine
        } else if self.is_operator(who) {
            Gate::Everything
        } else {
            Gate::Readable(who.clone())
        };
        self.list_gated(parent, kind, filter, paging, &gate).await
    }

    /// The catalogue, one entry per family rather than one per set of bytes.
    ///
    /// Derived and read-only: nothing stores a family. It exists because
    /// `families/debian-13` is the reference somebody is *supposed* to write —
    /// "the newest Debian 13", the one handle that stays right when the bytes
    /// change — and until now the only way to learn that the handle existed was
    /// to guess it and read the refusal, which helpfully lists them. A picker
    /// cannot offer what nothing can enumerate, so the console showed people
    /// `images/debian-13-d2af37c5` and let them pin themselves to one build.
    ///
    /// Scoped like resolution is, and for the same reason: a project's own
    /// `debian-13` shadows the cell's, so the caller is shown the entry they
    /// would actually get, not both.
    async fn list_families(&self, parent: &str, who: &Identity) -> ApiResult<Listing> {
        if !parent.is_empty() {
            let name = ResourceName::parse(parent).map_err(ApiError::from)?;
            self.authorize(who, Verb::Read, &name).await?;
        }
        let mut images: Vec<velstra_cloud_model::resources::Image> = Vec::new();
        if !parent.is_empty() {
            images.extend(self.typed_list(parent, "images").await?);
        }
        // The cell's catalogue is everybody's — that is what publishing one
        // means — so it is read whole rather than gated per object.
        images.extend(self.typed_list("", "images").await?);

        let mut names: Vec<String> = images
            .iter()
            .filter(|i| !i.spec.family.is_empty() && i.meta.deleted_at.is_none())
            .map(|i| i.spec.family.clone())
            .collect();
        names.sort();
        names.dedup();

        let mut items = Vec::new();
        for family in names {
            // Whichever one a create would resolve to, by the same precedence.
            let mine: Vec<_> = if parent.is_empty() {
                Vec::new()
            } else {
                images
                    .iter()
                    .filter(|i| i.meta.name.to_string().starts_with(&format!("{parent}/")))
                    .collect()
            };
            let chosen =
                velstra_cloud_model::resources::newest_of_family(mine, &family).or_else(|| {
                    let theirs: Vec<_> = images
                        .iter()
                        .filter(|i| !i.meta.name.to_string().starts_with("projects/"))
                        .collect();
                    velstra_cloud_model::resources::newest_of_family(theirs, &family)
                });
            let Some(image) = chosen else { continue };
            let private = image.meta.name.to_string().starts_with("projects/");
            items.push(serde_json::json!({
                "meta": {
                    "name": format!("{}/{family}", velstra_cloud_model::resources::FAMILIES),
                    "createdAt": image.meta.created_at,
                },
                "spec": {
                    "family": family,
                    "version": image.spec.version,
                    "image": image.meta.name.to_string(),
                    "sizeBytes": image.spec.size_bytes,
                    // What "public" means here is placement, which is the only
                    // thing that has ever decided it: an image under the cell is
                    // the catalogue's and everybody may boot it; one under a
                    // project is that project's alone. Said out loud because the
                    // rule was invisible, and an operator publishing a template
                    // had no way to check which of the two they had made.
                    "public": !private,
                },
                "status": { "conditions": [] },
            }));
        }
        // The revision the underlying images were read at: a family is a view
        // of them, so a watcher resuming from here resumes from the right place.
        let at = self
            .list_filtered("", "images", &Filter::none())
            .await?
            .revision;
        Ok(Listing {
            items,
            revision: at,
            unreadable: Vec::new(),
            next_page_token: None,
        })
    }

    /// The same, for a caller that must not be handed the whole cell.
    pub async fn list_filtered(
        &self,
        parent: &str,
        kind: &str,
        filter: &Filter,
    ) -> ApiResult<Listing> {
        self.list_page(parent, kind, filter, &Paging::unpaged())
            .await
    }

    /// A filtered list, a page at a time.
    ///
    /// **The page size is a promise about the answer, not about the read**, and
    /// that is the whole subtlety here. The store hands back objects in key
    /// order; the parent scope and the filter then reject some of them. Ask for
    /// twenty instances on a node holding three, and a single store page of
    /// twenty yields three — so this keeps reading until it has a full page or
    /// the collection runs out. A page size that quietly meant "up to twenty,
    /// often far fewer" would make every caller write the same retry loop, and
    /// most of them would write it wrong: the natural mistake is to stop on a
    /// short page, which stops the walk in the middle.
    ///
    /// The cost stays bounded because the rejects are cheap — `under` and
    /// `admits` read two fields — while the expensive part, `answer`, runs only
    /// on objects that survived. That ordering is load-bearing and predates
    /// paging; paging only made it matter more.
    pub async fn list_page(
        &self,
        parent: &str,
        kind: &str,
        filter: &Filter,
        paging: &Paging,
    ) -> ApiResult<Listing> {
        self.list_gated(parent, kind, filter, paging, &Gate::Everything)
            .await
    }

    /// The audit, over a time range, read as one key range per kind.
    ///
    /// The shape [`Self::readings_between`] uses, for the same reason and on
    /// the same evidence: an id that carries the moment is an index, and
    /// walking past every record written before the range to find the ones
    /// inside it is a scan of the whole log per question.
    ///
    /// Four ranges rather than one, because the kind sorts before the minute —
    /// `changed-…`, then `refused-…`, then `signin-…`, then `signout-…`, each
    /// with its own minutes ascending inside it. Walked in that order, so what
    /// comes back is in the same order the ordinary listing would have given.
    ///
    /// The page token it hands back is an ordinary one: it names a key, a key
    /// names its kind, and a caller resuming with it lands back here only if
    /// they still ask for a range — which they will, because the console does.
    async fn audit_between(
        &self,
        parent: &str,
        kind: &str,
        filter: &Filter,
        paging: &Paging,
        gate: &Gate,
    ) -> ApiResult<Listing> {
        use velstra_cloud_model::audit::{KINDS, seek_from};

        let since = filter.since.unwrap_or(Timestamp(0));
        let collection = self.collection(kind)?;
        let unpaged = !paging.is_paged();
        let want = paging.resolved_size();
        let mut items = Vec::new();
        let mut scratch = Scratch::default();
        // Read before the first page, like the ordinary walk: it is the
        // revision this answer is a picture of, and a watch started from it
        // misses nothing that happened after. A resumed page keeps the
        // revision the walk started at, so the pages are one picture and not
        // several.
        let revision = match &paging.token {
            Some(token) => Revision(token.revision),
            None => collection.revision().await?,
        };
        let resume = paging.token.as_ref().map(|t| t.after.clone());
        let mut more = false;
        let mut last: Option<String> = None;

        'kinds: for prefix in KINDS {
            // The later of the two bounds: where this kind's range begins, and
            // where the last page stopped. A cursor already past this kind
            // lands on the next kind's first key, and the walk below sees that
            // and moves on — three short reads at worst, rather than the scan
            // through every old record of every later kind that a plain
            // resume-from-cursor would have done.
            let start = format!("audit/{}", seek_from(prefix, since));
            let mut after = Some(match &resume {
                Some(cursor) if *cursor > start => cursor.clone(),
                _ => start,
            });
            loop {
                let page = collection
                    .list_page(after.as_deref(), READINGS_PER_PAGE)
                    .await?;
                let Some(end) = page.last else {
                    break;
                };
                for mut document in page.documents {
                    let Some(name) = name_of(&document) else {
                        continue;
                    };
                    // Past this kind's range: the next kind's keys sort after
                    // it, and they are walked by the next turn of the outer
                    // loop rather than by reading through them here.
                    if !name.starts_with(&format!("audit/{prefix}-")) {
                        continue 'kinds;
                    }
                    if !under(&document, parent) {
                        continue;
                    }
                    if !filter.admits(kind, &document)
                        || !filter.labels_admit(&document)
                        || !filter.target_admits(&document)
                        || !filter.time_admits(&document)
                    {
                        continue;
                    }
                    if let Gate::Readable(who) = gate {
                        let Ok(parsed) = ResourceName::parse(&name) else {
                            continue;
                        };
                        if !self.may_read(who, &parsed, &document).await? {
                            continue;
                        }
                    }
                    if !matches!(gate, Gate::Machine) {
                        self.answer(&mut document, &mut scratch).await?;
                    }
                    if let Gate::Readable(who) = gate {
                        self.redact_for(who, kind, &mut document);
                    }
                    last = Some(name);
                    items.push(document);
                    if !unpaged && items.len() > want {
                        // One past the page: there is more, and the cursor is
                        // the last item actually delivered.
                        items.truncate(want);
                        more = true;
                        last = items.last().and_then(name_of);
                        break 'kinds;
                    }
                }
                if !page.more {
                    break;
                }
                after = Some(end);
            }
        }
        let next_page_token = more
            .then(|| {
                last.as_ref().map(|after| {
                    PageToken {
                        kind: kind.to_string(),
                        parent: parent.to_string(),
                        after: after.clone(),
                        revision: revision.0,
                    }
                    .encode()
                })
            })
            .flatten();
        Ok(Listing {
            items,
            revision,
            unreadable: Vec::new(),
            next_page_token,
        })
    }

    async fn list_gated(
        &self,
        parent: &str,
        kind: &str,
        filter: &Filter,
        paging: &Paging,
        gate: &Gate,
    ) -> ApiResult<Listing> {
        if let Some(token) = &paging.token {
            token.check(kind, parent)?;
        }
        // The audit, asked for by time, is read as a key range rather than
        // scanned. An audit id is `{kind}-{minute}-{hash}`, so the store holds
        // the log sorted by kind and then by minute — and "the refusals of the
        // last hour" is the tail of every kind's range. Scanning from the
        // front finds nothing for as long as the cell is old: on a cell with
        // two hundred thousand records that is the difference between an
        // answer and a timeout, which is the difference between a filter
        // somebody uses and one they read about.
        //
        // Page two as well as page one. The token carries a key, and the key
        // names the kind and minute it stopped at — so a resumed walk starts
        // from the later of that key and each kind's own range, and never
        // reads through the kinds it has already passed.
        if kind == "audit" && filter.since.is_some() {
            return self.audit_between(parent, kind, filter, paging, gate).await;
        }
        let collection = self.collection(kind)?;
        let unpaged = !paging.is_paged();
        let want = paging.resolved_size();

        let mut items = Vec::new();
        let mut unreadable = Vec::new();
        // One scratch for the whole listing, not one per item: that is the whole
        // difference between a list that costs the cell once and one that costs
        // it once per object.
        let mut scratch = Scratch::default();
        let membership = if matches!(gate, Gate::Machine) && kind == membership::GROUPS {
            Some(self.membership().await?)
        } else {
            None
        };
        let mut after: Option<String> = paging.token.as_ref().map(|t| t.after.clone());
        let mut revision = None;
        let mut more;

        loop {
            let (page, at) = match self.served(kind, filter) {
                // From memory, and no read of the store at all. This is the line
                // that decides how many nodes a cell can hold.
                Some(cache) => {
                    let view = cache.all().await?;
                    let (held, at) = (view.objects, view.revision);
                    // All of them with the first page, and not again.
                    let unreadable = if after.is_none() {
                        view.unreadable
                    } else {
                        Vec::new()
                    };
                    // The cache holds a whole collection, so its page is a slice —
                    // and only the slice is copied out. It used to clone every
                    // held document and then keep a page of them, which on a
                    // cell with 234,592 audit records is a copy of the whole log
                    // for a page of twenty. The cache is sorted by name, so the
                    // page is the first `want` past the cursor, and one more to
                    // know if there is another.
                    let past = |d: &Value| match &after {
                        Some(after) => name_of(d).is_some_and(|n| n.as_str() > after.as_str()),
                        None => true,
                    };
                    let mut documents: Vec<Value> = if unpaged {
                        held.iter()
                            .filter(|d| past(d))
                            .map(|d| (**d).clone())
                            .collect()
                    } else {
                        held.iter()
                            .filter(|d| past(d))
                            .take(want + 1)
                            .map(|d| (**d).clone())
                            .collect()
                    };
                    let has_more = !unpaged && documents.len() > want;
                    if !unpaged {
                        documents.truncate(want);
                    }
                    let last = documents.last().and_then(name_of);
                    let page = DocumentPage {
                        documents,
                        unreadable,
                        last,
                        more: has_more,
                    };
                    (page, at)
                }
                None if unpaged => (
                    collection.list_accounted().await?,
                    collection.revision().await?,
                ),
                None => {
                    let at = collection.revision().await?;
                    (collection.list_page(after.as_deref(), want).await?, at)
                }
            };
            // The revision of the first page of this walk, and of no other — a
            // resumed walk reports the one its token carries.
            revision.get_or_insert(
                paging
                    .token
                    .as_ref()
                    .map(|t| Revision(t.revision))
                    .unwrap_or(at),
            );
            more = page.more;
            let last = page.last;
            if !matches!(gate, Gate::Readable(_)) {
                unreadable.extend(
                    page.unreadable
                        .into_iter()
                        .filter(|u| parent.is_empty() || u.is_under(parent))
                        .filter(|u| filter.may_admit(kind, u)),
                );
            }
            for mut document in page.documents {
                if !under(&document, parent) {
                    continue;
                }
                // Before the computed fields, not after: those are the expensive
                // part, and paying for them on an object nobody asked for is the
                // cost this exists to avoid.
                if !filter.admits(kind, &document) {
                    continue;
                }
                // Labels next, and before the computed fields for the same
                // reason: an object nobody asked for should cost nothing.
                if !filter.labels_admit(&document) {
                    continue;
                }
                // "What has happened to this guest": a record about something
                // else costs nothing beyond this line.
                if !filter.target_admits(&document) {
                    continue;
                }
                // And the range, for the same reason and at the same price:
                // one integer comparison against a field that is already
                // parsed.
                if !filter.time_admits(&document) {
                    continue;
                }
                // Before `answer`, for the same reason `admits` is: the derived
                // fields are the expensive part, and an object the caller may
                // not see is an object nobody should pay for.
                if let Gate::Readable(who) = gate {
                    let Some(name) = name_of(&document).and_then(|n| ResourceName::parse(&n).ok())
                    else {
                        continue;
                    };
                    // `judge`, not `authorize`: filtering a list is not
                    // refusing a request, which is what this function's own
                    // doc says two screens up — and `authorize` records a
                    // refusal in the audit. One tenant listing a cell of four
                    // hundred guests would have written four hundred audit
                    // records, one per object they were never asking for by
                    // name. The audit is for somebody who reached for a thing
                    // and was told no.
                    if !self.may_read(who, &name, &document).await? {
                        continue;
                    }
                }
                if !matches!(gate, Gate::Machine) {
                    self.answer(&mut document, &mut scratch).await?;
                } else if let Some(membership) = &membership {
                    match membership.tell(document) {
                        Ok(told) => document = told,
                        Err(name) => {
                            unreadable.push(Unread::named(name));
                            continue;
                        }
                    }
                }
                // The same trimming a single read gets. A list gated on the
                // reader is a tenant's list, and their board is where the
                // machine names were actually on screen.
                if let Gate::Readable(who) = gate {
                    self.redact_for(who, kind, &mut document);
                }
                items.push(document);
            }

            if unpaged || items.len() >= want || !more {
                after = last.or(after);
                break;
            }
            // A short page after filtering: read on rather than hand back a page
            // the caller would mistake for the end.
            let Some(last) = last else { break };
            after = Some(last);
        }

        // More was read than asked for only if the loop was told to stop early;
        // trim so the page size is honoured exactly and the token points at what
        // was actually delivered.
        if !unpaged && items.len() > want {
            items.truncate(want);
            more = true;
            after = items.last().and_then(name_of);
        }

        let next_page_token = (!unpaged && more)
            .then(|| {
                after.as_ref().map(|after| {
                    PageToken {
                        kind: kind.to_string(),
                        parent: parent.to_string(),
                        after: after.clone(),
                        revision: revision.unwrap_or(Revision(0)).0,
                    }
                    .encode()
                })
            })
            .flatten();

        Ok(Listing {
            items,
            revision: revision.unwrap_or(Revision(0)),
            unreadable,
            next_page_token,
        })
    }

    // ---- writes -----------------------------------------------------------

    /// Create, and mint the operation that describes the wait.
    ///
    /// `body` is a model-shaped document: `spec`, optionally `meta.labels`, and
    /// an `id`. It may not carry `status` — that half belongs to the agent that
    /// will own the object, and a client that sets it is describing a world it
    /// has not observed.
    /// A create the caller may safely retry.
    ///
    /// Without a key this is [`Api::create`] and nothing more. With one, the
    /// second attempt of the same create is answered with the first attempt's
    /// answer instead of making a second object — see
    /// [`velstra_cloud_model::idempotency`] for why the generated name makes
    /// that necessary.
    ///
    /// The bool is whether this was a replay, so the caller can say so on the
    /// wire. A client that cannot tell a replay from a fresh create still
    /// behaves correctly; one that can, can log it.
    pub async fn create_with_key(
        &self,
        parent: &str,
        kind: &str,
        body: &Value,
        who: &Identity,
        key: Option<&str>,
    ) -> ApiResult<(Created, bool)> {
        use velstra_cloud_model::idempotency::{
            IDEMPOTENCY_KIND, Replay, check_key, fingerprint, record_id,
        };

        let Some(raw) = key else {
            return Ok((self.create(parent, kind, body, who).await?, false));
        };
        let key = check_key(raw).map_err(|why| ApiError::invalid(why).at(IDEMPOTENCY_HEADER))?;
        // Registering a machine hands back a credential that is shown once and
        // stored only as a digest. A replay could not return it — the API no
        // longer has it — so the honest answer is to refuse the key rather than
        // to answer a retry with a record that silently lacks the one field the
        // caller needed.
        if matches!(kind, "nodes" | "pools") {
            return Err(ApiError::invalid(format!(
                "registering a {} hands back a credential that is shown once, so the create                  cannot be replayed; retry it without an idempotency key and delete the object                  if it turns out the first attempt landed",
                if kind == "nodes" { "node" } else { "pool" }
            ))
            .at(IDEMPOTENCY_HEADER));
        }

        let store_key = velstra_cloud_store::key_for(
            &self.inner.placement.cell,
            IDEMPOTENCY_KIND,
            &record_id(&who.subject, parent, kind, key),
        );
        let asked = fingerprint(body);
        let now = Timestamp::now();

        let held = self
            .inner
            .store
            .get(&store_key)
            .await
            .map_err(ApiError::from)?;
        // Expired, or a claim nobody came back for. Both are treated as
        // absent, and the claim written below takes the record over against
        // the revision it was read at — so two callers racing to take over one
        // dead claim still make one object between them.
        //
        // A claim that dies *after* the object was made but before the answer
        // was written is the one case a takeover can duplicate. It cannot
        // silently: the create names its own object, and a second create under
        // the same name is refused as already existing. The alternative — the
        // claim believed for a day — is a key its owner can never spend and an
        // object they can never make, which is worse in every case rather than
        // one.
        let fresh = held.as_ref().and_then(|entry| {
            serde_json::from_slice::<Replay>(&entry.value)
                .ok()
                .filter(|r| !r.expired(now) && !r.abandoned(now))
        });
        // What an attempt that was cut off may have made under this key.
        let left = held
            .as_ref()
            .and_then(|entry| serde_json::from_slice::<Replay>(&entry.value).ok())
            .filter(|r| r.abandoned(now) && !r.expired(now) && r.fingerprint == asked)
            .map(|r| r.target)
            .filter(|target| !target.is_empty());
        if let Some(record) = fresh {
            if record.fingerprint != asked {
                return Err(ApiError::new(
                    Code::AlreadyExists,
                    "this idempotency key was already used for a different request. A key                      stands for one create; use a fresh one, or send the request that key was                      first used for.",
                )
                .at(IDEMPOTENCY_HEADER));
            }
            let Some(operation) = record.operation else {
                // Somebody else is inside the create right now. Aborted rather
                // than AlreadyExists: nothing exists yet, and the right thing
                // for the client to do is come back.
                return Err(ApiError::new(
                    Code::Aborted,
                    "a create with this idempotency key is still in flight; retry in a moment                      and you will be given its answer",
                )
                .at(IDEMPOTENCY_HEADER));
            };
            return Ok((
                Created {
                    operation,
                    target: record.target,
                    node_token: None,
                    pool_token: None,
                    join_token: None,
                },
                true,
            ));
        }

        // The claim, before the work: two attempts arriving together must not
        // both do it. Written against exactly what was read, so the loser of
        // the race is told to come back rather than making a second object.
        let cut_off = left.is_some();
        if let Some(target) = &left {
            self.may_finish(target, parent, kind, who).await?;
        }
        let target = match left {
            Some(target) => target,
            None => half_done::own_name(kind, body, &self.name_for(parent, kind, body)?),
        };
        let claim = Replay {
            at: now,
            fingerprint: asked,
            operation: None,
            target,
        };
        let expect = match &held {
            Some(entry) => Expect::Revision(entry.revision),
            None => Expect::Absent,
        };
        let claimed = serde_json::to_vec(&claim).expect("a replay record always serialises");
        if self
            .inner
            .store
            .put(&store_key, claimed, expect)
            .await
            .is_err()
        {
            return Err(ApiError::new(
                Code::Aborted,
                "a create with this idempotency key is still in flight; retry in a moment                  and you will be given its answer",
            )
            .at(IDEMPOTENCY_HEADER));
        }

        if cut_off && let Some(created) = self.finish(&claim, who).await? {
            self.remember(&store_key, &claim, &created).await;
            return Ok((created, true));
        }
        let begun = Begun::named(&claim.target);
        let created = match self.create_from(begun, parent, kind, body, who).await {
            Ok(created) => created,
            Err(e) => {
                self.give_back(&store_key, &claim, &e).await;
                return Err(e);
            }
        };
        self.remember(&store_key, &claim, &created).await;
        Ok((created, false))
    }

    pub async fn create(
        &self,
        parent: &str,
        kind: &str,
        body: &Value,
        who: &Identity,
    ) -> ApiResult<Created> {
        self.create_from(Begun::default(), parent, kind, body, who)
            .await
    }

    async fn create_from(
        &self,
        begun: Begun,
        parent: &str,
        kind: &str,
        body: &Value,
        who: &Identity,
    ) -> ApiResult<Created> {
        // Before the authorisation, deliberately: cutting the work is the whole
        // point of a limiter, and the cost of the other order is that a script
        // in a loop pays for a permission check on every pass. The trade is
        // that somebody who would have been refused anyway is told they are
        // going too fast first — which is true, and which they discover the
        // moment they slow down.
        self.may_write_now(who)?;
        let begun = std::sync::Mutex::new(begun);
        self.inner
            .turns
            .judged(|| self.create_once(parent, kind, body, who, &begun))
            .await
    }

    /// Whether `who` may make a thing of this kind there, and the project that
    /// governs it.
    ///
    /// Authorised on the **parent**, because the object does not exist yet and has
    /// no bindings of its own. Creating inside a project is a write to that
    /// project; creating without one is a write to the cell.
    async fn may_create(
        &self,
        parent: &str,
        kind: &str,
        who: &Identity,
    ) -> ApiResult<Option<String>> {
        places::has_a_place_under(parent, kind)?;
        if parent.is_empty() {
            if !self.is_operator(who) {
                return Err(ApiError::forbidden(
                    "creating a project, a node or a pool is a change to the cell; only a cell \
                     operator may make one",
                ));
            }
            return Ok(None);
        }
        let name = ResourceName::parse(parent).map_err(ApiError::from)?;
        self.authorize(who, Verb::Write, &name).await?;
        // Moving a guest between machines is running the *cell*, not the
        // project: the object names two hosts, and its whole point is which
        // hardware runs what. A tenant has no hosts to choose between and no way
        // to see them — a migration they created would be an ask about machines
        // they cannot name. Refused here even though the object lives under the
        // project, because that is where the record of the move belongs, not
        // where the decision does.
        if kind == "migrations" && !self.is_operator(who) {
            return Err(ApiError::forbidden(
                "moving a guest between machines is a cell operator's decision — a migration \
                 names hosts, and hosts are the cell's. The guest itself is unaffected by who \
                 moves it.",
            ));
        }
        Ok(governing_project(&name))
    }

    /// One attempt at a create, judged against the cell as it is now.
    async fn create_once(
        &self,
        parent: &str,
        kind: &str,
        body: &Value,
        who: &Identity,
        begun: &std::sync::Mutex<Begun>,
    ) -> ApiResult<Created> {
        let mut admission = velstra_cloud_store::Admission::read(
            self.inner.store.as_ref(),
            &self.inner.placement.cell,
        )
        .await?;
        let home = self.may_create(parent, kind, who).await?;
        places::made_by_clients(kind)?;
        let collection = self.collection(kind)?;
        refuse_unwritable(body)?;

        let earlier = begun.lock().expect("never poisoned").clone();
        let name = match earlier.name {
            Some(name) => name,
            None => self.name_for(parent, kind, body)?,
        };
        begun.lock().expect("never poisoned").name = Some(name.clone());
        let mut spec = collection.empty_spec();
        if let Some(patch) = body.get("spec") {
            merge(&mut spec, patch);
        }
        // Before anything reads the spec as its real type — quota counts vCPUs
        // and gibibytes — so that a field of the wrong shape is reported by the
        // one check that knows which field it was.
        collection.check_spec(&spec)?;
        if let Some(sent) = body.get("spec") {
            collection.check_shape(&collection.empty_spec(), sent)?;
            collection.check_known(sent)?;
        }
        self.judge_the_fields_of_a_new_one(kind, &spec, who)?;
        // Before the references are judged, because `families/debian-13` is not
        // a resource anybody could be authorised on — it is a request that the
        // platform pick one. Judged raw, it parsed as a two-segment name of a
        // collection no project governs, and the whole create answered "this is
        // a cell-wide resource; only a cell operator may touch it" — to a
        // customer doing exactly what the catalogue is for. The *resolved*
        // image then goes through the ordinary reference check below, which is
        // the authorisation that means something: may this caller boot that.
        if kind == "instances" {
            self.settle_image_family(parent, &mut spec).await?;
            // Before anything is said about the image that it names.
            crate::refs::check(kind, &spec)?;
            self.authorize_references(who, kind, &spec, home.as_deref())
                .await?;
            self.refuse_a_stranger(&name, &spec).await?;
            // Straight after the family is resolved to a concrete image, and
            // before anything is *made*: `settle_default_network` mints a port
            // for a guest that has none, so a refusal after it left a wire
            // behind for a guest that was never created. A check that has
            // everything it needs belongs at the first point it has it.
            self.refuse_a_retired_image(kind, &spec).await?;
            self.refuse_an_unverified_image(kind, &spec).await?;
            // The named size becomes numbers before anything reads them —
            // quota counts vCPUs, the scheduler reads memory — and the
            // hand-sizing rule runs on the settled spec.
            self.settle_flavor(&mut spec).await?;
            self.refuse_a_hand_sized_guest_without_leave(
                &spec,
                governing_project(&ResourceName::parse(parent).map_err(ApiError::from)?).as_deref(),
                who,
            )
            .await?;
        }
        // Before the shape check, not after: the bare spelling is a *spelling*
        // and not a malformed name, and `refs::check` cannot know that without
        // being taught about this one field. One place decides what a parent is.
        if kind == "folders" || kind == "projects" {
            settle_parent(&mut spec);
        }
        crate::refs::check(kind, &spec)?;
        // Before anything follows one of those references — `settle_volume_source`
        // reads the snapshot, `settle_migration` reads the instance — so that a
        // caller who may not read the thing they named is refused for that
        // reason and learns nothing about whether it is there.
        self.authorize_references(who, kind, &spec, home.as_deref())
            .await?;
        self.refuse_a_stranger(&name, &spec).await?;
        self.require_schedule_source(&name, &spec).await?;
        check_rules(kind, &spec, Document::Whole)?;
        if kind == "bgp-peers" {
            self.refuse_a_bgp_peer_on_non_gateway(&spec).await?;
        }
        // What this project was given, as against what this caller may do. Two
        // different questions, both asked: a project admin may create a network,
        // and only the cell decides whether one of this project's networks may
        // sit on a machine's own wire.
        let allowed_in = home.as_deref();
        if kind == "networks" {
            self.refuse_a_bridge_this_project_was_not_given(&spec, allowed_in, who)
                .await?;
        }
        if kind == "subnets" {
            self.require_subnet_network(&name, &spec).await?;
            self.refuse_a_subnet_that_would_unmirror_a_network(&spec)
                .await?;
        }
        if kind == "instances" {
            self.refuse_a_boot_volume_that_is_not_free(parent, &name, &spec)
                .await?;
            self.refuse_a_device_this_project_was_not_given(&spec, allowed_in, who)
                .await?;
            self.refuse_a_port_two_guests_would_share(&name, &spec)
                .await?;
        }
        if kind == "floatingips" {
            self.refuse_a_public_address_this_project_was_not_given(allowed_in, who)
                .await?;
            self.settle_floating_ip(parent, &mut spec).await?;
        }
        // A pinned address is only honest if the subnet can give it. One door
        // for the three things that may pin one.
        if matches!(kind, "ports" | "floatingips" | "load-balancers")
            && let Some(range) = self
                .refuse_an_address_this_subnet_cannot_give(&name, &spec)
                .await?
        {
            admission = admission.and(range);
        }
        if kind == "volumes" || kind == "backups" {
            let project = if kind == "volumes" {
                name.project()
            } else {
                None
            };
            self.refuse_a_pool_this_cell_does_not_have(project, &spec)
                .await?;
        }
        if kind == "instances" {
            refuse_an_unknown_machine_type(&spec)?;
            self.settle_machine_type(&mut spec).await;
        }
        if kind == "attachments" {
            self.refuse_an_attachment_to_something_that_is_not_there(&spec)
                .await?;
            self.settle_node(&mut spec, None).await?;
            self.refuse_a_second_holder(parent, &spec).await?;
        }
        if kind == "volumes" {
            // Refused here rather than by the pool agent, which is where it
            // used to be discovered: the field is in the model, in the
            // OpenAPI and on both consoles' forms, and every backend answers
            // "there is no KMS for this pool to ask". A tenant who filled it
            // in got a volume that never provisioned and a sentence only
            // visible in an agent's log. Until there is a KMS, the honest
            // place to say no is where the request is made.
            // `encryption_key`, not `encryptionKey`: the wire layer has already
            // turned the body into the model's spelling by the time it gets
            // here, and a check against the camelCase name silently matched
            // nothing.
            if let Some(key) = spec.get("encryption_key").and_then(Value::as_str)
                && !key.trim().is_empty()
            {
                return Err(ApiError::new(
                    Code::FailedPrecondition,
                    "this cell has no key manager, so a volume cannot be encrypted at rest yet. \
                     Leave the key empty; the field is here for when one exists.",
                )
                .at("spec.encryptionKey"));
            }
        }
        if kind == "migrations" {
            self.settle_migration(&mut spec).await?;
        }
        if kind == "snapshots" {
            self.settle_snapshot(&name, &mut spec).await?;
        }
        if kind == "backups" {
            self.settle_backup(&mut spec).await?;
        }
        if kind == "backup-schedules" {
            self.settle_backup_schedule(&mut spec).await?;
        }
        if kind == "captures" {
            self.settle_capture(&mut spec).await?;
        }
        if kind == "networks" {
            admission = admission.and(self.numbers_of_networks().await?);
            self.settle_network(&mut spec).await?;
        }
        if kind == "ports" {
            self.refuse_a_mac_that_is_not_free(&spec).await?;
        }
        if kind == "subnets" {
            self.refuse_a_prefix_of_the_cell(&name, &spec, who).await?;
        }
        if kind == "images" {
            refuse_a_local_source_from_a_tenant(body.get("spec"), None, self.is_operator(who))?;
            self.refuse_to_share_with_everybody(&name, &spec, who)
                .await?;
            self.settle_published_image(who, body.get("spec"), &mut spec)
                .await?;
        }
        if kind == "folders" || kind == "projects" {
            self.refuse_a_parent_that_cannot_be_one(kind, &name, &spec)
                .await?;
        }
        self.refuse_a_role_nobody_defined(&spec).await?;
        self.refuse_a_member_nobody_knows(None, &spec).await?;
        if kind == "instances" {
            if let Some(ports) = earlier.ports {
                spec["ports"] = ports;
                spec["networks"] = json!([]);
            } else {
                // Before a port is made for it: one for a name that is taken
                // would stay for as long as the guest that has the name.
                if collection.get(&name.to_string()).await?.is_some() {
                    let exists = ApiError::new(Code::AlreadyExists, "");
                    return Err(taken(exists, kind, &name));
                }
                self.settle_default_network(&name, parent, body.get("spec"), &mut spec)
                    .await?;
                begun.lock().expect("never poisoned").ports = spec.get("ports").cloned();
            }
        }
        if kind == "volumes" {
            self.settle_volume_source(&name, &mut spec).await?;
            self.refuse_a_retired_image(kind, &spec).await?;
            self.refuse_an_unverified_image(kind, &spec).await?;
            // After the source, on purpose: a clone inherits the pool holding
            // its snapshot, and a choice made before that would put the copy in
            // a different pool from the bytes it is cloned from. Only a volume
            // that still names none gets one chosen.
            self.settle_volume_pool(name.project(), &mut spec).await?;
            self.refuse_a_pool_this_cell_does_not_have(name.project(), &spec)
                .await?;
        }
        if kind == "ceph-clusters" {
            self.refuse_a_second_ceph_cluster(&name).await?;
            self.refuse_a_disk_that_is_not_free(&spec).await?;
        }
        if kind == "attachments" {
            self.refuse_a_disk_the_guest_cannot_reach(parent, &spec, who)
                .await?;
        }
        if kind == "images" {
            // **An image says which bytes it is, at the door.**
            //
            // The create asked only whether `digest` was a non-empty string, so
            // `"hello"` was accepted, stored, and found out weeks later by a
            // node with nothing to fetch — in a journal on a machine the tenant
            // has no access to. The refusal belongs where somebody still has
            // the form open.
            //
            // Written back in the canonical spelling in the same step. Every
            // other reader lowercases — `Digest::parse`, `stored_name`,
            // `hostfs::stored_as`, `answer_image`'s `cachedOn` — and
            // `judge_signature` deliberately does not, because a signature is
            // over the line exactly as written. So the one place to settle the
            // spelling is here, before anything is signed over or filed under
            // it. Uppercase hex used to be accepted everywhere *except*
            // alongside a signature, where it was refused with a message
            // claiming it was not a digest at all.
            //
            // Only on create: an object already holding a spelling this cannot
            // read has to stay editable, or a shape check bricks exactly the
            // objects somebody is trying to correct.
            let digest = match spec.get("digest").and_then(Value::as_str) {
                Some(raw) => {
                    let parsed =
                        velstra_cloud_model::images::Digest::parse(raw).ok_or_else(|| {
                            ApiError::invalid(format!(
                            "an image says which bytes it is — `sha256:` and 64 hex characters, \
                             or `sha512:` and 128. `{raw}` is not one, and a node would find \
                             that out with nothing to fetch."
                        ))
                        .at("spec.digest")
                        })?;
                    spec["digest"] = json!(parsed.value());
                    Some(parsed.value())
                }
                None => None,
            };
            self.judge_image_signature(&spec, digest.as_deref())?;
            self.refuse_a_replacement_that_is_not_an_image(&spec)
                .await?;
        }
        if kind == "image-sources" {
            refuse_an_unusable_image_source(&spec)?;
        }

        if kind == "nodes" {
            refuse_an_unusable_overcommit(&spec)?;
        }
        if kind == "pools" {
            // A pool created without an opinion takes work.
            //
            // `accepting` is a bare `bool`, so "not said" and "drained" were
            // the same value, and a pool made with an empty spec came out
            // draining. Nothing noticed while nothing read the flag; now that a
            // volume is refused into a pool that is not accepting, a default of
            // false would mean every pool an operator creates without finding
            // the switch is a pool that refuses everything, in the name of a
            // drain nobody asked for. Only at creation — a change that does not
            // mention the field leaves it exactly as it was, or an edit to a
            // label would quietly undo a drain.
            //
            // Asked of the **body**, not of `spec`: `spec` starts life as
            // `empty_spec()` with every default already in it, so by the time
            // it is merged there is no difference left between a field nobody
            // mentioned and one somebody set to false.
            let said = body.get("spec").and_then(|s| s.get("accepting")).is_some();
            if !said {
                spec["accepting"] = Value::Bool(true);
            }
        }
        if kind == "floatingips" {
            self.refuse_an_address_that_reaches_nothing(&name, &spec)
                .await?;
        }
        if kind == "maintenance-windows" {
            self.refuse_a_window_that_would_do_nothing(&name, &spec)
                .await?;
        }
        // Once more on what is written: names were filled in since.
        self.refuse_a_stranger(&name, &spec).await?;
        self.check_cell(&name, kind).await?;
        self.check_quota(&name, kind, &spec, None).await?;

        let mut meta = Meta::new(name.clone(), self.inner.placement.clone());
        if let Some(labels) = body.get("meta").and_then(|m| m.get("labels")) {
            meta.labels = serde_json::from_value(labels.clone()).map_err(|e| {
                ApiError::invalid(format!("labels are a flat map of strings: {e}"))
                    .at("meta.labels")
            })?;
        }
        let meta = serde_json::to_value(&meta).expect("meta always serialises");
        let created = collection
            .create_admitted(meta, spec, admission)
            .await
            .map_err(|e| taken(e, kind, &name))?;

        let generation = created["meta"]["generation"].as_u64().unwrap_or(1);
        self.record_change(who, "create", &name).await;
        // From here on the object is stored, whatever becomes of the rest.
        let without = |e| half_done::made_without(e, &name);
        let operation = self
            .mint_operation(&name, generation, "create", who)
            .await
            .map_err(without)?;
        // Registering a node mints its per-node agent token, returned once. The
        // node object exists first, so a mint that fails leaves a node an
        // operator can see and re-issue a token for rather than a half-registered
        // ghost — and only a cell operator reaches this path (a node is a
        // cell-wide resource), so nobody but an operator ever receives a token.
        let node_token = if kind == "nodes" {
            let node = places::of_the_cell(kind, &name)?;
            let minted = self.inner.identity.mint_node_credential(&node).await;
            Some(minted.map_err(without)?)
        } else {
            None
        };
        // A pool gets one for the same reason and on the same terms. Without it
        // a pool could only ever run on the control plane's own machine: its
        // agent wrote straight to the store, and a machine with no etcd has no
        // store to write to. The `pool + hypervisor` answer the setup wizard
        // offers produced a unit that could not start.
        let pool_token = if kind == "pools" {
            let pool = places::of_the_cell(kind, &name)?;
            let minted = self.inner.identity.mint_pool_credential(&pool).await;
            Some(minted.map_err(without)?)
        } else {
            None
        };
        let join_token = match (&node_token, &pool_token) {
            (Some(t), _) => self.join_token(name.id(), Some(t), None),
            (None, Some(t)) => self.join_token(name.id(), None, Some((name.id(), t))),
            (None, None) => None,
        };
        Ok(Created {
            operation,
            target: name.to_string(),
            node_token,
            pool_token,
            join_token,
        })
    }

    /// Refuse a second subnet on a network the fabric is currently carrying.
    ///
    /// **The two models disagree and one of them is load-bearing.** A cloud
    /// network holds subnets as separate objects and may have several; the
    /// fabric's network holds one range and checks every port's address
    /// against it. There is no faithful mirror of two into one — widening to a
    /// supernet stops the check meaning anything, and mirroring the first
    /// refuses the other's ports with an error naming a subnet nobody asked
    /// about. So the controller refuses to mirror such a network, and says so
    /// on it.
    ///
    /// What that left was the worst shape available: adding a subnet to a
    /// *working* network was accepted, and the network then quietly stopped
    /// being mirrored. Nothing broke that minute — the fabric keeps what it
    /// has — and everything broke at the next fabric restart, by which time
    /// the subnet was old news.
    ///
    /// Refused only when the network says it is mirrored **right now**. A cell
    /// with no fabric never mirrors anything and carries several subnets per
    /// network perfectly well; refusing there would take away something that
    /// works to prevent something that cannot happen.
    async fn require_subnet_network(&self, subnet: &ResourceName, spec: &Value) -> ApiResult<()> {
        let Some(raw) = spec.get("network").and_then(Value::as_str) else {
            return Ok(());
        };
        let network = ResourceName::parse(raw).map_err(|_| {
            ApiError::invalid("Choose a network in this project.").at("spec.network")
        })?;
        if network.collection() != "networks" || network.project() != subnet.project() {
            return Err(ApiError::invalid("Choose a network in this project.").at("spec.network"));
        }
        let existing: Resource<NetworkSpec, NetworkStatus> = match self.typed(&network).await {
            Ok(value) => value,
            Err(error) if error.code == Code::NotFound => {
                return Err(ApiError::invalid(format!(
                    "{raw} does not exist. Choose an existing network."
                ))
                .at("spec.network"));
            }
            Err(error) => return Err(error),
        };
        if existing.meta.deleted_at.is_some() {
            return Err(ApiError::invalid(format!(
                "{raw} is being deleted. Choose another network."
            ))
            .at("spec.network"));
        }
        Ok(())
    }

    async fn refuse_a_subnet_that_would_unmirror_a_network(&self, spec: &Value) -> ApiResult<()> {
        let Some(named) = spec.get("network").and_then(Value::as_str) else {
            return Ok(());
        };
        let Ok(name) = ResourceName::parse(named) else {
            return Ok(());
        };
        let Ok(network) = self
            .typed::<velstra_cloud_model::resources::NetworkSpec, velstra_cloud_model::resources::NetworkStatus>(&name)
            .await
        else {
            return Ok(());
        };
        let carried = velstra_cloud_model::meta::condition(&network.status.conditions, "Mirrored")
            .is_some_and(|c| {
                c.status == velstra_cloud_model::meta::ConditionStatus::True
                    && c.reason == "Mirrored"
            });
        if !carried {
            return Ok(());
        }
        let existing: Vec<velstra_cloud_model::resources::Subnet> = self
            .typed_list(
                &network
                    .meta
                    .name
                    .project()
                    .map(|p| format!("projects/{p}"))
                    .unwrap_or_default(),
                "subnets",
            )
            .await?;
        let siblings: Vec<String> = existing
            .iter()
            .filter(|s| s.spec.network == named && s.meta.deleted_at.is_none())
            .map(|s| s.spec.cidr.clone())
            .collect();
        if siblings.is_empty() {
            return Ok(());
        }
        Err(ApiError::new(
            Code::FailedPrecondition,
            format!(
                "{named} is carried by the fabric with one range ({}), and the fabric checks \
                 every port's address against it. A second subnet has no faithful mirror: \
                 widening to cover both would stop the check meaning anything, and mirroring \
                 one would refuse the other's ports. Adding this would leave the network \
                 unmirrored — working until the next fabric restart, and then not. Make \
                 another network instead.",
                siblings.join(", ")
            ),
        )
        .at("spec.network"))
    }

    /// Refuse to build anything new from an image that has been retired.
    ///
    /// An image is immutable, so the way one is withdrawn is not by changing
    /// it but by saying where it is in its life — see
    /// [`velstra_cloud_model::resources::ImageState`]. `Deprecated` is silent
    /// here on purpose: it stops a *family* resolving to the image, and
    /// somebody who pinned the digest keeps working. `Obsolete` is the rung
    /// where the answer becomes no.
    ///
    /// Guests already built from it are untouched. Withdrawing an image must
    /// not be a way to take a running fleet down.
    async fn refuse_a_retired_image(&self, kind: &str, spec: &Value) -> ApiResult<()> {
        let field = if kind == "instances" {
            "image"
        } else {
            "source_image"
        };
        let Some(named) = spec
            .get(field)
            .and_then(Value::as_str)
            .filter(|n| !n.is_empty())
        else {
            return Ok(());
        };
        let Ok(name) = ResourceName::parse(named) else {
            return Ok(());
        };
        // Absent is somebody else's problem — the reference machinery and the
        // node agent both have something to say about an image that is not
        // there, and inventing a third answer here would only mean two of them
        // disagree.
        let Ok(image) = self
            .typed::<velstra_cloud_model::resources::ImageSpec, velstra_cloud_model::resources::ImageStatus>(&name)
            .await
        else {
            return Ok(());
        };
        if image.spec.state.usable() {
            return Ok(());
        }
        let instead = if image.spec.replacement.is_empty() {
            String::from("Nothing was named to replace it; ask whoever retired it what to use.")
        } else {
            format!("Use {} instead.", image.spec.replacement)
        };
        Err(ApiError::new(
            Code::FailedPrecondition,
            format!(
                "{named} has been retired, so nothing new is built from it. Guests already \
                 running on it are unaffected. {instead}"
            ),
        )
        .at(if kind == "instances" {
            "spec.image"
        } else {
            "spec.sourceImage"
        }))
    }

    /// Do not discover a bad checksum while a guest or volume is already being
    /// created. The image controller streams the bytes as soon as the image is
    /// published and records the answer on the image itself.
    async fn refuse_an_unverified_image(&self, kind: &str, spec: &Value) -> ApiResult<()> {
        let field = if kind == "instances" {
            "image"
        } else {
            "source_image"
        };
        let Some(named) = spec
            .get(field)
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
        else {
            return Ok(());
        };
        let Ok(name) = ResourceName::parse(named) else {
            return Ok(());
        };
        let Ok(image) = self.typed::<ImageSpec, ImageStatus>(&name).await else {
            return Ok(());
        };
        let ready = image
            .status
            .conditions
            .iter()
            .find(|condition| condition.kind == "Ready");
        match ready {
            Some(condition) if condition.status == ConditionStatus::True => Ok(()),
            Some(condition) if condition.status == ConditionStatus::False => Err(ApiError::new(
                Code::FailedPrecondition,
                format!(
                    "{named} failed its content check: {}. Correct or replace the image before using it.",
                    condition.message
                ),
            )
            .at(if kind == "instances" {
                "spec.image"
            } else {
                "spec.sourceImage"
            })),
            _ => Err(ApiError::new(
                Code::FailedPrecondition,
                format!(
                    "{named} is still verifying its downloaded bytes against its digest. Try again when the image is Ready."
                ),
            )
            .at(if kind == "instances" {
                "spec.image"
            } else {
                "spec.sourceImage"
            })),
        }
    }

    /// An image may only be replaced by an image.
    ///
    /// Checked because the field exists to be *read out to a tenant* in a
    /// refusal, and a sentence telling somebody to use a name that is not an
    /// image is worse than one that names nothing.
    async fn refuse_a_replacement_that_is_not_an_image(&self, spec: &Value) -> ApiResult<()> {
        let Some(named) = spec
            .get("replacement")
            .and_then(Value::as_str)
            .filter(|n| !n.is_empty())
        else {
            return Ok(());
        };
        let refuse = |why: String| Err(ApiError::invalid(why).at("spec.replacement"));
        let Ok(name) = ResourceName::parse(named) else {
            return refuse(format!("{named} is not a resource name"));
        };
        if name.collection() != "images" {
            return refuse(format!(
                "an image is replaced by an image, and {named} is a {}",
                name.collection()
            ));
        }
        match self
            .typed::<velstra_cloud_model::resources::ImageSpec, velstra_cloud_model::resources::ImageStatus>(&name)
            .await
        {
            Ok(_) => Ok(()),
            Err(_) => refuse(format!("{named} is not an image this cell has")),
        }
    }

    /// Take a deleted account out of every project's and folder's bindings.
    ///
    /// A binding names a subject as a plain string, so nothing in the
    /// reference machinery noticed that a user was still named by one — the
    /// delete guard looks at reference *fields*, and `members` is not one for
    /// a project. So offboarding by deletion left every grant in place, and
    /// the next account created with that id, on a system where ids are often
    /// a person's name, inherited the whole of it.
    ///
    /// Best effort and loud: the account is going either way, and refusing the
    /// delete because one project could not be written would leave the
    /// operator with half an offboarding and no way to finish it.
    async fn unbind_everywhere(&self, user: &CellName) {
        let subject = user.id();
        for kind in ["projects", "folders"] {
            let Ok(objects) = self
                .typed_list::<serde_json::Value, serde_json::Value>("", kind)
                .await
            else {
                tracing::error!(
                    kind,
                    subject,
                    "could not read {kind} to unbind a deleted account"
                );
                continue;
            };
            for object in objects {
                let name = object.meta.name.to_string();
                let Some(bindings) = object.spec.get("bindings").and_then(Value::as_array) else {
                    continue;
                };
                let mut left: Vec<Value> = Vec::new();
                let mut changed = false;
                for binding in bindings {
                    let members: Vec<Value> = binding
                        .get("members")
                        .and_then(Value::as_array)
                        .map(|m| {
                            m.iter()
                                .filter(|x| x.as_str() != Some(subject))
                                .cloned()
                                .collect()
                        })
                        .unwrap_or_default();
                    if members.len()
                        != binding
                            .get("members")
                            .and_then(Value::as_array)
                            .map_or(0, |m| m.len())
                    {
                        changed = true;
                    }
                    // A binding nobody is left in is a binding with no meaning;
                    // keeping it would leave an empty grant for somebody to
                    // wonder about later.
                    if members.is_empty() {
                        continue;
                    }
                    let mut next = binding.clone();
                    if let Some(map) = next.as_object_mut() {
                        map.insert("members".into(), Value::Array(members));
                    }
                    left.push(next);
                }
                if !changed {
                    continue;
                }
                let patch = crate::collection::Patch {
                    spec: Some(serde_json::json!({ "bindings": left })),
                    labels: None,
                    status: None,
                };
                let Ok(collection) = self.collection(kind) else {
                    continue;
                };
                match collection.patch(&name, &patch, None).await {
                    Ok(_) => tracing::info!(%name, subject, "unbound a deleted account"),
                    Err(e) => {
                        tracing::error!(%name, subject, "could not unbind a deleted account: {}", e.message)
                    }
                }
            }
        }
    }

    /// Issue a fresh agent credential for a machine that already exists.
    ///
    /// A credential is minted once, at registration, and only its digest is
    /// kept — which is the right shape for a secret and the wrong shape for the
    /// only way to get one. A machine that lost its token, or a pool that was
    /// registered before pools had credentials at all, had exactly one way back:
    /// delete the object and make it again. For a pool that means deleting
    /// something every volume in it is written against.
    ///
    /// Found on two real machines. The second one's pool agent could not start,
    /// and nothing short of destroying the pool would have let it.
    ///
    /// Issuing does not revoke: the old digest still opens the door until it is
    /// deleted. That is deliberate — an operator who mis-types the new token
    /// into a file would otherwise take the agent down while fixing it — and it
    /// is why this is `issueCredential` rather than `rotateCredential`, which
    /// would be a name promising the other thing.
    /// A machine announcing itself to this cell.
    ///
    /// ## The one unauthenticated write
    ///
    /// Every other write here demands a token. This one cannot: the caller is
    /// a machine that has just booted an installer and holds nothing. So it is
    /// bounded rather than trusted, in four ways, and each bound is the reason
    /// the door can exist at all:
    ///
    /// * **It grants nothing.** The object it makes is a request. It carries
    ///   no credential, and an operator has to name the machine and say what
    ///   it is for before anything can be claimed.
    /// * **It is idempotent in the machine's own key.** The id is derived from
    ///   the public key, so a machine that reboots, or whose answer was lost,
    ///   lands on its own row again instead of adding a second. Announcing in
    ///   a loop costs one row.
    /// * **It is capped.** Past
    ///   [`velstra_cloud_model::enrollment::MAX_PENDING`] unsettled rows the
    ///   door closes, by name. A stranger can make this collection grow, and
    ///   this is where that stops.
    /// * **What it says about itself decides nothing.** The reported hardware
    ///   is shown to a person and matched against no policy.
    ///
    /// The authentication happens afterwards and is a person: the fingerprint
    /// of the key is on the machine's screen and on the operator's, and the
    /// comparison is the whole of it. See
    /// [`velstra_cloud_model::enrollment`].
    pub async fn announce(&self, body: &Value) -> ApiResult<Value> {
        use velstra_cloud_model::enrollment as en;

        // Snake-cased: every body reaching this crate has been through
        // `from_wire`, which is what turns the `publicKey` a client sends into
        // the spelling the stored form uses. Reading the camel spelling here
        // would be reading a key that is never present.
        let public_key = body
            .get("public_key")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim();
        if public_key.is_empty() {
            return Err(ApiError::invalid(
                "an announcement carries the machine's public key; the fingerprint of it is what \
                 an operator compares against the machine's own screen",
            )
            .at("publicKey"));
        }
        // A length bound before anything is decoded. This is a stranger's
        // string on an unauthenticated door.
        if public_key.len() > 512 {
            return Err(ApiError::invalid(
                "that is not a public key: one line of base64, at most 512 characters",
            )
            .at("publicKey"));
        }
        // One spelling, so a client that pads differently on its second
        // announce lands on its own row rather than a second one. Everything
        // below — the id, the fingerprint, the signature check — is a function
        // of this string.
        let public_key = en::canonical_key(public_key)
            .map_err(|e| ApiError::invalid(e.to_string()).at("publicKey"))?;
        let public_key = public_key.as_str();
        let reported: en::Reported = match body.get("reported") {
            None | Some(Value::Null) => en::Reported::default(),
            Some(raw) => serde_json::from_value(raw.clone()).map_err(|e| {
                ApiError::invalid(format!("reported is not what a machine reports: {e}"))
                    .at("reported")
            })?,
        };
        let seen = body
            .get("seen_certificate")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim();

        let collection = self.collection("enrollments")?;
        let id = enrollment_id(public_key);
        let name = format!("enrollments/{id}");
        let now = Timestamp::now().0;

        // Its own row, if it has one. A machine that re-announces is the
        // ordinary case — it polls, it reboots, its answer is lost — and every
        // one of those must land here rather than on a new row.
        if let Some(existing) = collection.get(&name).await? {
            let spec: en::EnrollmentSpec =
                serde_json::from_value(existing.get("spec").cloned().unwrap_or(Value::Null))
                    .unwrap_or_default();
            let status: en::EnrollmentStatus =
                serde_json::from_value(existing.get("status").cloned().unwrap_or(Value::Null))
                    .unwrap_or_default();
            // Already through the door: say so rather than reopening it. A
            // claimed row is a machine that is now a node, and a refused one is
            // an answer somebody gave.
            if status.phase == en::EnrollmentPhase::Claimed || spec.refused {
                return Ok(announced_body(&id, &status));
            }
            // Otherwise this is the same machine saying it is still here: the
            // facts it reports are refreshed and the clock is wound back on.
            let mut fresh = en::announced(public_key, seen, reported, now);
            fresh.cell_certificate = self.own_certificate_fingerprint();
            fresh.phase = if spec.approved {
                en::EnrollmentPhase::Approved
            } else {
                en::EnrollmentPhase::Pending
            };
            let written = collection
                .report_status(
                    &name,
                    &serde_json::to_value(&fresh).expect("a status serialises"),
                    None,
                    &velstra_cloud_model::access::Writer::controller("enrollment"),
                )
                .await?;
            let status: en::EnrollmentStatus =
                serde_json::from_value(written.get("status").cloned().unwrap_or(Value::Null))
                    .unwrap_or_default();
            return Ok(announced_body(&id, &status));
        }

        // A new row, and the only place the cap applies: a machine that
        // already has one is not making the collection grow.
        let unsettled = collection
            .list()
            .await?
            .iter()
            .filter(|row| {
                serde_json::from_value::<en::EnrollmentStatus>(
                    row.get("status").cloned().unwrap_or(Value::Null),
                )
                .map(|s| !s.phase.settled())
                .unwrap_or(false)
            })
            .count();
        if unsettled >= en::MAX_PENDING {
            return Err(ApiError::new(
                Code::ResourceExhausted,
                format!(
                    "this cell is already holding {} machines waiting to be let in, which is \
                     the most it keeps. Approve or turn away what is there; an unanswered \
                     announcement expires by itself within the hour.",
                    en::MAX_PENDING
                ),
            ));
        }

        // Built through `Meta::new`, not hand-written JSON: the name is a
        // structured `ResourceName` in the stored form, and a bare string
        // there is refused with a message about `spec.approved` that has
        // nothing to do with the mistake.
        let resource = ResourceName::parse(&name)
            .map_err(|e| ApiError::invalid(format!("the enrolment id is not a name: {e}")))?;
        let meta = velstra_cloud_model::meta::Meta::new(resource, self.inner.placement.clone());
        let meta = serde_json::to_value(&meta).map_err(|e| {
            ApiError::invalid(format!("the enrolment's metadata will not serialise: {e}"))
        })?;
        collection
            .create(
                meta,
                serde_json::to_value(en::EnrollmentSpec::default()).expect("a spec"),
            )
            .await?;
        let mut status = en::announced(public_key, seen, reported, now);
        // What this cell actually serves, so the console can say whether the
        // machine saw it — by arithmetic, not by asking a person to compare a
        // second number.
        status.cell_certificate = self.own_certificate_fingerprint();
        let written = collection
            .report_status(
                &name,
                &serde_json::to_value(&status).expect("a status serialises"),
                None,
                &velstra_cloud_model::access::Writer::controller("enrollment"),
            )
            .await?;
        let status: en::EnrollmentStatus =
            serde_json::from_value(written.get("status").cloned().unwrap_or(Value::Null))
                .unwrap_or_default();
        // And the Node it is asking to become, so it appears where an operator
        // looks for a new machine: under Nodes, beside the others. Held out of
        // service until somebody approves it — see `hold_a_node`.
        if let Some(node) = self.hold_a_node(&status, &id).await {
            let _ = collection
                .patch(
                    &name,
                    &crate::collection::Patch {
                        spec: Some(serde_json::json!({ "node": node })),
                        labels: None,
                        status: None,
                    },
                    None,
                )
                .await;
        }
        Ok(announced_body(&id, &status))
    }

    /// The fingerprint of the certificate this API serves, as the banner on
    /// its own console prints it — SHA-256 over the DER, colon-separated hex.
    ///
    /// Computed from the same PEM the join token carries, so the three places
    /// a person can see this value (the banner, the join token's `ca`, and an
    /// enrolment's `cellCertificate`) are one value. Empty when the API was
    /// never told its certificate, and the console reads empty as "cannot
    /// tell" rather than as a mismatch.
    fn own_certificate_fingerprint(&self) -> String {
        use base64::Engine;
        use sha2::{Digest, Sha256};
        let Some(facts) = self.inner.join.as_ref() else {
            return String::new();
        };
        let body: String = facts
            .cert_pem
            .lines()
            .skip_while(|l| !l.starts_with("-----BEGIN CERTIFICATE-----"))
            .skip(1)
            .take_while(|l| !l.starts_with("-----END CERTIFICATE-----"))
            .collect();
        let Ok(der) = base64::engine::general_purpose::STANDARD.decode(body.trim()) else {
            return String::new();
        };
        Sha256::digest(&der)
            .iter()
            .map(|b| format!("{b:02X}"))
            .collect::<Vec<_>>()
            .join(":")
    }

    /// Make the Node a machine is asking to become, out of service.
    ///
    /// ## Why the object exists before anybody has said yes
    ///
    /// Because that is where an operator looks for a new machine. A separate
    /// list of pending things is a second place to remember, and the first
    /// person to use this said so: *"am besten ist es, wenn er unter den
    /// anderen Nodes ist"*. The row shows up under Nodes with nothing heard
    /// from it, not schedulable, and a label pointing at the enrolment that
    /// carries the fingerprint to compare.
    ///
    /// ## Why that is safe on an unauthenticated door
    ///
    /// Four things hold it down, and the object is worth nothing without all
    /// of them:
    ///
    /// * **It has no credential.** Nothing can report as this node, or read
    ///   the cell as it, until a claim mints one — and a claim needs a
    ///   person's approval.
    /// * **It is not schedulable.** The scheduler will not place anything on
    ///   it, so an unapproved row cannot receive a guest.
    /// * **It cannot take a name that exists.** The create is allowed to fail,
    ///   and failing is the correct outcome: a machine announcing itself as
    ///   `horst` must not land on the control plane's own object.
    /// * **It does not outlive the request.** The sweep deletes it with the
    ///   enrolment when nobody answers within the hour, so a rack flashed by
    ///   mistake tidies itself up.
    ///
    /// Returns the id when one was made, so the enrolment can be prefilled
    /// with it and an operator is not asked to type a name the machine already
    /// knows.
    async fn hold_a_node(
        &self,
        status: &velstra_cloud_model::enrollment::EnrollmentStatus,
        enrolment: &str,
    ) -> Option<String> {
        let id = velstra_cloud_model::enrollment::suggested_node_id(&status.reported.hostname)?;
        let nodes = self.collection("nodes").ok()?;
        let full = format!("nodes/{id}");
        // Taken already: leave it entirely alone. Somebody else's machine, or
        // this one announcing a second time after it was approved.
        if nodes.get(&full).await.ok().flatten().is_some() {
            return None;
        }
        let resource = ResourceName::parse(&full).ok()?;
        let mut meta = velstra_cloud_model::meta::Meta::new(resource, self.inner.placement.clone());
        // The thread between the two objects, and what the console reads to
        // know this row is waiting rather than broken.
        meta.labels.insert(
            velstra_cloud_model::enrollment::AWAITING_LABEL.to_string(),
            enrolment.to_string(),
        );
        nodes
            .create(
                serde_json::to_value(&meta).ok()?,
                serde_json::json!({ "schedulable": false }),
            )
            .await
            .ok()?;
        Some(id)
    }

    /// A machine collecting the credential an operator approved for it.
    ///
    /// ## What authorises this
    ///
    /// Not a token — the machine still has none. Two things, both recorded
    /// before this is called:
    ///
    /// * **A signature** over this enrolment's id, under the key the machine
    ///   announced. That proves the caller is the machine whose fingerprint an
    ///   operator compared, and not somebody who read the id off a list.
    /// * **An operator's approval**, which carries *who* approved it. The
    ///   credential is minted as that person, so the audit line names the
    ///   human who made the decision rather than a service identity nobody
    ///   can ask about.
    ///
    /// The second is why there is no new privilege here. A machine cannot
    /// register itself and the API does not act on its own behalf: it acts on
    /// the recorded authority of somebody who may already create nodes, once,
    /// for the one node they named.
    pub async fn claim(&self, name: &ResourceName, body: &Value) -> ApiResult<Value> {
        use velstra_cloud_model::enrollment as en;

        places::one_of("enrollments", name)?;
        let signature = body
            .get("signature")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim();
        if signature.is_empty() {
            return Err(ApiError::invalid(
                "a claim carries a signature over this enrolment's id, made with the key the \
                 machine announced",
            )
            .at("signature"));
        }
        if signature.len() > 256 {
            return Err(ApiError::invalid("that is not an Ed25519 signature").at("signature"));
        }

        let collection = self.collection("enrollments")?;
        // Not found and not-yours are the same answer here, deliberately: this
        // door is open to anybody, and one that distinguished them would let a
        // stranger enumerate which machines have announced.
        let unknown = || {
            ApiError::new(
                Code::NotFound,
                "no machine has announced itself under that id, or this signature was not made \
                 by the one that did",
            )
        };
        let stored = collection
            .get(&name.to_string())
            .await?
            .ok_or_else(unknown)?;
        let spec: en::EnrollmentSpec =
            serde_json::from_value(stored.get("spec").cloned().unwrap_or(Value::Null))
                .unwrap_or_default();
        let status: en::EnrollmentStatus =
            serde_json::from_value(stored.get("status").cloned().unwrap_or(Value::Null))
                .unwrap_or_default();

        // The signature first, before any of the state is described back. A
        // caller who cannot prove it holds the key learns nothing about
        // whether the machine was approved, named, or turned away.
        en::verify_claim(&status.public_key, name.id(), signature).map_err(|_| unknown())?;

        let now = Timestamp::now().0;
        en::claimable(&spec, &status, now).map_err(|why| match why {
            en::NotClaimable::NotApproved => {
                ApiError::new(Code::FailedPrecondition, why.to_string())
            }
            en::NotClaimable::Refused => ApiError::forbidden(why.to_string()),
            _ => ApiError::new(Code::FailedPrecondition, why.to_string()),
        })?;

        // Whoever approved it. The credential is minted as them, so the audit
        // trail names a person; an enrolment approved by nobody cannot be
        // claimed, which `claimable` has already refused above.
        if status.approved_by.trim().is_empty() {
            // Approved with nobody recorded. `patch` writes the approver as it
            // writes the flag, so this is a row from a build that did not — or
            // one whose recording write was lost — and minting a credential on
            // an authority nobody can name is the one thing this door must not
            // do.
            //
            // It used to say "turn it away and let the machine announce
            // again", which was true and useless: the operator had approved a
            // machine and was told to start over for a reason about this
            // platform's bookkeeping. The refusal now says what actually
            // clears it, and approving again does — the flag is already set,
            // the patch is still a write, and the hook records the person
            // making it.
            return Err(ApiError::new(
                Code::FailedPrecondition,
                "this machine was approved before the cell recorded who approved it, and a \
                 credential is only ever minted on a person's authority. Press Approve once \
                 more and it goes through — the machine is still waiting and keeps its place.",
            ));
        }
        // The person who approved, for the audit line — and *only* for the
        // audit line.
        //
        // This used to rebuild an `Identity` from the recorded name and call
        // `create`, `patch` and `issue_credential` as them, and every one of
        // those refused: an identity rebuilt from a name carries no scopes,
        // and the cell-admin authority lives in a scope a real session has.
        // So a machine an operator had just approved was told "only a cell
        // operator may make it" — by the platform, about the operator.
        //
        // The authorisation happened when the approval was written: that PATCH
        // went through `authorize` as a real session, and this row records who
        // it was. A claim *executes* that decision. It writes through the
        // collections as the platform, the way the announce did, and names the
        // person in the audit — the same shape as every controller acting on a
        // spec somebody was allowed to write.
        let approver = Identity::new(status.approved_by.trim().to_string());

        let node_id = spec.node.trim().to_string();
        let node = ResourceName::parse(&format!("nodes/{node_id}"))
            .map_err(|e| ApiError::invalid(format!("the approved node name is not one: {e}")))?;
        let nodes = self.collection("nodes")?;
        // Created if absent, taken into service if the announcement already
        // made it. An operator who made the Node first and then approved the
        // machine meant one machine, not two.
        match nodes.get(&node.to_string()).await? {
            None => {
                let meta = velstra_cloud_model::meta::Meta::new(
                    node.clone(),
                    self.inner.placement.clone(),
                );
                let meta = serde_json::to_value(&meta).map_err(|e| {
                    ApiError::invalid(format!("the node's metadata will not serialise: {e}"))
                })?;
                nodes
                    .create(
                        meta,
                        serde_json::json!({
                            "roles": enrollment_node_roles(&spec),
                            "schedulable": spec.runs_guests,
                        }),
                    )
                    .await?;
                self.record_change(&approver, "create", &node).await;
            }
            Some(_) => {
                // Out of the waiting state: schedulable, and the label gone.
                // The label is what the sweep matches on, so leaving it would
                // mean an old enrolment expiring an hour later deletes a node
                // that is by then running guests — quietly, and at the worst
                // moment. Removing it here is what makes that unreachable.
                nodes
                    .patch(
                        &node.to_string(),
                        &crate::collection::Patch {
                            spec: Some(serde_json::json!({
                                "roles": enrollment_node_roles(&spec),
                                "schedulable": spec.runs_guests,
                            })),
                            labels: Some(serde_json::json!({
                                velstra_cloud_model::enrollment::AWAITING_LABEL: Value::Null
                            })),
                            status: None,
                        },
                        None,
                    )
                    .await?;
                self.record_change(&approver, "update", &node).await;
            }
        }
        // The credential, minted the way `:issueCredential` mints one, without
        // the authorisation step that call makes — for the reason above.
        let token = self
            .inner
            .identity
            .mint_agent_credential_for(
                &places::of_the_cell("nodes", &node)?,
                velstra_cloud_model::identity::AgentKind::Node,
                None,
                "enrolment",
            )
            .await?;
        let join = self
            .join_token(&node_id, Some(&token), None)
            .ok_or_else(|| {
                ApiError::invalid(
                    "this API was not told what to advertise, so a join token would name no \
                 address a machine could reach",
                )
            })?;
        let mut issued = Map::new();
        issued.insert("target".into(), Value::String(node.to_string()));
        issued.insert("nodeToken".into(), Value::String(token));
        issued.insert("joinToken".into(), Value::String(join));
        let issued = Value::Object(issued);

        // Claimed, once. Written before the answer goes out: a claim whose
        // answer is lost must not mint a second credential, and the machine
        // that lost it announces again rather than asking twice.
        let mut settled = status.clone();
        settled.phase = en::EnrollmentPhase::Claimed;
        settled.claimed_at = Some(velstra_cloud_model::meta::Timestamp(now));
        collection
            .report_status(
                &name.to_string(),
                &serde_json::to_value(&settled).expect("a status serialises"),
                None,
                &velstra_cloud_model::access::Writer::controller("enrollment"),
            )
            .await?;
        Ok(issued)
    }

    /// What the platform hands somebody who is about to install a machine.
    ///
    /// ## Why a file and not a seed
    ///
    /// The obvious endpoint here is "give me this node's `node.env`", and it
    /// is the wrong one: the join token already carries every fact the cell
    /// knows, and `velstra-cloud-node setup --join` already turns it into a
    /// seed. A second renderer would be a second place that has to agree
    /// about the same keys — which is the mistake this codebase has now paid
    /// for four times over (two seed renderers and only one knowing
    /// `VELSTRA_ROLES`; a bootstrap password written to one directory and read
    /// from another; five keys rendered and never parsed back). So this mints
    /// the token and formats it, and the machine's own installer is the only
    /// thing that turns facts into a seed.
    ///
    /// ## What the two flavours are for
    ///
    /// `JoinArtifact::File` is exactly the file the installer looks for on
    /// anything plugged in: drop it at `velstra/join` on a stick and the
    /// wizard offers it by name. `JoinArtifact::CloudInit` is the same token
    /// wrapped in a `#cloud-config` that writes the file and runs the
    /// installer against it — the Debian and Ubuntu door, where the useful
    /// artefact was never an image but the small thing cloud-init already
    /// wants.
    pub async fn join_artifact(
        &self,
        name: &ResourceName,
        flavour: JoinArtifact,
        who: &Identity,
    ) -> ApiResult<String> {
        let node = places::of_the_cell("nodes", name)?;
        // The same permission as `:issueCredential`, because this *is* that —
        // a machine credential, formatted for a stick. Somebody who may run
        // the estate may not hand out the credential a machine speaks with.
        self.authorize_for(who, Verb::Write, name, "nodes").await?;
        self.get(name, who).await?;
        let token = self
            .inner
            .identity
            .mint_agent_credential_for(
                &node,
                velstra_cloud_model::identity::AgentKind::Node,
                None,
                // Said in the credential list, so an operator looking at three
                // of them can tell which one went out on a stick.
                "join file",
            )
            .await?;
        let join = self
            .join_token(name.id(), Some(&token), None)
            .ok_or_else(|| {
                ApiError::invalid(
                    "this API was not told what to advertise, so a join token would name no \
                 address a machine could reach. Start it with --advertise (or \
                 VELSTRA_ADVERTISE); on the appliance `velstra-cell-tls` writes it.",
                )
            })?;
        Ok(match flavour {
            JoinArtifact::File => join_file(name.id(), &self.inner.placement.cell, &join),
            JoinArtifact::CloudInit => cloud_config(name.id(), &join),
        })
    }

    /// Cut an install medium for one machine: the installer ISO a release
    /// holds, with this node's join file on its tail — one download, one
    /// stick, no typing. See `velstra_cloud_wire::join::trailer`.
    ///
    /// Answers with a link and not with the bytes, because two gigabytes are
    /// not a thing to hand a `fetch()` that will hold them in a browser's
    /// memory to make a download of. The link is a one-time ticket that
    /// `GET /api/v1/media/<ticket>` collects without a token, the way a console
    /// ticket is — minted here on this person's authority, spent once, gone in
    /// ten minutes. Minted, because it carries a credential: the join file is
    /// `:joinFile`'s, and this is audited as that is.
    pub async fn install_medium(
        &self,
        name: &ResourceName,
        ask: &Value,
        who: &Identity,
    ) -> ApiResult<Value> {
        use velstra_cloud_model::release::{ReleaseSpec, ReleaseStatus};

        places::one_of("nodes", name)?;
        // Authorised before anything about releases is said: a caller who may
        // not cut a medium learns nothing about what the cell holds.
        self.authorize_for(who, Verb::Write, name, "nodes").await?;
        self.get(name, who).await?;
        let Some(dir) = self.inner.releases_dir.clone() else {
            return Err(ApiError::new(
                Code::FailedPrecondition,
                "this API keeps no releases: start it with --releases-dir (VELSTRA_RELEASES_DIR). \
                 The appliance and the package point it at /var/lib/velstra/releases.",
            ));
        };
        let releases: Vec<Resource<ReleaseSpec, ReleaseStatus>> =
            self.typed_list("", "releases").await?;
        let asked = ask
            .get("release")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|r| !r.is_empty());
        let release = match asked {
            Some(named) => releases
                .iter()
                .find(|r| r.meta.name.to_string() == named || r.meta.name.id() == named)
                .ok_or_else(|| ApiError::not_found(format!("release {named}")))?,
            // Left to the cell: the newest release whose installer is here.
            None => releases
                .iter()
                .filter(|r| r.status.installer.as_ref().is_some_and(|a| a.fetched))
                .max_by_key(|r| r.meta.created_at)
                .ok_or_else(|| {
                    ApiError::new(
                        Code::FailedPrecondition,
                        "no release on this cell holds an installer yet. Add one under Releases — \
                         the channel a published version was downloaded from — and cut the medium \
                         once it is ready.",
                    )
                })?,
        };
        let installer = release
            .status
            .installer
            .as_ref()
            .filter(|a| a.fetched)
            .ok_or_else(|| {
                ApiError::new(
                    Code::FailedPrecondition,
                    match &release.status.installer {
                        None => format!(
                            "{} names no installer; a medium is cut from the installer ISO a \
                             release publishes",
                            release.meta.name
                        ),
                        Some(_) => format!(
                            "{} holds no installer yet: {}",
                            release.meta.name,
                            release.status.not_ready_because()
                        ),
                    },
                )
            })?;
        let iso = dir.join(release.meta.name.id()).join(&installer.file);
        let size = tokio::fs::metadata(&iso)
            .await
            .map_err(|e| {
                ApiError::new(
                    Code::FailedPrecondition,
                    format!(
                        "{} is recorded as fetched and is not on this disk ({e}); delete the \
                         release and add it again",
                        installer.file
                    ),
                )
            })?
            .len();
        // The join file exactly as `:joinFile` hands it out: authorised the
        // same way, minted the same way.
        let text = self.join_artifact(name, JoinArtifact::File, who).await?;
        let trailer = velstra_cloud_wire::join::trailer(&text);
        let now = Timestamp::now();
        let ticket = uuid::Uuid::new_v4().to_string();
        let filename = format!(
            "velstra-cloud-installer_{}_{}.iso",
            release.status.version,
            name.id()
        );
        let expires = Timestamp(now.0 + MEDIUM_TTL_MS);
        let total = size + trailer.len() as u64;
        {
            let mut media = self.inner.media.lock().unwrap();
            media.retain(|_, m| m.expires > now);
            media.insert(
                velstra_cloud_model::console::sha256_hex(&ticket),
                Medium {
                    filename: filename.clone(),
                    iso,
                    size: total,
                    trailer,
                    expires,
                },
            );
        }
        self.record_change(who, "installMedium", name).await;
        Ok(json!({
            "url": format!("/api/v1/media/{ticket}"),
            "filename": filename,
            "release": release.meta.name.to_string(),
            "version": release.status.version,
            "size": total,
            "expiresAt": expires.0,
        }))
    }

    /// Collect a cut medium, once. Nothing under that ticket afterwards.
    pub fn take_medium(&self, ticket: &str) -> Option<Medium> {
        let now = Timestamp::now();
        let mut media = self.inner.media.lock().unwrap();
        media.retain(|_, m| m.expires > now);
        media.remove(&velstra_cloud_model::console::sha256_hex(ticket))
    }

    /// Where a release's file is on this disk, for a node fetching what it was
    /// told to run, or an operator.
    ///
    /// Only a file the release's own status names, and only once it is
    /// recorded as fetched — so what is served is what was verified, and a
    /// name is never a path.
    pub async fn release_file(
        &self,
        release: &str,
        file: &str,
        who: &Identity,
    ) -> ApiResult<std::path::PathBuf> {
        use velstra_cloud_model::release::{ReleaseSpec, ReleaseStatus, safe_file_name};

        let agent = who
            .scopes
            .iter()
            .any(|s| s.starts_with(crate::sessions::AGENT_SCOPE_PREFIX));
        if !agent && !self.is_operator(who) {
            return Err(ApiError::forbidden(
                "a release's files are for the cell's machines and its operators",
            ));
        }
        if !safe_file_name(file) {
            return Err(ApiError::invalid(
                "that is not the name of a file in a release",
            ));
        }
        let Some(dir) = self.inner.releases_dir.clone() else {
            return Err(ApiError::new(
                Code::FailedPrecondition,
                "this API keeps no releases: it was started without --releases-dir",
            ));
        };
        let releases: Vec<Resource<ReleaseSpec, ReleaseStatus>> =
            self.typed_list("", "releases").await?;
        let found = releases
            .iter()
            .find(|r| r.meta.name.id() == release)
            .ok_or_else(|| ApiError::not_found(format!("releases/{release}")))?;
        let named = found
            .status
            .artefacts()
            .into_iter()
            .any(|(_, a)| a.file == file && a.fetched);
        if !named {
            return Err(ApiError::not_found(format!(
                "releases/{release} holds no verified file called {file}"
            )));
        }
        Ok(dir.join(release).join(file))
    }

    pub async fn issue_credential(
        &self,
        name: &ResourceName,
        ask: &Value,
        who: &Identity,
    ) -> ApiResult<Value> {
        let kind = name.collection();
        if kind != "nodes" && kind != "pools" {
            return Err(ApiError::invalid(format!(
                "only a node or a pool has an agent credential, and {name} is a {kind}"
            )));
        }
        let agent = places::of_the_cell(kind, name)?;
        // `Write`, the verb that brings machines into existence, not `Operate`.
        // Somebody who may run the estate may not hand out the credential a
        // machine speaks with — a token given to whoever can start a guest is a
        // token given to most of the cell.
        self.authorize_for(who, Verb::Write, name, kind).await?;
        // It has to exist. Minting against a name nobody registered would write
        // a credential for a machine the cell has never heard of, and it would
        // authenticate.
        self.get(name, who).await?;
        // Two optional things the caller may say about the credential they are
        // asking for: what it is for, and when it should stop working. Both
        // exist because issuing is additive — an operator ends up with several
        // and has to be able to tell them apart, and the one handed to somebody
        // outside is the one that should have an end.
        let purpose = ask
            .get("purpose")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_string();
        // `expires_at`, not `expiresAt`. Every body reaching this crate has been
        // through `from_wire`, which is what turns the spelling a client sends
        // into the spelling the stored form uses — so the camel read here was a
        // read of a key that is never present. An `expiresAt` a caller sent was
        // accepted, ignored, and the credential issued with no end at all,
        // including the end date already in the past that the contract promises
        // to refuse by name. Found while wiring enrolment, which reads a body
        // the same way.
        let expires_at = match ask.get("expires_at") {
            None | Some(Value::Null) => None,
            Some(raw) => Some(velstra_cloud_model::meta::Timestamp(
                raw.as_u64().ok_or_else(|| {
                    ApiError::invalid("expiresAt is a time in milliseconds").at("expiresAt")
                })?,
            )),
        };
        if let Some(end) = expires_at
            && end.0 <= Timestamp::now().0
        {
            return Err(ApiError::invalid(
                "that end date has already passed, so the credential would be refused the first                  time it was presented",
            )
            .at("expiresAt"));
        }
        let mut body = Map::new();
        body.insert("target".into(), Value::String(name.to_string()));
        let agent_kind = if kind == "nodes" {
            velstra_cloud_model::identity::AgentKind::Node
        } else {
            velstra_cloud_model::identity::AgentKind::Pool
        };
        let token = self
            .inner
            .identity
            .mint_agent_credential_for(&agent, agent_kind, expires_at, &purpose)
            .await?;
        let field = if kind == "nodes" {
            "nodeToken"
        } else {
            "poolToken"
        };
        let join = if kind == "nodes" {
            self.join_token(name.id(), Some(&token), None)
        } else {
            self.join_token(name.id(), None, Some((name.id(), &token)))
        };
        body.insert(field.into(), Value::String(token));
        if let Some(join) = join {
            body.insert("joinToken".into(), Value::String(join));
        }
        // No `operation`: nothing converges here. A create answers with one
        // because the object it made has not settled yet; a credential is
        // finished the moment it is in the answer, and a field naming an
        // operation nobody will ever finish is a field a client waits on.
        Ok(Value::Object(body))
    }

    /// Change a `spec`, and nothing else a client does not own.
    pub async fn patch(
        &self,
        name: &ResourceName,
        body: &Value,
        expect: Option<Revision>,
        who: &Identity,
    ) -> ApiResult<Changed> {
        self.may_write_now(who)?;
        self.inner
            .turns
            .judged(|| self.patch_once(name, body, expect, who))
            .await
    }

    /// One attempt at a change, judged against the cell as it is now.
    async fn patch_once(
        &self,
        name: &ResourceName,
        body: &Value,
        expect: Option<Revision>,
        who: &Identity,
    ) -> ApiResult<Changed> {
        let mut admission = velstra_cloud_store::Admission::read(
            self.inner.store.as_ref(),
            &self.inner.placement.cell,
        )
        .await?;
        // Changing who else may is a different permission from changing
        // anything else, or an editor is an admin one request later.
        let verb = if body
            .get("spec")
            .and_then(|spec| spec.get("bindings"))
            .is_some()
        {
            Verb::Administer
        } else {
            // A change to something that already exists. Creating and deleting
            // are `Write`; this is the rung below, so somebody who keeps an
            // estate running can start, stop and resize without also being able
            // to take a machine away.
            Verb::Operate
        };
        self.authorize(who, verb, name).await?;
        places::made_by_clients(name.collection())?;
        let collection = self.collection(name.collection())?;
        // Every rule below asks for a field by its name, so first of all the
        // document has the shape in which a field has one.
        refuse_unwritable(body)?;
        if let Some(sent) = body.get("spec") {
            self.refuse_a_machine(name.collection(), sent, who)?;
        }
        if let Some(sent) = body.get("spec")
            && let Some(stored) = collection.get(&name.to_string()).await?
        {
            collection.check_shape(&stored["spec"], sent)?;
        }
        // A field nobody has is a change that will not happen, and answering
        // `200` to one is agreeing to something that will not be done.
        if let Some(sent) = body.get("spec") {
            collection.check_known(sent)?;
        }
        // After `authorize`, so a caller who may not touch the object at all
        // learns nothing extra.
        let spec = match body.get("spec").cloned() {
            Some(spec) => Some(self.judge_the_fields_of_a_change(name, spec, who).await?),
            None => None,
        };
        let mut patch = Patch {
            spec,
            labels: body.get("meta").and_then(|m| m.get("labels")).cloned(),
            status: None,
        };
        if let Some(spec) = &mut patch.spec {
            if name.collection() == "bgp-peers" && spec.get("node").is_some() {
                self.refuse_a_bgp_peer_on_non_gateway(spec).await?;
            }
            if name.collection() == "folders" || name.collection() == "projects" {
                settle_parent(spec);
            }
            // Before the references are judged, for the same reason the create
            // path settles a family first: `families/debian-13` is not a
            // resource anybody is authorised on, and judged raw it answered a
            // customer editing their own guest with "this is a cell-wide
            // resource; only a cell operator may touch it".
            if name.collection() == "instances" {
                self.refuse_an_image_change(name, spec).await?;
            }
            crate::refs::check(name.collection(), spec)?;
            self.authorize_references(
                who,
                name.collection(),
                spec,
                governing_project(name).as_deref(),
            )
            .await?;
            self.refuse_a_stranger(name, spec).await?;
            self.require_schedule_source(name, spec).await?;
            if name.collection() == "backup-schedules"
                && (spec.get("volume").is_some() || spec.get("target").is_some())
            {
                let stored = self.get(name, who).await?;
                let mut combined = stored["spec"].clone();
                merge(&mut combined, spec);
                collection.check_spec(&combined)?;
                self.settle_backup_schedule(&mut combined).await?;
                spec["target"] = combined["target"].clone();
            }
            if name.collection() == "subnets" && spec.get("network").is_some() {
                self.require_subnet_network(name, spec).await?;
            }
            // Only when this change carries it. A patch carries what it changes,
            // so a project stored before folders existed — with the
            // `organizations/o1` the field's own documentation used to promise —
            // stays editable in every other respect. Moving it is a decision;
            // renaming it is not the moment to make somebody make one.
            if (name.collection() == "folders" || name.collection() == "projects")
                && spec.get("parent").is_some()
            {
                self.refuse_a_parent_that_cannot_be_one(name.collection(), name, spec)
                    .await?;
            }
            self.refuse_a_role_nobody_defined(spec).await?;
            if spec.get("bindings").is_some() {
                // Against what is stored, so a save is judged on the members it
                // adds and not on the ones it inherited.
                let stored: Value = self.get(name, who).await?;
                self.refuse_a_member_nobody_knows(Some(&stored["spec"]), spec)
                    .await?;
            }
            check_rules(name.collection(), spec, Document::Part)?;
            if name.collection() == "load-balancers" {
                self.refuse_draining_that_is_not_a_member(name, spec)
                    .await?;
            }
            if name.collection() == "volumes" {
                self.refuse_a_new_source(name, spec).await?;
                self.refuse_a_moved_pool(name, spec).await?;
                self.refuse_a_smaller_volume(name, spec).await?;
            }
            if name.collection() == "snapshots"
                && let Some(asked) = spec.get("schedule_uid")
            {
                let stored: velstra_cloud_model::resources::Snapshot = self.typed(name).await?;
                if *asked != json!(stored.spec.schedule_uid) {
                    return Err(ApiError::invalid(
                        "Snapshot schedule ownership is immutable and assigned by the schedule controller.",
                    )
                    .at("spec.scheduleUid"));
                }
            }
            if name.collection() == "ceph-clusters" {
                self.refuse_a_disk_that_is_not_free(spec).await?;
            }
            if name.collection() == "images" {
                // A patch may restate the digest and may not change it, so the
                // signature is judged over this image's one digest — the stored
                // one when the patch is silent, which is the ordinary case.
                //
                // It used to say "every image patch restates the digest", which
                // was not true of anything: no rule required it and none
                // refused a *different* one, so a patch could point a name
                // every guest already carries at other bytes and leave
                // `spec.signature` standing over a digest nobody signed.
                self.refuse_a_new_digest(name, spec).await?;
                let digest = match spec.get("digest").and_then(Value::as_str) {
                    Some(d) => Some(d.to_string()),
                    None => {
                        let stored: Option<velstra_cloud_model::resources::Image> =
                            self.typed(name).await.ok();
                        stored.map(|i| i.spec.digest)
                    }
                };
                self.judge_image_signature(spec, digest.as_deref())?;
                self.refuse_to_share_with_everybody(name, spec, who).await?;
                self.refuse_a_replacement_that_is_not_an_image(spec).await?;
            }
            if name.collection() == "instances" {
                // A resize is either the next size on the menu or a hand-typed
                // number, and the two must not blur: a patch that names a
                // flavor gets that flavor's numbers, and a patch that types a
                // size takes the name off — a guest labelled m1-small with
                // somebody else's numbers inside would be a label, not a size.
                let picks_one = spec
                    .get("flavor")
                    .and_then(Value::as_str)
                    .is_some_and(|flavor| !flavor.is_empty());
                self.settle_flavor(spec).await?;
                if picks_one {
                    // The flavor's disk is a number this patch now carries, and
                    // it goes through the same door a typed one does. Before
                    // this the shrink check ran first and saw no disk in the
                    // patch, so picking the next size *down* the menu shrank a
                    // root disk that a typed number would have been refused
                    // for — the menu was a way round the one rule that
                    // protects bytes.
                    self.refuse_a_smaller_disk(name, spec, who)
                        .await
                        .map_err(|e| {
                            let picked = spec
                                .get("flavor")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string();
                            ApiError::new(
                                e.code,
                                format!(
                                    "{picked} comes with a smaller root disk than this guest has, \
                                 and a disk is not shrunk: {}",
                                    e.message
                                ),
                            )
                            .at("spec.flavor")
                        })?;
                } else if self.is_another_size(name, spec).await? {
                    self.refuse_a_hand_sized_guest_without_leave(
                        spec,
                        governing_project(name).as_deref(),
                        who,
                    )
                    .await?;
                    spec["flavor"] = Value::Null;
                    self.refuse_a_smaller_disk(name, spec, who).await?;
                }
            }
            if name.collection() == "instances" {
                refuse_an_unknown_machine_type(spec)?;
                self.refuse_hardware_added_without_leave(name, spec, who)
                    .await?;
            }
            // The same rule on the way in as on creation: a port handed to a
            // second guest by an edit is the same silent failure as one handed
            // to it at birth.
            if name.collection() == "instances" && spec.get("ports").is_some() {
                // The node can program a new tap while a VM is running, but
                // QEMU does not hot-plug that NIC. A guest requested to run
                // can also boot between this check and the edit, before its
                // observed state says Running. Require an observed stop and
                // a stopped desired state before changing the port list.
                let current: Instance = self.typed(name).await?;
                let requested: Vec<String> = serde_json::from_value(spec["ports"].clone())?;
                if requested != current.spec.ports
                    && (current.spec.desired_state
                        != velstra_cloud_model::resources::DesiredState::Stopped
                        || current.status.state
                            != velstra_cloud_model::resources::InstanceState::Stopped)
                {
                    return Err(ApiError::new(
                        Code::FailedPrecondition,
                        "Stop the instance and wait until it reports Stopped before changing its network ports. Start it again to attach the new interface.",
                    )
                    .at("spec.ports"));
                }
                self.refuse_a_port_two_guests_would_share(name, spec)
                    .await?;
            }
            // The same rule on the way in as on creation. Merged onto what is
            // stored, because a patch that moves only the address still has to
            // be judged against the subnet the object already names.
            if matches!(
                name.collection(),
                "ports" | "floatingips" | "load-balancers"
            ) {
                let stored: Value = self.get(name, who).await?;
                let mut merged = stored["spec"].clone();
                merge(&mut merged, spec);
                let range = self
                    .refuse_an_address_this_subnet_cannot_give(name, &merged)
                    .await?;
                // A pin that moves — to another address, or into another
                // subnet — takes its turn on the range; one that stays where it
                // was gives nothing out, and waiting in line behind every
                // allocation in the subnet would only turn an unrelated edit
                // into a conflict.
                let field = if name.collection() == "load-balancers" {
                    "vip"
                } else {
                    "address"
                };
                let moved = ["subnet", field]
                    .iter()
                    .any(|f| merged.get(f) != stored["spec"].get(f));
                if moved && let Some(range) = range {
                    admission = admission.and(range);
                }
            }
            // `cpu_baseline`, not `cpuBaseline`: the body was converted out of
            // its wire spelling before it got here.
            if name.collection() == "floatingips" {
                let stored: Value = self.get(name, who).await?;
                let mut merged = stored["spec"].clone();
                merge(&mut merged, spec);
                self.refuse_an_address_that_reaches_nothing(name, &merged)
                    .await?;
            }
            if name.collection() == "ports" {
                self.refuse_another_mac(name, spec).await?;
            }
            if name.collection() == "subnets" {
                self.refuse_a_prefix_of_the_cell(name, spec, who).await?;
            }
            // Every network patch, not only one that touches `external`. The
            // narrower condition was a gap the moment a second operator-only
            // field arrived: a patch setting `host_bridge` alone walked past the
            // check that exists to stop exactly that. A rule that names the
            // fields it guards has to be edited every time one is added, and the
            // edit is the part that gets forgotten.
            if name.collection() == "networks" {
                self.refuse_another_number(name, spec).await?;
                self.refuse_a_bridge_this_project_was_not_given(
                    spec,
                    governing_project(name).as_deref(),
                    who,
                )
                .await?;
            }
            if name.collection() == "maintenance-windows" {
                // Merged onto what is stored, because a change that moves only
                // the start time must still be judged as the whole window it
                // leaves behind.
                let stored: Value = self.get(name, who).await?;
                let mut merged = stored["spec"].clone();
                merge(&mut merged, spec);
                self.refuse_a_window_that_would_do_nothing(name, &merged)
                    .await?;
            }
            if name.collection() == "image-sources" {
                // A partial edit must be judged as the source it would leave
                // behind. Create checks this trust boundary, but a patch used
                // to replace the checksum URL with HTTP without any check.
                let stored: Value = self.get(name, who).await?;
                let mut merged = stored["spec"].clone();
                merge(&mut merged, spec);
                refuse_an_unusable_image_source(&merged)?;
            }
            // After the shape is settled, never before: quota reads the spec as
            // its real type, and asking first means a mistyped field is
            // reported as a failed parse with no field named rather than as the
            // field it was.
            self.check_quota_after_this_change(name, spec).await?;
            if name.collection() == "nodes" && spec.get("vcpu_overcommit").is_some() {
                refuse_an_unusable_overcommit(spec)?;
            }
            if name.collection() == "nodes" && spec.get("cpu_baseline").is_some() {
                self.refuse_a_baseline_this_node_cannot_present(name, spec, who)
                    .await?;
            }
            // A change may move an attachment's node — after a migration, to
            // agree with the instance again — but never away from it.
            if name.collection() == "attachments" && spec.get("node").is_some() {
                let stored: Value = self.get(name, who).await?;
                let instance = stored["spec"]["instance"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string();
                self.settle_node(spec, Some(&instance)).await?;
            }
            // Once more on what is written: names were filled in since.
            self.refuse_a_stranger(name, spec).await?;
        }
        if patch.is_empty() {
            return Err(ApiError::invalid(
                "a change has to carry a spec, or labels; there is nothing else a client may write",
            )
            .at("spec"));
        }
        // Approving a machine records who did it — in the same write as the
        // flag, with the identity in hand. It used to be a second write after
        // the first had succeeded, and a machine polling for its credential
        // landed between the two: approved, with nobody recorded, and refused
        // in words that told the operator to press Approve again. That was
        // the error on the installer's screen the moment after Let it in. One
        // revision now, so there is no between.
        //
        // In the status rather than the spec: the status is the platform's to
        // write, so nothing a caller sends can set this, and `claim` mints the
        // node's credential as this person. That is what makes "the machine
        // registered itself" untrue — it registered on the recorded authority
        // of somebody who may already create nodes, once, for the node they
        // named. Without it the claim would need either a privilege of its own
        // or a service identity, and both are new trust nobody would ever
        // question again.
        if name.collection() == "enrollments" {
            patch.status = self.approver_stamp(name, &patch, who).await?;
        }
        if name.collection() == "images" {
            patch.status = self.verified_again(name, &patch, who).await?;
        }
        let mut document = collection
            .patch_admitted(&name.to_string(), &patch, expect, admission)
            .await?;
        self.record_change(who, "update", name).await;
        self.answer(&mut document, &mut Scratch::default())
            .await
            .map_err(|e| half_done::changed_unread(e, name))?;
        // A change to the spec is work somebody has asked for and nobody has
        // done yet — the same thing a create is, and until now only a create
        // said so. Resizing a guest, moving an attachment, taking a member out
        // of a pool: each is minutes of reconciling with no handle to follow,
        // and the only trace was an audit line saying who asked.
        //
        // Not for a labels-only change: nothing reconciles a label, so an
        // operation for one would be an object that is finished before it is
        // written.
        let operation = if patch.spec.is_some() {
            let generation = document["meta"]["generation"].as_u64().unwrap_or(0);
            self.mint_operation(name, generation, "update", who)
                .await
                .ok()
                .and_then(|op| op["meta"]["name"].as_str().map(str::to_string))
        } else {
            None
        };
        Ok(Changed {
            resource: document,
            operation,
        })
    }

    /// What an image's status says from the moment its bytes are others.
    ///
    /// In the same write as the change. The condition was about what the image
    /// said before, and is read by whoever makes something from it.
    async fn verified_again(
        &self,
        name: &ResourceName,
        patch: &Patch,
        who: &Identity,
    ) -> ApiResult<Option<Value>> {
        let Some(changed) = &patch.spec else {
            return Ok(None);
        };
        let stored: velstra_cloud_model::resources::Image = self.typed(name).await?;
        let before = &stored.spec.source_url;
        refuse_a_local_source_from_a_tenant(Some(changed), Some(before), self.is_operator(who))?;
        let mut merged = serde_json::to_value(&stored.spec)
            .map_err(|e| ApiError::invalid(e.to_string()).at("spec"))?;
        merge(&mut merged, changed);
        // One that does not parse is refused by the write itself, with the field.
        let Ok(spec) = serde_json::from_value::<ImageSpec>(merged) else {
            return Ok(None);
        };
        if stored.status.covers(&spec) || stored.spec.names_the_same_bytes_as(&spec) {
            return Ok(None);
        }
        let mut conditions = stored.status.conditions.clone();
        set_condition(
            &mut conditions,
            Condition::new(
                "Ready",
                ConditionStatus::Unknown,
                "Verifying",
                "the image was changed, and its bytes are verified again",
                stored.meta.generation + 1,
            ),
        );
        Ok(Some(json!({ "conditions": conditions })))
    }

    /// Who is approving, as the stamp the write carries — or nothing, when
    /// this change is not an approval or the row already names its approver.
    ///
    /// Written once. A second approval by somebody else does not rewrite the
    /// authority the machine will register under — the first person to say
    /// yes is who said it. So a row approved by a build that lost the
    /// recording, and approved again, takes the second person: the first was
    /// never written down, and `claim` says so and asks for exactly this.
    async fn approver_stamp(
        &self,
        name: &ResourceName,
        patch: &Patch,
        who: &Identity,
    ) -> ApiResult<Option<Value>> {
        let approving = patch
            .spec
            .as_ref()
            .and_then(|spec| spec.get("approved"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if !approving {
            return Ok(None);
        }
        let stored = self
            .collection("enrollments")?
            .get(&name.to_string())
            .await?;
        let recorded = stored
            .as_ref()
            .and_then(|row| row["status"]["approved_by"].as_str())
            .map(str::trim)
            .unwrap_or_default();
        if !recorded.is_empty() {
            return Ok(None);
        }
        Ok(Some(json!({
            "approved_by": who.subject,
            "phase": velstra_cloud_model::enrollment::EnrollmentPhase::Approved,
        })))
    }

    /// Report the status of an object, as the node agent that owns it.
    ///
    /// This is the write half of `--api` mode, and the reason a node token is a
    /// trust boundary rather than a shared operator key. Only a caller that
    /// authenticated with a per-node token may reach it, and only for an object
    /// that token's node owns or was assigned — but neither of those checks lives
    /// here. The caller being an *agent at all* is the gate this function keeps;
    /// **which** objects it may write is [`velstra_cloud_model::access::judge`]'s,
    /// applied inside `store.update` exactly as it is for a direct-store report,
    /// so there is one answer to "may this node write this status" and it is not
    /// re-derived on the API path.
    ///
    /// A caller who is not a node agent — a person, an operator, a service
    /// account — has no agent scope and is refused here, because status is not a
    /// thing any of them writes: it is the agent's half, and the API does not get
    /// to be more permissive than the store.
    pub async fn report_status(
        &self,
        name: &ResourceName,
        body: &Value,
        expect: Option<Revision>,
        who: &Identity,
    ) -> ApiResult<Value> {
        let Some(node) = crate::sessions::agent_node(who) else {
            return Err(ApiError::forbidden(
                "status is written by the node agent that owns the object; this token is not a \
                 node agent",
            ));
        };
        let Some(status) = body.get("status") else {
            return Err(ApiError::invalid("a status report carries a status").at("status"));
        };
        crate::shape::an_object(Some(status), "status")?;
        places::in_place(name)?;
        let collection = self.collection(name.collection())?;
        let writer = velstra_cloud_model::Writer::agent(node);
        let document = collection
            .report_status(&name.to_string(), status, expect, &writer)
            .await?;
        // Raw, not decorated: the caller here is an agent by definition, and
        // the computed answers are presentation for people — see `Gate::Machine`.
        Ok(document)
    }

    /// Ask for a deletion. Two-phase and visible: the object stays readable,
    /// carrying its `deletedAt` and its finalizers, until the last holder lets
    /// go.
    pub async fn delete(
        &self,
        name: &ResourceName,
        expect: Option<Revision>,
        who: &Identity,
    ) -> ApiResult<Deleted> {
        self.delete_unless_held(name, expect, who, false).await
    }

    /// Take away an object nobody can read although others that cannot be read
    /// either may name it.
    ///
    /// For a cell operator, who can look into the store and at the machines. What
    /// can be read and names it still keeps it: that is known, and can be changed.
    pub async fn force_delete(&self, name: &ResourceName, who: &Identity) -> ApiResult<Deleted> {
        if !self.is_operator(who) {
            return Err(ApiError::forbidden(
                "only an operator of this cell can force a delete",
            ));
        }
        self.delete_unless_held(name, None, who, true).await
    }

    async fn delete_unless_held(
        &self,
        name: &ResourceName,
        expect: Option<Revision>,
        who: &Identity,
        forced: bool,
    ) -> ApiResult<Deleted> {
        self.may_write_now(who)?;
        places::in_place(name)?;
        self.authorize(who, Verb::Write, name).await?;
        places::cleared_by_clients(name.collection())?;
        // Asked before anything is written down. Deleting an object something
        // still names does not fail loudly anywhere: the reference simply stops
        // resolving, and whoever finds out is an agent that cannot program a
        // port, or a guest with no image, at a moment nobody connects to this
        // request.
        let unread = self.is_unreadable(name).await?;
        if forced && !unread {
            let kind = self.collection(name.collection())?;
            if kind.get(&name.to_string()).await?.is_none() {
                return Err(ApiError::not_found(name));
            }
            return Err(ApiError::new(
                Code::FailedPrecondition,
                format!("{name} can be read, so its delete is not one to force"),
            ));
        }
        let Holders { known, possible } = self.holders(name, unread).await?;
        // Force helps where nothing that can be read stands in the way.
        let force_would_do = unread && known.is_empty();
        let mut held_by = known;
        if !forced {
            let unreadable = possible.iter();
            held_by.extend(unreadable.map(|name| format!("{name} (which cannot be read)")));
        }
        if !held_by.is_empty() {
            let way_out = match force_would_do {
                true => {
                    " An operator of the cell can force the delete of an object that cannot be \
                     read."
                }
                false => "",
            };
            return Err(ApiError::new(
                Code::FailedPrecondition,
                format!(
                    "{name} is still named by {}{}. Delete those first, or change what they \
                     point at.{way_out}",
                    held_by
                        .iter()
                        .take(5)
                        .cloned()
                        .collect::<Vec<_>>()
                        .join(", "),
                    if held_by.len() > 5 {
                        format!(" and {} more", held_by.len() - 5)
                    } else {
                        String::new()
                    }
                ),
            ));
        }
        let collection = self.collection(name.collection())?;
        let deleted = match collection.delete(&name.to_string(), expect).await {
            // Gone already, and perhaps by a delete that could not take the
            // password and the sessions with it. This one does.
            Err(e) if e.code == Code::NotFound && name.collection() == "users" => {
                let user = places::of_the_cell("users", name)?;
                self.inner.identity.forget(&user).await?;
                return Err(e);
            }
            deleted => deleted?,
        };
        let mut left = None;
        // A deleted user's password and live sessions go with them. Leaving
        // either behind would mean the account is gone from every listing and
        // still opens the door: the credential outlives its user, and a token
        // issued before the deletion keeps authenticating until it expires.
        //
        // After the delete, not before: an object that could not be deleted —
        // because something still names it, or because the revision moved — must
        // not have had its credential destroyed on the way to finding out.
        if let Some(user) = CellName::of("users", name) {
            self.unbind_everywhere(&user).await;
            if let Err(e) = self.inner.identity.forget(&user).await {
                tracing::error!(
                    user = user.id(),
                    "deleted the user but could not remove their credential or sessions: {e}"
                );
                left = Some(half_done::still_signed_in(e, name));
            }
        }
        // A deleted node's agent token goes with it, for the same reason a
        // deleted user's does: a token that outlived the node it speaks for is a
        // credential for an object that no longer exists, and the only honest
        // lifetime for it is the node's.
        // Nodes *and* pools. A pool's credential was never forgotten: the
        // branch named only nodes, and nothing anywhere checks that the agent
        // a credential speaks for still exists — so deleting a pool left a
        // working way into the cell, for ever, under the name of a machine
        // that was gone.
        let agent = CellName::of("nodes", name).or_else(|| CellName::of("pools", name));
        if let Some(agent) = agent {
            if let Err(e) = self.inner.identity.forget_node(&agent).await {
                tracing::error!(
                    agent = agent.id(),
                    kind = name.collection(),
                    "deleted the object but could not remove its agent credential: {e}"
                );
                left = Some(half_done::credential_left(e, name));
            }
        }
        // Recorded whether the object went now or is waiting on a finalizer:
        // both are "somebody asked for this to go", and that is the question
        // the line answers.
        let mut deleted = deleted;
        if forced {
            self.record_force(who, name, &possible).await;
            deleted.resource["passed_over"] = json!(possible);
        } else {
            self.record_change(who, "delete", name).await;
        }
        // The object is gone, and a way in that went with it may not be. That is
        // the half whoever deletes an account or a machine relies on.
        if let Some(left) = left {
            return Err(left);
        }
        // Same reason as a patch: a delete that is waiting on a finalizer is
        // work in progress, and "did my volume actually go" had no handle. An
        // object that went on the spot mints nothing — there is nothing left
        // to follow.
        if !deleted.gone {
            let generation = deleted.resource["meta"]["generation"].as_u64().unwrap_or(0);
            deleted.operation = self
                .mint_operation(name, generation, "delete", who)
                .await
                .ok()
                .and_then(|op| op["meta"]["name"].as_str().map(str::to_string));
        }
        Ok(deleted)
    }

    /// Note a forced delete, and every object that may still name what is gone:
    /// those are what somebody has to look at next.
    ///
    /// The log of the API names all of them. The audit line is read by whoever may
    /// read the target, so it names those of the target's project and counts the rest.
    async fn record_force(&self, who: &Identity, name: &ResourceName, passed_over: &[String]) {
        let past = passed_over.join(", ");
        tracing::warn!(object = %name, by = %who.subject, passed_over = %past, "an unreadable object was deleted by force");
        let of_the_project = name.project().map(|project| format!("projects/{project}/"));
        let (near, far): (Vec<&str>, Vec<&str>) = passed_over
            .iter()
            .map(String::as_str)
            .partition(|other| matches!(&of_the_project, Some(own) if other.starts_with(own)));
        let mut said = String::from("deleted it by force: it could not be read");
        if !near.is_empty() {
            said += &format!(
                ". These cannot be read either and may name it: {}",
                near.join(", ")
            );
        }
        if !far.is_empty() {
            said += &format!(
                ". Outside its project, {} that cannot be read may name it",
                far.len()
            );
        }
        self.record(
            velstra_cloud_model::audit::AuditKind::Changed,
            &who.subject,
            "force-delete",
            &name.to_string(),
            &said,
        )
        .await;
    }

    /// Whether this is stored and cannot be read.
    async fn is_unreadable(&self, name: &ResourceName) -> ApiResult<bool> {
        let found = self.collection(name.collection())?.list_accounted().await?;
        let name = name.to_string();
        Ok(found.unreadable.iter().any(|u| u.name == name))
    }

    /// Everything that still names `target`, and what may.
    ///
    /// `unread` is whether `target` itself cannot be read; see
    /// [`crate::refs::may_reference`].
    ///
    /// Read from the objects rather than from a reference count, for the reason
    /// every other total in this system is counted rather than tracked: a count
    /// that is incremented and decremented is wrong the first time either half
    /// is missed, and it fails in the direction that refuses a delete nobody can
    /// explain.
    ///
    /// A scan per delete, which is affordable precisely because a delete is rare
    /// and somebody is waiting for the answer — unlike a reconcile, which
    /// happens constantly and where the same shape was worth removing.
    async fn holders(&self, target: &ResourceName, unread: bool) -> ApiResult<Holders> {
        let wanted = target.to_string();
        let mut held_by = Vec::new();
        let mut possible = Vec::new();

        // A project holds everything under it. Nothing names a project as a
        // *reference*, so this is its own question — and the answer somebody
        // needs is "there are still machines in it", not "no such field".
        if target.collection() == "projects" {
            let prefix = format!("{wanted}/");
            for kind in COLLECTIONS {
                // A record is not a thing anybody holds. Counting operations
                // made a project undeletable the moment it was created, because
                // creating it produced one; counting usage readings made every
                // project undeletable an hour after that, and *that* one had no
                // way out at all — a usage record cannot be deleted through this
                // API on purpose, so the advice below ("delete those first") was
                // impossible to follow. Records outlive the project and go away
                // with their own retention, not with this.
                if kind == "projects" || velstra_cloud_model::reconcile::is_a_record(kind) {
                    continue;
                }
                let found = self.collection(kind)?.list_accounted().await?;
                for document in &found.documents {
                    if let Some(name) = joined(&document["meta"]["name"])
                        && name.starts_with(&prefix)
                    {
                        held_by.push(name);
                    }
                }
                // Its name says where it is, whatever else cannot be read.
                let unreadable = found.unreadable.into_iter().map(|u| u.name);
                held_by.extend(unreadable.filter(|name| name.starts_with(&prefix)));
            }
            return Ok(Holders {
                known: held_by,
                possible,
            });
        }

        for kind in crate::refs::REFERRING_KINDS {
            let found = self.collection(kind)?.list_accounted().await?;
            let minted_for = velstra_cloud_model::resources::MINTED_FOR;
            let unreadable = found.unreadable.into_iter().filter(|u| {
                u.name != wanted
                    && u.label(minted_for) != Some(wanted.as_str())
                    && crate::refs::may_reference(kind, u, target, unread)
            });
            possible.extend(unreadable.map(|u| u.name));
            for document in found.documents {
                let Some(name) = joined(&document["meta"]["name"]) else {
                    continue;
                };
                // An object does not hold itself, which matters for `projects`,
                // whose `parent` is a reference field.
                if name == wanted {
                    continue;
                }
                // An object the platform made *for* this one is not a reason to
                // keep it: deleting a guest is a deletion of its own disks'
                // attachments too, and the disk controller removes them.
                //
                // Without this, a machine with a disk could never be deleted at
                // all. `spec.volumes` exists so that nobody has to know
                // attachments are a thing — and the answer to
                //
                //   "…is still named by projects/p1/attachments/db-data.
                //    Delete those first, or change what they point at."
                //
                // is a step the customer was deliberately spared at the other
                // end. Found live, on the first machine created with a disk that
                // somebody then tried to delete.
                if document["meta"]["labels"][velstra_cloud_model::resources::MINTED_FOR].as_str()
                    == Some(wanted.as_str())
                {
                    continue;
                }
                let spec = document.get("spec").cloned().unwrap_or(Value::Null);
                if crate::refs::names_referenced(kind, &spec).contains(&wanted) {
                    held_by.push(name);
                }
            }
        }
        Ok(Holders {
            known: held_by,
            possible,
        })
    }

    // ---- watching ---------------------------------------------------------

    /// Changes to a collection, from a revision the caller chooses.
    ///
    /// Nothing here buffers. The store hands over a bounded channel and drops a
    /// watcher that stops reading; this stream is polled by whatever is writing
    /// to the client, so a client that stalls stops being read from, and the
    /// store lets it go rather than growing a queue in the one process that
    /// holds all the state. Falling behind costs a re-list, which every client
    /// of this API can do.
    pub fn watch(
        &self,
        parent: &str,
        kind: &str,
        from: Option<Revision>,
    ) -> ApiResult<impl Stream<Item = WatchEvent> + Send + use<>> {
        self.watch_filtered(parent, kind, from, Filter::none())
    }

    /// A watch as a *caller* may see it — the streaming half of
    /// [`Self::list_page_for`], and the same rule applied event by event.
    ///
    /// It did not exist, and neither transport asked for it: REST read the
    /// bearer token, gRPC called `self.who()`, and both then handed
    /// `watch_filtered` a parent and a kind with no identity attached. So
    /// `GET /api/v1/projects/{someone-else}/instances?watch=true` with any
    /// accepted token streamed another tenant's objects, and the same request
    /// with no parent streamed the whole cell. Every other entry point on this
    /// type authorises at the top; the watch was the one that never did.
    ///
    /// It survived because `tests/authz.rs` asks about `get`, `create`, `patch`,
    /// `delete` and `list`, and a watch is the one read whose answer arrives
    /// after the request that asked for it — so no test that only checks a
    /// return value would have noticed.
    ///
    /// The rule is not a new one: it is `list_page_for`'s, unchanged. A watch
    /// **under a parent** is authorised once, on the parent, because everything
    /// under a project is that project's. A **cell-wide** watch is gated per
    /// object, which is what a list under no parent already does — an operator
    /// sees the cell, and everybody else sees the objects they may read rather
    /// than a `403` that would leave them unable to find their own.
    pub async fn watch_for(
        &self,
        parent: &str,
        kind: &str,
        from: Option<Revision>,
        filter: Filter,
        who: &Identity,
    ) -> ApiResult<impl Stream<Item = WatchEvent> + Send + use<>> {
        let a_machine = crate::sessions::agent_node(who).is_some();
        // The same refusal the equivalent list gives, and for the same reason.
        // `GET /api/v1/nodes` answers "these are the cell's own, and reading
        // them is a cell operator's — this is not an empty list"; the same
        // request with `?watch=true` answered `200` and a stream that would
        // never carry anything. Two spellings of one read gave opposite
        // answers, and the silent one is the one that leaves somebody
        // debugging their client.
        let its_own_pass = a_machine && velstra_cloud_model::authz::a_node_reads_the_cells(kind);
        if parent.is_empty()
            && !self.is_operator(who)
            && !its_own_pass
            && velstra_cloud_model::authz::belongs_to_the_cell(kind)
        {
            return Err(ApiError::new(
                Code::PermissionDenied,
                format!(
                    "{kind} are the cell's own, and reading them is a cell operator's. \
                     This is not an empty stream: there may be plenty, and they are not yours."
                ),
            ));
        }
        let gate = if parent.is_empty() {
            // A cell-wide stream. An operator is asking about the cell on
            // purpose; anybody else is told about what they may read.
            if a_machine {
                Gate::Machine
            } else if self.is_operator(who) {
                Gate::Everything
            } else {
                Gate::Readable(who.clone())
            }
        } else {
            let name = ResourceName::parse(parent).map_err(ApiError::from)?;
            places::can_be_under(parent, kind)?;
            self.authorize_for(who, Verb::Read, &name, kind).await?;
            if a_machine {
                Gate::Machine
            } else {
                Gate::Everything
            }
        };
        let stream = self.watch_gated(parent, kind, from, filter, gate)?;
        // The same trimming a read gets, or the watch is the hole: the list
        // arrives redacted and the first event puts the machine name back on
        // the tenant's screen — which is exactly where it was seen.
        let api = self.clone();
        let who = who.clone();
        let kind = kind.to_string();
        Ok(stream.map(move |event| match event {
            WatchEvent::Put(mut document) => {
                api.redact_for(&who, &kind, &mut document);
                WatchEvent::Put(document)
            }
            delete => delete,
        }))
    }

    /// The same, for a caller that must not be sent every event in the cell.
    ///
    /// A `Put` that no longer passes the filter is dropped rather than turned
    /// into a synthetic delete. That is safe here and would not be everywhere:
    /// this platform's agents use a watch as a **wake-up** and re-read what they
    /// own on every pass, so an object that left a node disappears from that
    /// node's next list. An agent that treated the stream as its state would
    /// need the delete.
    ///
    /// **Unauthorised**, and only for callers inside the platform — a
    /// controller, a test, the cache. Anything reachable from the network wants
    /// [`Self::watch_for`].
    pub fn watch_filtered(
        &self,
        parent: &str,
        kind: &str,
        from: Option<Revision>,
        filter: Filter,
    ) -> ApiResult<impl Stream<Item = WatchEvent> + Send + use<>> {
        self.watch_gated(parent, kind, from, filter, Gate::Everything)
    }

    fn watch_gated(
        &self,
        parent: &str,
        kind: &str,
        from: Option<Revision>,
        filter: Filter,
        gate: Gate,
    ) -> ApiResult<impl Stream<Item = WatchEvent> + Send + use<>> {
        let collection = self.collection(kind)?;
        // A filtered watcher is a node agent, and there may be a thousand of
        // them. One store watch feeds all of them; without this the store has
        // one watcher per agent and every write is delivered once per agent.
        //
        // `from` is honoured either way. It used to be dropped when the cache
        // answered — a subscriber was told only what happened *next* — so a
        // write between an agent's list and its watch reached the agent on its
        // next periodic pass rather than now. The cache keeps recent history
        // and replays from `from`; a `from` older than that history is answered
        // with `RESYNC` straight away, never with a quiet "from now".
        let receiver = match self.served(kind, &filter) {
            Some(cache) => match cache.subscribe_from(from) {
                Ok(receiver) => Some(receiver),
                Err(Refused::TooOld { .. }) => None,
                Err(unavailable) => return Err(served::refused(unavailable)),
            },
            None => Some(collection.watch(from)),
        };
        // However the events end, the stream says so before it closes: a
        // closed subscription is the store's "list again", and a client that
        // is only told by the connection dropping cannot tell that from a
        // network hiccup after which watching on would be enough.
        let changes = match receiver {
            Some(receiver) => tokio_stream::wrappers::ReceiverStream::new(receiver)
                .map(Change::Event)
                .chain(futures::stream::once(std::future::ready(Change::Resync)))
                .boxed(),
            None => futures::stream::once(std::future::ready(Change::Resync)).boxed(),
        };
        let api = self.clone();
        let parent = parent.to_string();
        let kind = kind.to_string();
        Ok(changes.filter_map(move |change| {
            let api = api.clone();
            let collection = collection.clone();
            let parent = parent.clone();
            let kind = kind.clone();
            let filter = filter.clone();
            let gate = gate.clone();
            async move {
                match change {
                    Change::Event(event) => {
                        api.event(&collection, &parent, &kind, &filter, &gate, event)
                            .await
                    }
                    Change::Resync => Some(WatchEvent::Resync),
                }
            }
        }))
    }

    /// One store event, as this subscriber should see it — or nothing.
    ///
    /// The gate is `Readable` only for a cell-wide watch by somebody who is not
    /// an operator, and then it costs one permission check per event. That is the
    /// same price `list_gated` pays per object and for the same reason: the
    /// alternative is a stream that hands the cell to whoever asks.
    ///
    /// A **delete** is gated too. It carries a name and no document, which is
    /// all the check needs — and letting it through unchecked would tell one
    /// tenant the names of another's objects at the moment they are removed,
    /// which is the same oracle the refusals are worded to avoid.
    async fn event(
        &self,
        collection: &Arc<dyn Collection>,
        parent: &str,
        kind: &str,
        filter: &Filter,
        gate: &Gate,
        event: Event,
    ) -> Option<WatchEvent> {
        match event {
            Event::Put(entry) => {
                let mut document = collection.decode(&entry.value, entry.revision).ok()?;
                if !under(&document, parent) {
                    return None;
                }
                // Before the computed fields: those are the work, and doing it
                // for a subscriber who will not be sent the result is exactly
                // the cost this filter exists to remove.
                if !filter.admits(kind, &document) {
                    return None;
                }
                if let Gate::Readable(who) = gate {
                    let name = name_of(&document).and_then(|n| ResourceName::parse(&n).ok())?;
                    // `judge`, not `authorize` — the same choice the list path
                    // makes, for the same reason and with more force here.
                    //
                    // `authorize` is the *refusal* path: it records. Narrowing
                    // a stream is not refusing anybody anything, and a watch
                    // sees every write in the cell, so this wrote one audit
                    // record per event another tenant caused. The flood guard
                    // does not help — a record's id carries its target, so
                    // distinct objects never collide — and nothing expires an
                    // audit record. One subscriber, left open, filled the log
                    // at the rate the rest of the cell was working.
                    self.judge(who, Verb::Read, &name, kind).await.ok()?;
                }
                if !matches!(gate, Gate::Machine) {
                    self.answer(&mut document, &mut Scratch::default())
                        .await
                        .ok()?;
                }
                Some(WatchEvent::Put(document))
            }
            Event::Delete { key, revision } => {
                let (_, kind, name) = velstra_cloud_store::parse_key(&key)?;
                // One that was never served does not go either.
                velstra_cloud_model::place::check(kind, name).ok()?;
                if !parent.is_empty() && !name.starts_with(&format!("{parent}/")) {
                    return None;
                }
                if let Gate::Readable(who) = gate {
                    let parsed = ResourceName::parse(name).ok()?;
                    // The question, not the refusal. See the `Put` arm above.
                    self.judge(who, Verb::Read, &parsed, kind).await.ok()?;
                }
                Some(WatchEvent::Delete {
                    name: name.to_string(),
                    revision,
                })
            }
        }
    }

    // ---- placement --------------------------------------------------------

    /// Which ranges this guest brings and which each node already holds — the
    /// same reading the scheduler and the evacuation controller make, so the
    /// explain verbs and a migration's refusal cannot disagree with them.
    ///
    /// Read only when some node is its guests' first hop; on a cell with a
    /// fabric the answer cannot refuse anything.
    async fn footprint(
        &self,
        instance: &Instance,
        instances: &[Instance],
        nodes: &[Node],
    ) -> ApiResult<velstra_cloud_model::reconcile::Footprint> {
        if !nodes
            .iter()
            .any(|n| n.status.datapath == velstra_cloud_model::reconcile::LOCAL_NETWORK_DATAPATH)
        {
            return Ok(Default::default());
        }
        let ports: Vec<velstra_cloud_model::resources::Port> = self.typed_list("", "ports").await?;
        let subnets: Vec<velstra_cloud_model::resources::Subnet> =
            self.typed_list("", "subnets").await?;
        Ok(velstra_cloud_model::reconcile::Footprint::of(
            instance, instances, &ports, &subnets,
        ))
    }

    /// Why an instance is where it is, or why it is nowhere.
    ///
    /// The answer is computed from the same function the scheduler runs, on the
    /// state as it stands. An explain that consulted a separate copy of the
    /// rules would eventually disagree with the scheduler, and an operator
    /// would believe the wrong one.
    pub async fn explain_placement(&self, name: &ResourceName, who: &Identity) -> ApiResult<Value> {
        places::one_of("instances", name)?;
        self.authorize(who, Verb::Read, name).await?;
        // The sixth door. The other five were shut and this verb still answered
        // a tenant `"placed": "horst"` — found by pressing the button in the
        // tenant's own seat. Placement is a statement about the machine room,
        // and machines are invisible to a tenant through every window at once.
        if !self.is_operator(who) {
            return Err(ApiError::new(
                Code::PermissionDenied,
                "placement names the cell's machines, and those are a cell operator's to \
                 see. Whether the guest runs is on the instance itself.",
            ));
        }
        let instance: Instance = self.typed(name).await?;
        let nodes = self.nodes_with_promises().await?;
        let instances: Vec<Instance> = self.typed_list("", "instances").await?;

        // An anti-affinity group is occupied by whatever is already assigned —
        // read from the objects rather than from a table the scheduler keeps,
        // because a table drifts and this cannot.
        let occupied: Vec<(String, String)> = instances
            .iter()
            .filter(|other| other.meta.name != instance.meta.name)
            .filter(|other| other.meta.name.is_beside(&instance.meta.name))
            .filter_map(|other| {
                let group = other.spec.placement_policy.anti_affinity_group.clone()?;
                let node = other.spec.node.clone()?;
                Some((group, node))
            })
            .collect();

        // The cell's device classes, so that an instance asking for hardware
        // gets the same answer here as the scheduler will give it. Two
        // explanations that disagree would be worse than one that is late.
        let classes: std::collections::BTreeMap<String, velstra_cloud_model::pci::DeviceClassSpec> = {
            let all: Vec<velstra_cloud_model::resources::DeviceClass> = self
                .typed_list("", "device-classes")
                .await
                .unwrap_or_default();
            all.into_iter()
                .map(|c| (c.meta.name.id().to_string(), c.spec))
                .collect()
        };
        let closed = self.closed_nodes().await?;
        // The opposite ask, read the same way and from the same objects.
        let with_group: Vec<(String, String)> = instances
            .iter()
            .filter(|other| other.meta.name != instance.meta.name)
            .filter(|other| other.meta.name.is_beside(&instance.meta.name))
            .filter_map(|i| {
                Some((
                    i.spec.placement_policy.affinity_group.clone()?,
                    i.spec.node.clone()?,
                ))
            })
            .collect();
        let footprint = self.footprint(&instance, &instances, &nodes).await?;
        let (candidate, rejected) = match place(
            &instance,
            &nodes,
            &occupied,
            &with_group,
            &classes,
            &closed,
            velstra_cloud_model::meta::Timestamp::now(),
            &footprint,
        ) {
            Ok(node) => (Some(node), Vec::new()),
            Err(chain) => (None, chain),
        };
        let placed = instance.spec.node.clone().or(candidate);
        let rejected: Vec<Value> = rejected
            .iter()
            .map(|e| {
                let r = velstra_cloud_proto::v1::Rejection::from(e);
                json!({ "node": r.node, "why": r.why, "detail": r.detail })
            })
            .collect();
        Ok(json!({ "placed": placed, "rejected": rejected }))
    }

    // ---- operations -------------------------------------------------------

    /// Wait for an operation, up to `timeout`.
    ///
    /// Polling on the server rather than on the client, and bounded: waiting is
    /// an optimisation over asking again, never a promise that the answer will
    /// be `done`.
    pub async fn wait_operation(
        &self,
        name: &ResourceName,
        timeout: Duration,
        who: &Identity,
    ) -> ApiResult<Value> {
        places::one_of("operations", name)?;
        self.authorize(who, Verb::Read, name).await?;
        let deadline = tokio::time::Instant::now() + timeout.min(Duration::from_secs(60));
        loop {
            let document = self.get(name, who).await?;
            if document["status"]["done"].as_bool().unwrap_or(false)
                || tokio::time::Instant::now() >= deadline
            {
                return Ok(document);
            }
            tokio::time::sleep(Duration::from_millis(100).min(timeout)).await;
        }
    }

    /// Everything this API computes rather than stores, applied to an object on
    /// its way out.
    ///
    /// There are two, and they are the same idea twice: an operation's `done`
    /// and a migration's `Moved`. Both are judgements about *another* object, so
    /// storing either would create a second copy of a fact that can go stale —
    /// and a stale copy is worse than no copy, because an operator believes it
    /// and debugs the wrong thing. Computed on every read, they cannot disagree
    /// with the world.
    ///
    /// One function so that a read, a list, a change and a watch all answer
    /// alike: a console that learns about an object through a watch event must
    /// see what a `GET` would have told it.
    async fn answer(&self, document: &mut Value, scratch: &mut Scratch) -> ApiResult<()> {
        self.answer_operation(document).await?;
        self.answer_migration(document).await?;
        self.answer_security_group(document, scratch).await?;
        self.answer_port(document).await?;
        self.answer_subnet(document, scratch).await?;
        answer_instance(document);
        answer_node(document);
        self.answer_image(document, scratch).await?;
        references::answer(document);
        Ok(())
    }

    /// Fill in how full a subnet is, from the ports on it.
    ///
    /// The fifth of the same idea, and it arrived here by the same route as the
    /// others after a detour: it was first written as a controller that stored
    /// the numbers, which is a write on every subnet every time any port
    /// anywhere changes. Occupancy is an aggregate over ports, no writer owns
    /// it, and it is looked at by people far less often than it changes — so it
    /// is added up on the way out, where it cannot be stale and costs nothing
    /// when nobody asks.
    async fn answer_subnet(&self, document: &mut Value, scratch: &mut Scratch) -> ApiResult<()> {
        // Only a subnet has a cidr and a gateway.
        if document.get("spec").and_then(|s| s.get("cidr")).is_none()
            || document
                .get("spec")
                .and_then(|s| s.get("gateway"))
                .is_none()
        {
            return Ok(());
        }
        let Ok(subnet) =
            serde_json::from_value::<velstra_cloud_model::resources::Subnet>(document.clone())
        else {
            return Ok(());
        };
        let ports = scratch.ports(self).await?;
        // Floating addresses and load balancer VIPs come out of this same
        // range, so a count that saw only ports would tell an operator a full
        // subnet had room.
        let floating = scratch.floating(self).await?;
        let balancers = scratch.balancers(self).await?;
        let (allocated, available) =
            velstra_cloud_model::ipam::counts(&subnet, &ports, &floating, &balancers);
        document["status"]["allocated"] = json!(allocated);
        document["status"]["available"] = json!(available);
        Ok(())
    }

    /// Say whether a port is waiting on anybody, which for most of them is no.
    ///
    /// Nothing programs a port until a guest that names it runs on a node, so a
    /// port on no guest has no reporter at all — and a reader that calls that
    /// "not reported" puts a permanent entry on the attention list for an object
    /// nobody can act on. Found by signing in to a real cell: two of the first
    /// two entries were a free port and the operation that had created it.
    async fn answer_port(&self, document: &mut Value) -> ApiResult<()> {
        // Only a port has `spec.network` beside `status.programmed`.
        if document
            .get("status")
            .and_then(|s| s.get("programmed"))
            .is_none()
            || document
                .get("spec")
                .and_then(|s| s.get("network"))
                .is_none()
        {
            return Ok(());
        }
        let generation = document["meta"]["generation"].as_u64().unwrap_or(0);
        let node = document["status"]["node"].as_str().map(str::to_string);
        let programmed = document["status"]["programmed"].as_bool().unwrap_or(false);
        let condition =
            velstra_cloud_model::resources::port_condition(generation, node.as_deref(), programmed);
        let mut conditions: Vec<velstra_cloud_model::Condition> =
            serde_json::from_value(document["status"]["conditions"].clone()).unwrap_or_default();
        set_condition(&mut conditions, condition);
        document["status"]["conditions"] = json!(conditions);
        // A port nobody carries has been seen by everybody who is ever going to
        // see it, which is what `observedGeneration` is for.
        if node.is_none() {
            document["status"]["observed_generation"] = json!(generation);
        }
        Ok(())
    }

    /// Fill in whether a security group is in force, from the ports that use it.
    ///
    /// The fourth computed field, and for the same reason as the other three:
    /// nothing about a group is a fact any writer owns. A controller writing
    /// "applied" would be guessing, and a node writing it would be one of many
    /// writers on one field. What is true is on the ports — each says whether
    /// its own node has programmed it — so the answer is added up here, on read,
    /// and cannot disagree with the objects it is drawn from.
    async fn answer_security_group(
        &self,
        document: &mut Value,
        scratch: &mut Scratch,
    ) -> ApiResult<()> {
        // Only a security group has `spec.rules`.
        if document.get("spec").and_then(|s| s.get("rules")).is_none() {
            return Ok(());
        }
        let Some(name) = joined(&document["meta"]["name"]) else {
            return Ok(());
        };
        let generation = document["meta"]["generation"].as_u64().unwrap_or(0);
        let (carried, referenced) = self.ports_using(&name, scratch).await?;
        let project = ResourceName::parse(&name)
            .ok()
            .and_then(|name| name.parent());
        // The addresses in this group, so a node can expand a rule that names it
        // without reading every port in the cell to find out who is in it.
        // Computed here for the same reason as everything else on a group: no
        // writer owns it, and the ports are the only record of it.
        let ports = scratch.ports(self).await?;
        let specs: std::collections::BTreeMap<String, velstra_cloud_model::resources::PortSpec> =
            ports
                .iter()
                // A port of another project is in no group of this one.
                .filter(|p| p.meta.name.parent() == project)
                .map(|p| (p.meta.name.to_string(), p.spec.clone()))
                .collect();
        document["status"]["members"] =
            json!(velstra_cloud_model::security::members_in(&name, &specs));
        let condition = group_condition(generation, &carried, referenced);
        let mut conditions: Vec<velstra_cloud_model::Condition> =
            serde_json::from_value(document["status"]["conditions"].clone()).unwrap_or_default();
        set_condition(&mut conditions, condition);
        document["status"]["conditions"] = json!(conditions);
        // Observed at the generation the ports have caught up with, so a group
        // whose rules were just changed does not claim to be in force before any
        // port has re-read it.
        if carried.iter().all(|(_, programmed)| *programmed) {
            document["status"]["observed_generation"] = json!(generation);
        }
        Ok(())
    }

    /// The carried ports that name this group with whether each has it in
    /// force, and how many name it at all.
    async fn ports_using(
        &self,
        group: &str,
        scratch: &mut Scratch,
    ) -> ApiResult<(Vec<(String, bool)>, usize)> {
        let ports = scratch.ports(self).await?;
        let naming: Vec<_> = ports
            .iter()
            .filter(|port| port.spec.security_groups.iter().any(|g| g == group))
            .collect();
        let referenced = naming.len();
        let carried = naming
            .into_iter()
            // A port no node carries is not pending: nobody is expected to
            // program it. It still counts as a reference, so the answer can say
            // so rather than claiming nothing names the group.
            .filter(|port| port.status.node.is_some())
            .map(|port| {
                // "Programmed" alone is not enough: a port carrying an older
                // generation of itself is carrying older rules with it.
                let current = port.status.programmed
                    && port.status.observed_generation >= port.meta.generation;
                (port.meta.name.to_string(), current)
            })
            .collect();
        Ok((carried, referenced))
    }

    /// Fill in which nodes hold an image, from what each node reports about
    /// itself.
    ///
    /// The third of the same idea. It is not stored on the image because a list
    /// of nodes is an aggregate, and an aggregate is not a fact anybody owns —
    /// every node in the cell would be writing into one field. Each node reports
    /// what it holds, and this adds them up, which also means a node that has
    /// gone away stops being in the answer instead of lingering in a list
    /// nobody is left to correct.
    async fn answer_image(&self, document: &mut Value, scratch: &mut Scratch) -> ApiResult<()> {
        // Only an image has a digest in its spec.
        if document
            .get("spec")
            .and_then(|s| s.get("digest"))
            .and_then(Value::as_str)
            .is_none_or(str::is_empty)
        {
            return Ok(());
        }
        // By the name the bytes are filed under, not by the object's — an image
        // may be called `debian-13`, and a node's copy of it is the same file as
        // every other object carrying those bytes. Comparing names left
        // `cachedOn` permanently empty, on every image, including one a guest
        // was demonstrably running from.
        let stored = document["spec"]["digest"]
            .as_str()
            .and_then(velstra_cloud_model::images::stored_name)
            .unwrap_or_default();
        let nodes = scratch.nodes(self).await?;
        document["status"]["cached_on"] = json!(velstra_cloud_model::resources::nodes_holding(
            &stored, &nodes
        ));
        // And what is on its way. An image had two visible states — here or not
        // — while a gigabyte takes minutes to arrive, so "downloading" and
        // "stuck" looked identical to the person waiting.
        document["status"]["fetching_on"] = json!(velstra_cloud_model::resources::nodes_fetching(
            &stored, &nodes
        ));
        Ok(())
    }

    /// Fill in a pending operation's `done` from the object it is about.
    /// A stored terminal result belongs to this request's history and cannot
    /// be revised by a later edit of the target.
    async fn answer_operation(&self, document: &mut Value) -> ApiResult<()> {
        let Some(target) = document
            .get("spec")
            .and_then(|s| s.get("target"))
            .and_then(Value::as_str)
        else {
            return Ok(());
        };
        // Only an operation has a spec.target; everything else leaves here
        // untouched.
        if document.get("status").and_then(|s| s.get("done")).is_none() {
            return Ok(());
        }
        // The stored terminal result belongs to this request. A subsequent
        // edit of its target must not turn a finished operation back into a
        // pending one or overwrite its original failure reason.
        if document["status"]["done"].as_bool() == Some(true) {
            return Ok(());
        }
        let spec: OperationSpec = serde_json::from_value(document["spec"].clone())?;
        let view = match ResourceName::parse(target) {
            Ok(name) => match self.collection(name.collection()) {
                Ok(collection) => match collection.get(target).await? {
                    Some(mut object) => {
                        // Some status is an aggregate computed on read rather
                        // than a second stored copy. A security group's
                        // `Applied` condition is the important case: looking
                        // only at its stored, deliberately empty status leaves
                        // every operation about it working forever.
                        let mut scratch = Scratch::default();
                        self.answer_security_group(&mut object, &mut scratch)
                            .await?;
                        self.answer_port(&mut object).await?;
                        let kind = kind_of(target);
                        if kind == "ports"
                            && object["spec"]["node"].as_str().is_none_or(str::is_empty)
                        {
                            TargetView::Unwatched
                        } else {
                            let conditions: Vec<Condition> =
                                serde_json::from_value(object["status"]["conditions"].clone())
                                    .unwrap_or_default();
                            let settled = conditions
                                .iter()
                                .find(|condition| condition.kind == operation_condition(kind));
                            let observed_generation = object["status"]["observed_generation"]
                                .as_u64()
                                .unwrap_or(0);
                            TargetView::Present {
                                observed_generation,
                                condition_generation: settled
                                    .map(|condition| condition.observed_generation)
                                    .unwrap_or(observed_generation),
                                ready: settled
                                    .map(|condition| condition.status)
                                    // An observed generation is itself a
                                    // successful acknowledgement for older
                                    // agents that did not yet publish a
                                    // condition. Zero still means nobody has
                                    // answered.
                                    .unwrap_or(if observed_generation > 0 {
                                        ConditionStatus::True
                                    } else {
                                        ConditionStatus::Unknown
                                    }),
                                reason: settled
                                    .map(|condition| condition.reason.clone())
                                    .unwrap_or_default(),
                                message: settled
                                    .map(|condition| condition.message.clone())
                                    .unwrap_or_default(),
                            }
                        }
                    }
                    // The object is gone. Whatever this operation was waiting
                    // for will not happen, and saying so is better than a
                    // client waiting forever on an object nobody will report.
                    None => TargetView::Gone,
                },
                Err(_) => TargetView::Gone,
            },
            Err(_) => TargetView::Gone,
        };
        let progress = operation_progress(&spec, &view);
        let generation = document["meta"]["generation"].as_u64().unwrap_or(0);
        let mut ready = progress.ready_condition(generation);
        // This is a read-time fallback, not a persisted completion. Do not
        // invent a finish time or make each poll look like a new transition.
        ready.last_transition = Timestamp(0);
        let mut conditions: Vec<Condition> =
            serde_json::from_value(document["status"]["conditions"].clone()).unwrap_or_default();
        set_condition(&mut conditions, ready);
        document["status"]["conditions"] = json!(conditions);
        document["status"]["done"] = Value::Bool(progress.done);
        document["status"]["error"] = progress.error.map(Value::String).unwrap_or(Value::Null);
        Ok(())
    }

    /// Mix a migration's `Moved` condition in as it is read.
    ///
    /// What a migration is doing is a judgement over the whole dance — a pure
    /// function of the migration and the instance — and the model computes it in
    /// [`migration_condition`]. It is never written down, and that is what makes
    /// it trustworthy in the case an operator needs most: a migration whose
    /// destination agent has died cannot write anything at all, so a *stored*
    /// condition would be frozen on the last thing that agent managed to say.
    /// Computed, the timeout still arrives on time, from a process that is
    /// still running.
    ///
    /// The clock lives here because the model stays pure: `age_s` is how long
    /// this migration has existed.
    ///
    /// What remains stored in `status.conditions` is only what the destination
    /// can say about itself — that it could not bind a receiver, say. Never
    /// this one.
    async fn answer_migration(&self, document: &mut Value) -> ApiResult<()> {
        // Only a migration names a destination in its spec; every other kind of
        // object leaves here untouched.
        if document
            .get("spec")
            .and_then(|s| s.get("to_node"))
            .is_none()
        {
            return Ok(());
        }
        let mut migration: Migration = serde_json::from_value(document.clone())?;
        let instance = self.instance_of(&migration.spec.instance).await?;
        let age = migration.meta.created_at.age(Timestamp::now()).as_secs();

        let mut condition = migration_condition(&migration, instance.as_ref(), age);
        // A dead or wedged destination cannot report a receiver failure of its
        // own. Use the node heartbeat to turn an otherwise vague
        // "not listening yet" into the actual operator action while the move
        // is still recoverable.
        if condition.status == ConditionStatus::Unknown {
            if let Some(destination) = self.node(&migration.spec.to_node).await? {
                if migration_node_is_silent(&destination, Timestamp::now()) {
                    condition = Condition::new(
                        "Moved",
                        ConditionStatus::Unknown,
                        "DestinationUnreachable",
                        &format!(
                            "{} has not reported within the last {} seconds",
                            migration.spec.to_node,
                            velstra_cloud_model::ceph::NODE_STALE_AFTER_MS / 1000
                        ),
                        migration.meta.generation,
                    );
                }
            }
        }
        // A computed condition has no stored moment it changed, so `Condition`
        // stamps the moment it was built — which is the moment of *this read*.
        // An interface showing "changed just now" over a transfer that stalled
        // an hour ago is worse than showing nothing, so a client is right to
        // ignore it.
        //
        // Except here: a timeout happened at exactly `created_at + timeout_s`,
        // and that is worth knowing to the minute — "gave up forty minutes ago"
        // is the difference between a migration to look at now and one somebody
        // has already dealt with.
        if condition.reason == "Timeout" {
            condition.last_transition = Timestamp(
                migration.meta.created_at.0 + u64::from(migration.spec.timeout_s) * 1_000,
            );
        }
        set_condition(&mut migration.status.conditions, condition);
        *document = serde_json::to_value(&migration)?;
        Ok(())
    }

    /// The instance an object names, or `None` if it is not there.
    ///
    /// A missing instance is not an error: objects in a level-triggered system
    /// arrive in any order, and the model has a sentence for a migration whose
    /// instance does not exist. Failing the read instead would hide the
    /// migration that most needs looking at.
    async fn instance_of(&self, name: &str) -> ApiResult<Option<Instance>> {
        let Ok(name) = ResourceName::parse(name) else {
            return Ok(None);
        };
        if name.collection() != "instances" {
            return Ok(None);
        }
        match self.typed::<InstanceSpec, InstanceStatus>(&name).await {
            Ok(instance) => Ok(Some(instance)),
            Err(e) if e.code == Code::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    async fn mint_operation(
        &self,
        target: &ResourceName,
        generation: u64,
        verb: &str,
        who: &Identity,
    ) -> ApiResult<Value> {
        let id = format!("op-{}", &uuid::Uuid::new_v4().simple().to_string()[..12]);
        // The operation lives beside what it is about, so a project's history
        // is under the project rather than in one global list somebody has to
        // filter.
        let name = match target.project() {
            Some(project) => format!("projects/{project}/operations/{id}"),
            None => format!("operations/{id}"),
        };
        let name = ResourceName::parse(&name)?;
        let meta = Meta::new(name, self.inner.placement.clone());
        let spec = serde_json::to_value(OperationSpec {
            target: target.to_string(),
            target_generation: generation,
            verb: verb.to_string(),
            requested_by: who.subject.clone(),
        })
        .expect("an operation spec always serialises");
        self.collection("operations")?
            .create(
                serde_json::to_value(&meta).expect("meta always serialises"),
                spec,
            )
            .await
    }

    // ---- attachments ------------------------------------------------------

    /// An attachment's node is the instance's node.
    ///
    /// The model says so — "copied from the instance so the agent's watch
    /// filter is a single field" — and copying it here rather than asking a
    /// caller for it is what makes the copy true. An attachment whose node
    /// disagrees with its instance's is a meaningless object: the node it names
    /// does not have the guest, and the node that does is not watching for it,
    /// so the volume is never opened and nothing says why. Derived, that state
    /// cannot be written down.
    ///
    /// It is derived **once**, at create, and afterwards only ever changed to
    /// agree again — moving a guest is a migration, and a migration has to move
    /// the attachment deliberately rather than have it follow silently.
    ///
    /// `fallback` is the instance a change is being made against, since a
    /// change carries only what it changes.
    /// Refuse to open a volume that another guest already holds.
    ///
    /// One writer at a time is the whole contract of a block device. Two
    /// guests with the same RBD image or the same logical volume open
    /// read-write on two machines do not fail: they succeed, and the
    /// filesystem is destroyed by the second one's cache. Nothing else in the
    /// platform was checking — an attachment is per (volume, instance), so two
    /// of them are two different objects and neither collided with the other.
    ///
    /// Refused at admission rather than left to the pool agent, because by the
    /// time an agent sees it the other node has already opened the device.
    ///
    /// A second attachment of the same volume to the *same* guest is not this:
    /// it is the same open, asked for twice, and it collides on the object's
    /// own name.
    async fn refuse_a_second_holder(&self, parent: &str, spec: &Value) -> ApiResult<()> {
        let Some(volume) = spec.get("volume").and_then(Value::as_str) else {
            return Ok(());
        };
        let instance = spec.get("instance").and_then(Value::as_str).unwrap_or("");
        let held: Vec<velstra_cloud_model::resources::Attachment> =
            self.typed_list(parent, "attachments").await?;
        for a in held {
            if a.spec.volume == volume && a.spec.instance != instance {
                return Err(ApiError::new(
                    Code::FailedPrecondition,
                    format!(
                        "{volume} is already attached to {}. A volume is opened by one guest at \
                         a time: two writers on one device destroy the filesystem, and neither \
                         of them is told. Detach it there first.",
                        a.spec.instance
                    ),
                )
                .at("spec.volume"));
            }
        }
        Ok(())
    }

    async fn settle_node(&self, spec: &mut Value, fallback: Option<&str>) -> ApiResult<()> {
        let stated = spec
            .get("node")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let instance = spec
            .get("instance")
            .and_then(Value::as_str)
            .filter(|i| !i.is_empty())
            .map(str::to_string)
            .or_else(|| fallback.map(str::to_string))
            .unwrap_or_default();

        let placed = self.node_of(&instance).await?;
        match (stated.as_str(), placed) {
            // Nothing said, and the platform knows: copy it.
            ("", Some(node)) => {
                spec["node"] = Value::String(node);
                Ok(())
            }
            // Nothing said, and nothing to copy. Creating it anyway would make
            // an object no agent will ever pick up.
            ("", None) if instance.is_empty() => Err(ApiError::new(
                Code::FailedPrecondition,
                "an attachment names a volume and an instance, and takes its node from the instance",
            )
            .at("spec.instance")),
            ("", None) => Err(ApiError::new(
                Code::FailedPrecondition,
                format!("{instance} is not on a node yet, so there is no node to open the volume"),
            )
            .at("spec.node")),
            // Said, and wrong. Refused rather than corrected: rewriting what
            // somebody typed changes what the object says without them asking.
            //
            // Naming the machine is safe here, and only because of what stands
            // in front of it: both the create and the patch path refuse a
            // non-operator who writes `spec.node` at all, so the only readers
            // who reach this sentence are the two [`Api::may_see_machines`]
            // admits anyway. A branch for tenants here would be dead code
            // pretending to guard something.
            (said, Some(node)) if said != node => Err(ApiError::invalid(format!(
                "{instance} is on {node}, not on {said}; an attachment is opened by the node that \
                 has the guest"
            ))
            .at("spec.node")),
            _ => Ok(()),
        }
    }

    /// The node an instance is on, or `None` if it is unplaced or not there.
    ///
    /// A missing instance is `None` rather than an error: objects in a
    /// level-triggered system are allowed to arrive in any order, and the
    /// caller above decides whether not knowing is fatal for what it is doing.
    async fn node_of(&self, instance: &str) -> ApiResult<Option<String>> {
        let Ok(name) = ResourceName::parse(instance) else {
            return Ok(None);
        };
        if name.collection() != "instances" {
            return Ok(None);
        }
        match self.typed::<InstanceSpec, InstanceStatus>(&name).await {
            Ok(instance) => Ok(instance.spec.node.filter(|n| !n.is_empty())),
            Err(e) if e.code == Code::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    // ---- snapshots --------------------------------------------------------

    /// A root disk may grow. It may not shrink.
    ///
    /// Shrinking is not a resize, it is a truncation: the bytes past the new
    /// end are gone, and the filesystem that was using them finds out at the
    /// worst possible moment. No backend asks the guest first, and none can —
    /// so the only honest answer is to refuse, and to say what does work.
    ///
    /// Growing is allowed and takes effect when the guest next starts, like
    /// every other size change. What the running guest actually has is on its
    /// status, so nothing here reads as applied while it is not.
    async fn refuse_a_smaller_disk(
        &self,
        name: &ResourceName,
        spec: &Value,
        who: &Identity,
    ) -> ApiResult<()> {
        let Some(asked) = spec.get("root_disk_gib").and_then(Value::as_u64) else {
            return Ok(());
        };
        let _ = who;
        let stored: Instance = self.typed(name).await?;
        if asked >= stored.spec.root_disk_gib {
            return Ok(());
        }
        Err(ApiError::new(
            Code::FailedPrecondition,
            format!(
                "{name} has a {} GiB root disk and cannot be shrunk to {asked}: the bytes past \
                 the new end would be gone and the filesystem using them would find out later. \
                 Make a smaller guest from a backup instead.",
                stored.spec.root_disk_gib
            ),
        )
        .at("spec.rootDiskGib"))
    }

    async fn refuse_a_smaller_volume(&self, name: &ResourceName, spec: &Value) -> ApiResult<()> {
        let Some(asked) = spec.get("size_gib").and_then(Value::as_u64) else {
            return Ok(());
        };
        let stored: Volume = self.typed(name).await?;
        let current = stored.spec.size_gib.max(stored.status.actual_size_gib);
        if asked >= current {
            return Ok(());
        }
        Err(ApiError::new(
            Code::FailedPrecondition,
            format!(
                "{name} is already {current} GiB and cannot be shrunk to {asked}: \
                 shrinking would discard data. Restore a backup into a smaller volume instead."
            ),
        )
        .at("spec.sizeGib"))
    }

    /// Fill in a capture's node from its guest, and refuse the one thing that
    /// makes a template untrustworthy.
    ///
    /// A disk copied from under a running machine is crash-consistent at best.
    /// That is survivable for a backup — read once, in an emergency, by
    /// somebody who knows what happened — and not survivable for a template
    /// that will be stamped out a hundred times by people who assume it is
    /// clean. The corruption then arrives a hundred times, later, with nothing
    /// pointing back at this moment.
    /// An existing machine keeps the bytes it was built from.
    ///
    /// The family is resolved once, when the guest is made, and what is stored
    /// is the concrete image — "always the newest" means new machines get the
    /// newest, not that existing ones are rewritten under their owners. So a
    /// patch may say the image again (the console sends the whole form back,
    /// and a family that still resolves to the same build is the same thing
    /// said differently), and it may not say a different one: a different
    /// image is a different machine, and the way to get one is to make one.
    ///
    /// The field is taken out of the patch when it changes nothing, so the
    /// reference check downstream never sees `families/…` — which it would
    /// otherwise judge as a cell-wide resource and refuse with the wrong
    /// sentence.
    async fn refuse_an_image_change(&self, name: &ResourceName, spec: &mut Value) -> ApiResult<()> {
        let Some(asked) = spec.get("image").and_then(Value::as_str) else {
            return Ok(());
        };
        let asked = asked.to_string();
        let stored: Instance = self.typed(name).await?;
        let mut resolved = json!({ "image": asked });
        if asked.starts_with(velstra_cloud_model::resources::FAMILY_PREFIX) {
            let parent = governing_project(name).unwrap_or_default();
            self.settle_image_family(&parent, &mut resolved).await?;
        }
        let same = resolved
            .get("image")
            .and_then(Value::as_str)
            .is_some_and(|image| image == stored.spec.image);
        if same {
            if let Some(fields) = spec.as_object_mut() {
                fields.remove("image");
            }
            return Ok(());
        }
        Err(ApiError::new(
            Code::FailedPrecondition,
            format!(
                "{name} was built from {} and keeps those bytes: a machine's image is decided \
                 when it is made, and a different image is a different machine. Make a new \
                 one from {asked} — a capture of this one keeps its disk.",
                stored.spec.image
            ),
        )
        .at("spec.image"))
    }

    async fn settle_capture(&self, spec: &mut Value) -> ApiResult<()> {
        let instance_name = spec
            .get("instance")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let instance: Instance = self
            .typed(&ResourceName::parse(&instance_name).map_err(|e| {
                ApiError::invalid(format!("spec.instance: {e}")).at("spec.instance")
            })?)
            .await?;

        let target_name = spec
            .get("target")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let target: velstra_cloud_model::resources::BackupTarget = self
            .typed(
                &ResourceName::parse(&target_name).map_err(|e| {
                    ApiError::invalid(format!("spec.target: {e}")).at("spec.target")
                })?,
            )
            .await?;

        let guest = velstra_cloud_model::capture::GuestView {
            name: instance_name.clone(),
            running: instance.status.state
                == velstra_cloud_model::resources::InstanceState::Running,
            node: instance.status.node.clone().filter(|n| !n.is_empty()),
            deleting: instance.meta.is_deleting(),
        };
        // `None` is "nobody is looking", which is not "no": a target whose
        // spec names no reporting agent may be perfectly good, and turning
        // silence into a refusal would make every capture wait for a field an
        // operator has to know to set. A path that cannot be written fails on
        // the copy, loudly, where it can be seen.
        let usable = target.spec.accepting && target.status.writable != Some(false);
        if let Err(refusal) =
            velstra_cloud_model::capture::may_capture(&guest, usable, &target_name)
        {
            // The field is the control somebody can act on: a running guest is
            // a different problem from a target that has gone.
            let field = match &refusal {
                velstra_cloud_model::capture::Refusal::TargetUnusable { .. } => "spec.target",
                _ => "spec.instance",
            };
            return Err(ApiError::new(Code::FailedPrecondition, refusal.to_string()).at(field));
        }

        // The node holding the disk, derived rather than asked for. Without it
        // the object is assigned to nobody and no agent may ever claim it —
        // the same hole the backup schedule had.
        spec["node"] = Value::String(guest.node.unwrap_or_default());
        Ok(())
    }

    /// A schedule may copy only an existing volume in its own project.
    async fn require_schedule_source(&self, name: &ResourceName, spec: &Value) -> ApiResult<()> {
        if !matches!(name.collection(), "backup-schedules" | "snapshot-schedules") {
            return Ok(());
        }
        // PATCH may change only the interval or retention. Judge a source only
        // when supplied; create defaults always carry the volume field.
        let Some(volume) = spec.get("volume") else {
            return Ok(());
        };
        let source = ResourceName::parse(volume.as_str().unwrap_or_default())
            .map_err(|e| ApiError::invalid(format!("spec.volume: {e}")).at("spec.volume"))?;
        if source.collection() != "volumes" {
            return Err(ApiError::invalid("a schedule copies a volume").at("spec.volume"));
        }
        if source.project() != name.project() {
            return Err(ApiError::forbidden(
                "a schedule and its volume must belong to the same project",
            )
            .at("spec.volume"));
        }
        let _: Volume = self.typed(&source).await?;
        Ok(())
    }

    /// Schedules use the same destination checks as a manual backup, without
    /// persisting a pool assignment that can change before the next run.
    async fn settle_backup_schedule(&self, spec: &mut Value) -> ApiResult<()> {
        let mut backup = spec.clone();
        self.settle_backup(&mut backup).await?;
        spec["target"] = backup["target"].clone();
        Ok(())
    }

    /// Fill in a backup's pool from its volume, and refuse the one target that
    /// makes it not a backup.
    ///
    /// The refusal is the whole point of the collection. A copy in the source's
    /// own pool is a snapshot wearing a backup's name: it is lost with the pool
    /// it is in, which is the one failure a backup is bought to survive. A
    /// platform that accepted it would be selling a promise it does not keep,
    /// and the operator finds out at the worst possible moment.
    async fn settle_backup(&self, spec: &mut Value) -> ApiResult<()> {
        let volume_name = spec
            .get("volume")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let volume: Volume = self
            .typed(
                &ResourceName::parse(&volume_name).map_err(|e| {
                    ApiError::invalid(format!("spec.volume: {e}")).at("spec.volume")
                })?,
            )
            .await?;

        let pools: Vec<velstra_cloud_model::resources::Pool> = self.typed_list("", "pools").await?;
        // Current volume specs carry a bare pool id; older stored volumes
        // may still carry its full name. Compare identities in one spelling.
        let source_pool = format!(
            "pools/{}",
            volume
                .spec
                .pool
                .strip_prefix("pools/")
                .unwrap_or(&volume.spec.pool)
        );
        let view_for = |target: &velstra_cloud_model::resources::BackupTarget| {
            let same_pool_as = pools
                .iter()
                .find(|pool| {
                    pool.meta.name.to_string() == source_pool
                        && ((pool.spec.backend
                            == velstra_cloud_model::resources::PoolBackend::Directory
                            && velstra_cloud_model::backup::path_is_within(
                                &target.spec.path,
                                &pool.spec.backend_target,
                            ))
                            || pool.status.conditions.iter().any(|condition| {
                                condition.reason == "PathIs"
                                    && condition.status
                                        == velstra_cloud_model::ConditionStatus::True
                                    && velstra_cloud_model::backup::path_is_within(
                                        &target.spec.path,
                                        &condition.message,
                                    )
                            }))
                })
                .map(|pool| pool.meta.name.to_string());
            velstra_cloud_model::backup::TargetView {
                name: target.meta.name.to_string(),
                path: target.spec.path.clone(),
                accepting: target.spec.accepting && target.meta.deleted_at.is_none(),
                writable: target.status.writable,
                same_pool_as,
            }
        };

        let mut target_name = spec
            .get("target")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        // Left empty, the cell answers — the same shape as a volume's pool. A
        // target is the cell's infrastructure, invisible to a tenant by
        // design, so requiring its name made tenant backups impossible by
        // construction: the form's picker was empty and the refusal named an
        // object they may not list. Chosen: accepting, writable, most room.
        if target_name.is_empty() {
            let targets: Vec<velstra_cloud_model::resources::BackupTarget> =
                self.typed_list("", "backup-targets").await?;
            let chosen = targets
                .iter()
                .filter(|t| {
                    t.status.writable == Some(true)
                        && velstra_cloud_model::backup::may_back_up(
                            &volume_name,
                            &source_pool,
                            &view_for(t),
                        )
                        .is_ok()
                })
                .max_by_key(|t| t.status.free_gib);
            let Some(target) = chosen else {
                return Err(ApiError::new(
                    Code::FailedPrecondition,
                    "No backup destination is available. Ask your cloud administrator to configure one.",
                )
                .at("spec.target"));
            };
            target_name = target.meta.name.to_string();
            spec["target"] = Value::String(target_name.clone());
        }
        let target_resource = ResourceName::parse(&target_name)
            .map_err(|e| ApiError::invalid(format!("spec.target: {e}")).at("spec.target"))?;
        if target_resource.collection() != "backup-targets" {
            return Err(
                ApiError::invalid("a backup destination must be a backup target").at("spec.target"),
            );
        }
        let target: velstra_cloud_model::resources::BackupTarget =
            self.typed(&target_resource).await?;
        let view = view_for(&target);
        if let Err(refusal) =
            velstra_cloud_model::backup::may_back_up(&volume_name, &source_pool, &view)
        {
            return Err(
                ApiError::new(Code::FailedPrecondition, refusal.to_string()).at("spec.target")
            );
        }

        // The pool holding the source, derived rather than asked for — the same
        // reason a snapshot's is. Without it the object is assigned to nobody
        // and no agent may ever claim it.
        spec["pool"] = Value::String(volume.spec.pool.clone());
        Ok(())
    }

    /// Fill in the pool a copy is made in, and refuse a copy that cannot work.
    ///
    /// A snapshot's source is its **parent**: `projects/p1/volumes/data-1/
    /// snapshots/nightly` is a copy of `data-1`, and there is no field saying
    /// so. That is why this reads the name rather than the spec — and it is the
    /// point of the shape, because which volume a copy came from is the one
    /// thing about it that must never change, and a name cannot be patched.
    ///
    /// `spec.pool` is derived from the volume for the same reason an
    /// attachment's node is derived from its instance: it is one fact, the
    /// platform has it, and a copy in a pool that does not hold the original is
    /// not something any backend does. Stated and wrong is refused rather than
    /// corrected.
    async fn settle_snapshot(&self, name: &ResourceName, spec: &mut Value) -> ApiResult<()> {
        if spec
            .get("schedule_uid")
            .is_some_and(|value| !value.is_null())
        {
            return Err(ApiError::invalid(
                "Snapshot schedule ownership is assigned by the schedule controller, not by clients.",
            )
            .at("spec.scheduleUid"));
        }
        let source = name
            .parent()
            .filter(|parent| parent.collection() == "volumes")
            .ok_or_else(|| {
                ApiError::invalid(
                    "a snapshot is a copy of one volume and lives under it: post to \
                     projects/p1/volumes/data-1/snapshots, not to a collection of its own",
                )
                .at("meta.name")
            })?;
        let volume: Volume = self.typed(&source).await?;

        // Neither of these is anything an operator can fix by changing a field
        // — one is waiting, the other is a volume on its way out — so they
        // arrive as a sentence rather than pointing at a control.
        if let Err(refusal) = may_snapshot(&volume) {
            return Err(ApiError::new(Code::FailedPrecondition, refusal.to_string()));
        }

        match spec.get("pool").and_then(Value::as_str).unwrap_or_default() {
            "" => {
                spec["pool"] = Value::String(volume.spec.pool.clone());
                Ok(())
            }
            said if said != volume.spec.pool => Err(ApiError::invalid(format!(
                "{source} is in {}, not in {said}; a copy is made by the pool that holds the \
                 volume",
                volume.spec.pool
            ))
            .at("spec.pool")),
            _ => Ok(()),
        }
    }

    /// Fill in what a volume made from a snapshot inherits, and refuse one that
    /// cannot be made.
    ///
    /// Two fields are derived, both under the rule the contract already states
    /// — omitted is filled in, stated must agree:
    ///
    /// * `spec.pool`, because a clone is written by the pool that holds the
    ///   snapshot and no backend copies between pools behind one command;
    /// * `spec.sizeGib`, because the size of the clone is the size of the
    ///   snapshot. "Must agree" is relaxed to "must be at least" here, and only
    ///   here: a volume is grown, so asking for a bigger one at the moment it is
    ///   made is an ordinary thing to want. Asking for a smaller one is the
    ///   clone not fitting in what it is written into.
    async fn settle_volume_source(&self, volume: &ResourceName, spec: &mut Value) -> ApiResult<()> {
        if let Some(source) = spec
            .get("source_backup")
            .and_then(Value::as_str)
            .filter(|source| !source.is_empty())
        {
            // References have already been authorized. Resolve capacity before
            // pool selection and quota admission, exactly as for snapshots.
            let name = ResourceName::parse(source)
                .map_err(|_| ApiError::invalid("name a backup in full").at("spec.sourceBackup"))?;
            let backup = self
                .typed::<
                    velstra_cloud_model::backup::BackupSpec,
                    velstra_cloud_model::backup::BackupStatus,
                >(&name)
                .await?;
            if backup.meta.is_deleting()
                || !backup.status.taken
                || backup.status.size_gib == 0
                || backup.status.verify_error.is_some()
            {
                return Err(ApiError::new(
                    Code::FailedPrecondition,
                    "The backup is not available for restore. Wait for it to finish and resolve any integrity error.",
                )
                .at("spec.sourceBackup"));
            }
            let requested = spec.get("size_gib").and_then(Value::as_u64).unwrap_or(0);
            if requested == 0 {
                spec["size_gib"] = json!(backup.status.size_gib);
            } else if requested < backup.status.size_gib {
                return Err(ApiError::new(
                    Code::FailedPrecondition,
                    format!(
                        "The backup requires at least {} GiB; this volume requests {requested} GiB.",
                        backup.status.size_gib
                    ),
                )
                .at("spec.sizeGib"));
            }
        }
        let named = spec
            .get("source_snapshot")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        let from = match &named {
            Some(name) => {
                let name = ResourceName::parse(name).map_err(|_| {
                    ApiError::invalid(
                        "a snapshot is named in full, like \
                                       projects/p1/volumes/data-1/snapshots/nightly",
                    )
                    .at("spec.sourceSnapshot")
                })?;
                if name.collection() != "snapshots" {
                    return Err(ApiError::invalid(format!(
                        "{name} is not a snapshot; a volume is made from one, like \
                         projects/p1/volumes/data-1/snapshots/nightly"
                    ))
                    .at("spec.sourceSnapshot"));
                }
                Some(self.typed::<SnapshotSpec, SnapshotStatus>(&name).await?)
            }
            None => None,
        };

        if let Some(snapshot) = &from {
            if spec
                .get("pool")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .is_empty()
            {
                spec["pool"] = Value::String(snapshot.spec.pool.clone());
            }
            if spec.get("size_gib").and_then(Value::as_u64).unwrap_or(0) == 0 {
                spec["size_gib"] = json!(snapshot.status.size_gib);
            }
        }

        let wanted: VolumeSpec = serde_json::from_value(spec.clone())?;
        if let Err(refusal) = may_create_volume(volume, &wanted, from.as_ref()) {
            use velstra_cloud_model::storage::Refusal;
            let field = match &refusal {
                Refusal::SmallerThanItsSnapshot { .. } => "spec.sizeGib",
                Refusal::AnotherPool { .. } => "spec.pool",
                // Either source can be the one reaching out of the project, and
                // an operator told the wrong field bisects a spec by hand.
                Refusal::AnotherProject { origin, .. }
                    if wanted.source_image.as_deref() == Some(origin.as_str()) =>
                {
                    "spec.sourceImage"
                }
                _ => "spec.sourceSnapshot",
            };
            return Err(ApiError::new(Code::FailedPrecondition, refusal.to_string()).at(field));
        }
        Ok(())
    }

    /// Where a volume's bytes came from is history, and history is not a
    /// control.
    ///
    /// Changing `sourceSnapshot` on an existing volume is what an operator
    /// reaches for when they mean "restore this". It is refused, and the
    /// refusal says what to do instead, because an in-place restore is the one
    /// storage operation this model cannot express honestly: it would be a
    /// command sitting in a `spec`, and a command in a spec is performed again
    /// on every resync — undoing whatever the guest wrote in between, forever,
    /// with nothing on the object to say it happened.
    ///
    /// Changing `sourceImage` is refused for the plainer reason: nothing is
    /// re-cloned, so the field would simply start describing a volume that does
    /// not exist.
    /// Refuse a Ceph OSD on a disk the node holding it does not offer.
    ///
    /// The console only ever offers disks
    /// [`velstra_cloud_model::ceph::may_consume`] accepts, and
    /// [`velstra_cloud_model::ceph::next_step`] refuses again against the
    /// node's current inventory before any command runs — so nothing here
    /// stands between a disk and being erased. What it stands between is an
    /// operator and a silence: a hand-written spec naming the wrong disk would
    /// otherwise be accepted, and the only sign of the mistake would be a
    /// cluster that quietly never finishes, with the reason on a condition
    /// nobody is looking at yet.
    ///
    /// Answered from what the nodes report, so a disk on a node that has not
    /// reported yet is *not* refused: "I cannot see it" is not "it is not
    /// free", and refusing a cluster because a machine is booting would be
    /// wrong about the one thing this is for.
    /// A cell holds at most one Ceph cluster.
    ///
    /// The invariant is not carried by the type — `ceph-clusters` is an ordinary
    /// collection — so create is the one place to state it, and the one place it
    /// can say why it refused. Only on create: an update names the cluster that
    /// already exists and is editing the singleton, not adding a second one.
    async fn refuse_a_second_ceph_cluster(&self, name: &ResourceName) -> ApiResult<()> {
        let this = name.to_string();
        for existing in self.collection("ceph-clusters")?.list().await? {
            let id = existing["meta"]["name"].as_str().unwrap_or_default();
            // The name being created cannot already be in the list — the store
            // refuses a duplicate create on its own — so anything here is a
            // *different* cluster, and a second one is what the cell may not have.
            if id != this {
                return Err(ApiError::new(
                    Code::AlreadyExists,
                    format!(
                        "this cell already has a Ceph cluster ({id}); a cell has at most one. \
                         Edit that one, or delete it before creating another"
                    ),
                ));
            }
        }
        Ok(())
    }

    /// A baseline a machine cannot reach is refused here rather than at boot.
    ///
    /// `-cpu <level>,enforce` would catch it: QEMU refuses to start a guest it
    /// cannot give the promised processor. That is the right behaviour and the
    /// wrong moment to find out — "the guests on node-c stopped booting" is a
    /// long way from "node-c is a generation too old for the level you typed".
    ///
    /// Reads the node's *reported* flags, which is why this cannot be a plain
    /// spec check: the answer depends on what the machine said about itself.
    /// A node that has not reported a CPU yet is refused too — nothing about
    /// it can be shown, and a baseline set on a machine nobody has heard from
    /// is a promise with no basis.
    async fn refuse_a_baseline_this_node_cannot_present(
        &self,
        name: &ResourceName,
        spec: &Value,
        who: &Identity,
    ) -> ApiResult<()> {
        let Some(level) = spec.get("cpu_baseline") else {
            return Ok(());
        };
        // Clearing it is always allowed: going back to the host's own
        // processor asks nothing of the machine.
        if level.is_null() {
            return Ok(());
        }
        let level: velstra_cloud_model::cpu::CpuLevel = serde_json::from_value(level.clone())
            .map_err(|_| {
                ApiError::invalid(
                    "a cpu baseline is one of x86-64-v1, x86-64-v2, x86-64-v3, x86-64-v4",
                )
                .at("spec.cpuBaseline")
            })?;

        let _ = who;
        let stored: Node = self.typed(name).await?;
        let Some(reported) = stored.status.cpu else {
            return Err(ApiError::new(
                Code::FailedPrecondition,
                format!(
                    "{} has not reported a cpu yet, so it cannot be shown to present {level}",
                    name.id()
                ),
            )
            .at("spec.cpuBaseline"));
        };
        if let Err(missing) = velstra_cloud_model::cpu::can_present(&reported, level) {
            return Err(ApiError::new(
                Code::FailedPrecondition,
                format!(
                    "{} cannot present {level}: it lacks {}",
                    name.id(),
                    missing.join(", ")
                ),
            )
            .at("spec.cpuBaseline"));
        }
        Ok(())
    }

    /// An address that could not reach anything is refused where it is asked
    /// for, not discovered by somebody's customer.
    ///
    /// Two of the three refusals need the rest of the cell — whether the subnet
    /// is on an external network, and whether any machine is a gateway — so
    /// this reads both rather than deciding from the body alone.
    async fn refuse_an_address_that_reaches_nothing(
        &self,
        name: &ResourceName,
        spec: &Value,
    ) -> ApiResult<()> {
        let asked: velstra_cloud_model::resources::FloatingIpSpec =
            serde_json::from_value(spec.clone()).map_err(|e| {
                ApiError::invalid(format!("that is not a floating address: {e}")).at("spec")
            })?;

        // The subnet, and the network it is on. A subnet that is not there is
        // somebody else's refusal — `refs::check` and the address controller
        // both say so — and inventing a second sentence for it here would be
        // two answers to one mistake.
        let (external, network_announce) = match self.external_of(&asked.subnet).await {
            Some(pair) => pair,
            None => return Ok(()),
        };

        let nodes: Vec<Node> = self.typed_list("", "nodes").await.unwrap_or_default();
        let gateways = nodes.iter().filter(|n| n.spec.gateway).count();

        let view = velstra_cloud_model::public::AddressView {
            name: name.to_string(),
            address: asked.address.as_deref().and_then(|a| a.parse().ok()),
            subnet: asked.subnet.clone(),
            subnet_is_external: external,
            delivery: asked.delivery,
            announce: asked.announce,
            port: asked.port.clone(),
        };
        velstra_cloud_model::public::may_publish(&view, network_announce, gateways)
            .map_err(|why| ApiError::new(Code::FailedPrecondition, why.to_string()).at("spec"))
    }

    /// Whether this subnet is on an external network, and what that network
    /// says about announcements.
    async fn external_of(
        &self,
        subnet: &str,
    ) -> Option<(bool, velstra_cloud_model::public::Announce)> {
        let name = ResourceName::parse(subnet).ok()?;
        let subnet: velstra_cloud_model::resources::Subnet = self.typed(&name).await.ok()?;
        let network = ResourceName::parse(&subnet.spec.network).ok()?;
        let network: velstra_cloud_model::resources::Network = self.typed(&network).await.ok()?;
        Some((network.spec.external, network.spec.announce))
    }

    /// A maintenance window that could never take effect is refused now.
    ///
    /// Every one of these is knowable at the moment it is declared, and the
    /// alternative is finding out at three in the morning: a window of zero
    /// minutes sits in the list looking like a plan, and two overlapping
    /// windows are two answers to "may this node take work at four o'clock"
    /// where whoever declared the second believes theirs is the answer.
    async fn refuse_a_window_that_would_do_nothing(
        &self,
        name: &ResourceName,
        spec: &Value,
    ) -> ApiResult<()> {
        let asked: velstra_cloud_model::maintenance::MaintenanceWindowSpec =
            serde_json::from_value(spec.clone()).map_err(|e| {
                ApiError::invalid(format!("that is not a maintenance window: {e}")).at("spec")
            })?;
        let asked = velstra_cloud_model::maintenance::WindowView {
            name: name.to_string(),
            node: asked.node,
            starts_at: asked.starts_at,
            minutes: asked.minutes,
            drain: asked.drain,
            note: asked.note,
        };
        // One nobody can read counts as far as it can be made out. What it does not
        // say is no reason to keep every other machine out of maintenance.
        let now = velstra_cloud_model::meta::Timestamp::now();
        let (others, _) = self.windows(now).await?;
        velstra_cloud_model::maintenance::may_declare(&asked, &others, now)
            .map_err(|why| ApiError::new(Code::FailedPrecondition, why.to_string()).at("spec"))
    }

    /// Every node, each with what is promised to it counted as taken. What the
    /// scheduler goes by, for every answer about room.
    async fn nodes_with_promises(&self) -> ApiResult<Vec<Node>> {
        let nodes: Vec<Node> = self.typed_list("", "nodes").await?;
        self.with_promises(nodes).await
    }

    /// One object nobody can read keeps no other project's guest where it is: it
    /// counts as far as it says what it takes.
    async fn with_promises(&self, nodes: Vec<Node>) -> ApiResult<Vec<Node>> {
        // In this order: see [`velstra_cloud_model::room::with_promises`].
        let (migrations, unread_migrations) = self.every_readable("migrations").await?;
        let (guests, unread_guests) = self.every_readable("instances").await?;
        Ok(velstra_cloud_model::room::with_promises(
            nodes,
            velstra_cloud_model::holdings::Read {
                objects: &guests,
                unread: &unread_guests,
            },
            velstra_cloud_model::holdings::Read {
                objects: &migrations,
                unread: &unread_migrations,
            },
        ))
    }

    /// A whole collection, and what in it cannot be read.
    async fn every_readable<S, T>(
        &self,
        kind: &str,
    ) -> ApiResult<(Vec<Resource<S, T>>, Vec<Unread>)>
    where
        S: serde::de::DeserializeOwned,
        T: serde::de::DeserializeOwned,
    {
        let page = self.collection(kind)?.list_accounted().await?;
        let objects = page
            .documents
            .into_iter()
            .map(|document| serde_json::from_value(document).map_err(ApiError::from))
            .collect::<ApiResult<_>>()?;
        Ok((objects, page.unreadable))
    }

    /// The nodes that are out of service this instant.
    ///
    /// Read wherever placement is computed, so that "no valid host" says which
    /// machines are out and when they come back rather than leaving an operator
    /// to work out that the node they can see is deliberately unavailable.
    async fn closed_nodes(&self) -> ApiResult<Vec<velstra_cloud_model::maintenance::Closed>> {
        let now = velstra_cloud_model::meta::Timestamp::now();
        let (windows, _) = self.windows(now).await?;
        Ok(velstra_cloud_model::maintenance::closed_now(&windows, now))
    }

    /// Every maintenance window, and which of them cannot be read. Those are here
    /// as far as they can be made out, which is how the scheduler takes them.
    async fn windows(
        &self,
        now: velstra_cloud_model::meta::Timestamp,
    ) -> ApiResult<(
        Vec<velstra_cloud_model::maintenance::WindowView>,
        Vec<Unread>,
    )> {
        let page = self
            .collection("maintenance-windows")?
            .list_accounted()
            .await?;
        let mut views = Vec::new();
        for document in page.documents {
            let window: velstra_cloud_model::resources::MaintenanceWindow =
                serde_json::from_value(document)
                    .map_err(|e| ApiError::internal(format!("a stored maintenance window: {e}")))?;
            views.push(window_view(&window));
        }
        let made_out = |w| velstra_cloud_model::maintenance::made_out(w, now);
        views.extend(page.unreadable.iter().filter_map(made_out));
        Ok((views, page.unreadable))
    }

    /// Where this address is, who says so, and what the guest should have.
    ///
    /// The question somebody asks when an address does not answer, and every
    /// part of it is knowable without touching a packet: which machine is
    /// announcing it (or why nothing is), what the guest must have configured,
    /// and what the guest would have to do differently if it were moved.
    /// Grant somebody a way into a guest's serial line.
    ///
    /// Returns the ticket **once**, in this answer and nowhere else: what is
    /// stored is its hash, because every node in the cell may read the cell and
    /// a session carrying the ticket in the clear would hand each of them a way
    /// into a guest on somebody else's machine.
    ///
    /// The permission question is answered here and only here. The node has no
    /// bindings to read and must never be the place one is decided; it is told
    /// on the session whether the holder may type.
    pub async fn open_console(
        &self,
        name: &ResourceName,
        kind: velstra_cloud_model::console::ConsoleKind,
        who: &Identity,
    ) -> ApiResult<Value> {
        use velstra_cloud_model::console::ConsoleKind;

        places::one_of("instances", name)?;
        // Read is the floor: watching a guest's console is reading it. Whether
        // the holder may also *type* is a second question, asked below and
        // answered on the object.
        self.authorize(who, Verb::Read, name).await?;
        let instance: Instance = self.typed(name).await?;
        let Some(node) = instance.status.node.clone().filter(|n| !n.is_empty()) else {
            return Err(ApiError::new(Code::FailedPrecondition, format!(
                "{name} is not on a node yet, so there is nothing to attach to. A guest gets a                  console when a node has claimed it."
            ))
            .at("status.node"));
        };

        // Whether the hop from the API to that node is private, read before the
        // name is consumed below. It goes on the ticket because the moment
        // somebody opens a console is the moment before they type into it, and
        // what they type into a serial line is very often a root password.
        let encrypted = self
            .node(&node)
            .await
            .ok()
            .flatten()
            .is_some_and(|n| n.status.console_tls);

        // A viewer gets a window; somebody who may change the guest gets a
        // keyboard. Typing into a guest is operating it, not creating one:
        // somebody who may reboot a machine may also fix it from its console,
        // and somebody who may only look at it gets a window.
        //
        // `judge`, which is the question. The comment here always said "asked
        // as a question rather than taken from the refusal path" and the code
        // called `authorize` — which *is* the refusal path, and records. So
        // every viewer who successfully opened a console wrote an
        // `AuditKind::Refused` about themselves, carrying a sentence nobody was
        // ever shown, for a request that was granted.
        let read_only = self
            .judge(who, Verb::Operate, name, name.collection())
            .await
            .is_err();
        // A read-only screen is not built. The serial relay enforces "may only
        // watch" by dropping what the viewer types; VNC cannot be watched that
        // way — the protocol's own handshake is bytes the client sends, so a
        // relay that dropped client bytes would never finish opening. Refused
        // with the way that works rather than granted and broken.
        if kind == ConsoleKind::Vnc && read_only {
            return Err(ApiError::forbidden(
                "this account may watch this guest but not operate it, and a view-only screen \
                 is not something this platform can serve yet — the serial console can be \
                 watched read-only",
            ));
        }

        let ticket = uuid::Uuid::new_v4().to_string();
        let now = Timestamp::now();
        let project = governing_project(name).unwrap_or_default();
        let id = format!(
            "console-{}",
            &uuid::Uuid::new_v4().simple().to_string()[..12]
        );
        let session_name = if project.is_empty() {
            format!("console-sessions/{id}")
        } else {
            format!("{project}/console-sessions/{id}")
        };
        let session = ResourceName::parse(&session_name)?;
        // Minted by the API on somebody's behalf, exactly as an operation is,
        // and for the same reason: creating it *as* them would be a write, and a
        // viewer who may watch a console has no write anywhere. The permission
        // question was answered above; this is only the record of the answer.
        let meta = Meta::new(session, self.inner.placement.clone());
        let spec = serde_json::to_value(velstra_cloud_model::console::ConsoleSessionSpec {
            instance: name.to_string(),
            node,
            subject: who.subject.clone(),
            ticket_sha256: velstra_cloud_model::console::sha256_hex(&ticket),
            expires_at: Timestamp(now.0 + velstra_cloud_model::console::TICKET_LIFETIME_MS),
            read_only,
            kind,
        })
        .expect("a console session spec always serialises");
        self.collection("console-sessions")?
            .create(
                serde_json::to_value(&meta).expect("meta always serialises"),
                spec,
            )
            .await?;

        Ok(serde_json::json!({
            "session": session_name,
            // The one and only time this leaves the API.
            "ticket": ticket,
            "readOnly": read_only,
            "expiresAt": now.0 + velstra_cloud_model::console::TICKET_LIFETIME_MS,
            // Whether the hop from the API to the node is private.
            //
            // Answered here, at the moment somebody opens a console, because
            // that is the moment before they type into it — and what they type
            // into a serial line is very often a root password. A screen that
            // does not say so is a screen that gets treated as private.
            "encrypted": encrypted,
        }))
    }

    /// Where a console attach should be forwarded, for a ticket the caller
    /// holds.
    ///
    /// The ticket is **not** checked here: the check is against the session
    /// object and the node reads the same one, so checking twice would be two
    /// copies of a rule with two chances to disagree. What this answers is only
    /// "which machine, and does it serve consoles at all" — and a node that
    /// serves none is said out loud rather than silently connected to nothing.
    /// Take away console sessions nobody can use any more.
    ///
    /// A ticket is spent in a minute and the object outlives it; without this,
    /// every click on Console leaves one behind for ever, and a cell that has
    /// been running a year holds a collection nothing reads.
    ///
    /// One that was used is kept for a day, because the object is also
    /// the record of **who opened a console into which guest** — which is what
    /// somebody investigating a machine actually needs, and it is worth more
    /// than the row costs. Anything older than that has been read or never will
    /// be; the audit trail proper is `audit`. One that nobody ever attached to
    /// records no visit, and goes minutes after its ticket has expired.
    pub async fn sweep_spent_consoles(&self, now: Timestamp) -> ApiResult<usize> {
        let collection = self.collection("console-sessions")?;
        let sessions: Vec<velstra_cloud_model::resources::ConsoleSession> =
            self.typed_list("", "console-sessions").await?;
        let mut swept = 0;
        for session in sessions {
            let over = now.0.saturating_sub(session.spec.expires_at.0);
            let keep = match session.status.attached_at {
                Some(_) => CONSOLE_RECORD_LIFETIME_MS,
                None => UNUSED_CONSOLE_LIFETIME_MS,
            };
            if over < keep {
                continue;
            }
            // A delete that loses a race is not a failure of this sweep: the row
            // is gone, which is all it wanted.
            if collection
                .delete(&session.meta.name.to_string(), None)
                .await
                .is_ok()
            {
                swept += 1;
            }
        }
        Ok(swept)
    }

    /// Delete idempotency records past their day.
    ///
    /// The read path treats an expired record as absent, so nothing is ever
    /// answered from a stale one — but a key used once and never used again
    /// leaves a row nothing reads, and without this the store grows one per
    /// create for ever. The same shape as the console sweep above, and on the
    /// same timer.
    pub async fn sweep_spent_idempotency_keys(&self, now: Timestamp) -> ApiResult<usize> {
        use velstra_cloud_model::idempotency::{IDEMPOTENCY_KIND, Replay};

        let prefix = velstra_cloud_store::prefix_for(&self.inner.placement.cell, IDEMPOTENCY_KIND);
        let held = self
            .inner
            .store
            .list(&prefix)
            .await
            .map_err(ApiError::from)?;
        let mut swept = 0;
        for entry in held {
            // Unreadable is swept too: it is a row this software wrote in a
            // shape it no longer understands, and keeping it forever helps
            // nobody.
            let expired = match serde_json::from_slice::<Replay>(&entry.value) {
                Ok(record) => record.expired(now),
                Err(_) => true,
            };
            if !expired {
                continue;
            }
            // Against the revision read, so a key being spent right now is not
            // deleted out from under the create holding it.
            if self
                .inner
                .store
                .delete(&entry.key, Expect::Revision(entry.revision))
                .await
                .is_ok()
            {
                swept += 1;
            }
        }
        Ok(swept)
    }

    pub async fn console_endpoint_for(&self, session: &ResourceName) -> ApiResult<String> {
        let session: velstra_cloud_model::resources::ConsoleSession = self.typed(session).await?;
        let node = ResourceName::parse(&format!("nodes/{}", session.spec.node))?;
        let node: velstra_cloud_model::resources::Node = self.typed(&node).await?;
        if node.status.console_endpoint.is_empty() {
            return Err(ApiError::new(
                Code::FailedPrecondition,
                format!(
                    "{} runs this guest and serves no console to other machines. It does once \
                     VELSTRA_CONSOLE_LISTEN, VELSTRA_CONSOLE_TLS_CERT and VELSTRA_CONSOLE_TLS_KEY \
                     are set there; if they are, its agent's journal says why it could not.",
                    session.spec.node
                ),
            )
            .at("status.consoleEndpoint"));
        }
        Ok(node.status.console_endpoint.clone())
    }

    /// Whether the node serving this console speaks TLS on it.
    ///
    /// Read alongside the endpoint, and separately, because the two answer
    /// different questions: where to connect, and whether what crosses is
    /// private. A console screen is told the second one — before somebody
    /// types a root password into a stream that a passive listener on the
    /// management network can read.
    pub async fn console_is_private(&self, session: &ResourceName) -> bool {
        let Ok(session) = self
            .typed::<velstra_cloud_model::console::ConsoleSessionSpec, velstra_cloud_model::console::ConsoleSessionStatus>(session)
            .await
        else {
            return false;
        };
        let Ok(name) = ResourceName::parse(&format!("nodes/{}", session.spec.node)) else {
            return false;
        };
        self.typed::<NodeSpec, NodeStatus>(&name)
            .await
            .map(|node| node.status.console_tls)
            .unwrap_or(false)
    }

    /// Who a console stream is opened as, when the ticket is the only credential
    /// the caller can present.
    ///
    /// **A browser cannot put a header on a WebSocket.** `new WebSocket(url)`
    /// takes a URL and nothing else — there is no options bag, and no way to add
    /// `Authorization`. So a console that authenticated only the way every other
    /// request here does was a console no browser could ever open, which is what
    /// it was: the grant succeeded, the stream was refused with "no valid
    /// credentials available", and every test passed because a test client sends
    /// the header a browser cannot.
    ///
    /// The ticket already is a credential and was built as one: minted for one
    /// person against one guest, stored only as a hash, valid for a minute,
    /// spendable once. Reading the identity off the session it names is not a
    /// weaker check than the bearer token — it is a *narrower* one, good for one
    /// machine for one minute.
    ///
    /// Spending is still the node's to do. This only says who is asking, and the
    /// authorisation that follows is the same `get` every reader passes.
    pub async fn identity_from_console_ticket(
        &self,
        session: &ResourceName,
        ticket: &str,
    ) -> ApiResult<Identity> {
        if places::one_of("console-sessions", session).is_err() {
            return Err(ApiError::new(
                Code::Unauthenticated,
                "that is not a console session",
            ));
        }
        let session: velstra_cloud_model::resources::ConsoleSession = self
            .typed(session)
            .await
            .map_err(|_| ApiError::new(Code::Unauthenticated, "no such console session"))?;
        if session.status.attached_at.is_some() {
            return Err(ApiError::new(
                Code::Unauthenticated,
                velstra_cloud_model::console::Refused::Spent.to_string(),
            ));
        }
        if Timestamp::now().0 >= session.spec.expires_at.0 {
            return Err(ApiError::new(
                Code::Unauthenticated,
                velstra_cloud_model::console::Refused::Expired.to_string(),
            ));
        }
        if !velstra_cloud_model::console::constant_time_eq(
            &velstra_cloud_model::console::sha256_hex(ticket),
            &session.spec.ticket_sha256,
        ) {
            return Err(ApiError::new(
                Code::Unauthenticated,
                velstra_cloud_model::console::Refused::WrongTicket.to_string(),
            ));
        }
        let mut identity = Identity::new(&session.spec.subject);
        // Scoped to the one guest it was minted against, and nothing else. A
        // ticket that carried the asker's own powers would be a session key with
        // a short life, sitting in a URL.
        identity.scopes.push(format!(
            "{}{}",
            crate::sessions::CONSOLE_SCOPE_PREFIX,
            session.spec.instance
        ));
        Ok(identity)
    }

    pub async fn explain_reach(&self, name: &ResourceName, who: &Identity) -> ApiResult<Value> {
        places::one_of("floatingips", name)?;
        self.authorize(who, Verb::Read, name).await?;
        let fip: velstra_cloud_model::resources::FloatingIp = self.typed(name).await?;
        let (external, network_announce) = self
            .external_of(&fip.spec.subnet)
            .await
            .unwrap_or((false, Default::default()));

        // Where the guest holding the port actually is — not where it was
        // assigned. An address is reachable where the guest *is*, and
        // announcing from an assignment is how a migration's last moments
        // become a black hole.
        let port_node = match ResourceName::parse(&fip.spec.port) {
            Ok(port_name) if !fip.spec.port.is_empty() => {
                let port: velstra_cloud_model::resources::Port = self.typed(&port_name).await?;
                let instances: Vec<Instance> = self.typed_list("", "instances").await?;
                instances
                    .iter()
                    .find(|i| i.spec.ports.iter().any(|p| p == &fip.spec.port))
                    .and_then(|i| i.status.node.clone())
                    .or(port.spec.node.clone())
            }
            _ => None,
        };

        let nodes: Vec<Node> = self.typed_list("", "nodes").await?;
        let gateways: Vec<String> = nodes
            .iter()
            .filter(|n| n.spec.gateway)
            .map(|n| n.meta.name.id().to_string())
            .collect();

        let view = velstra_cloud_model::public::AddressView {
            name: name.to_string(),
            address: fip.spec.address.as_deref().and_then(|a| a.parse().ok()),
            subnet: fip.spec.subnet.clone(),
            subnet_is_external: external,
            delivery: fip.spec.delivery,
            announce: fip.spec.announce,
            port: fip.spec.port.clone(),
        };
        let who_announces = velstra_cloud_model::public::announcer(
            &view,
            network_announce,
            port_node.as_deref(),
            &gateways,
        );

        use velstra_cloud_model::public::{Announcer, Delivery};
        let announced = match &who_announces {
            Announcer::Host(node) => json!({ "from": "host", "nodes": [node] }),
            Announcer::Gateways(nodes) => json!({ "from": "gateway", "nodes": nodes }),
            Announcer::Nowhere(why) => json!({
                "from": null, "nodes": [], "why": why.to_string(),
            }),
        };

        // What the guest must have. Rendered from the same function the
        // metadata service renders from, so what an operator is told here and
        // what the guest was told cannot disagree.
        let guest = view
            .address
            .filter(|_| view.delivery == Delivery::Routed)
            .map(|address| {
                let route = velstra_cloud_model::public::guest_route(address);
                json!({
                    "address": format!("{}/{}", route.address, route.prefix_len),
                    "via": route.via.to_string(),
                    "onLink": route.on_link,
                    "defaultRoute": true,
                })
            });

        let mut answer = json!({
            "address": fip.spec.address,
            "delivery": match view.delivery {
                Delivery::Routed => "Routed",
                Delivery::Nat => "Nat",
            },
            "external": external,
            "port": fip.spec.port,
            "on": port_node,
            "announced": announced,
            // `null` for a translated address: there is nothing for the guest
            // to configure, which is the whole difference between the two.
            "guest": guest,
        });
        // The same rule every other answer keeps: machines are not part of a
        // tenant's view. `on` and the announcing nodes are the operator's half
        // of this explanation; the tenant's half — the address, how it is
        // delivered, what the guest configures — stands on its own.
        if !self.is_operator(who) {
            answer.as_object_mut().unwrap().remove("on");
            if let Some(a) = answer.get_mut("announced").and_then(Value::as_object_mut) {
                a.remove("nodes");
            }
        }
        Ok(answer)
    }

    /// One month's consumption, summed the way a bill is.
    ///
    /// The hourly readings exist for exactly this and were only ever served
    /// raw: forty-nine rows of "at 14:00 you had one guest" that nobody was
    /// going to add up by hand. This adds them up — each reading is one hour
    /// at what the reading says, which is the industry's own arithmetic — and
    /// answers in metric-hours: vCPU-hours, memory-GiB-hours, storage
    /// GiB-hours, address-hours.
    ///
    /// **`hours` is the number of readings, and that is the honest count.** A
    /// cell that was down took no readings; those hours are missing from the
    /// sum rather than invented, and a caller reconciling an invoice can see
    /// the gap (`hours` vs. the hours in the month so far).
    ///
    /// Authorised as a read of the project, so a tenant sums their own bill
    /// and nobody else's.
    pub async fn explain_usage(
        &self,
        name: &ResourceName,
        month: Option<&str>,
        who: &Identity,
    ) -> ApiResult<Value> {
        places::one_of("projects", name)?;
        self.authorize(who, Verb::Read, name).await?;
        let now = Timestamp::now();
        let (year, month_no) = match month {
            Some(text) => {
                let mut halves = text.splitn(2, '-');
                let parsed = (
                    halves.next().and_then(|y| y.parse::<i64>().ok()),
                    halves.next().and_then(|m| m.parse::<u32>().ok()),
                );
                match parsed {
                    (Some(y), Some(m)) if (1..=12).contains(&m) => (y, m),
                    _ => {
                        return Err(ApiError::invalid(format!(
                            "month is spelled 2026-08, and was {text:?}"
                        ))
                        .at("month"));
                    }
                }
            }
            None => {
                let days = now.0 / 86_400_000;
                // Civil-from-days (Howard Hinnant's algorithm), which is how a
                // millisecond timestamp becomes "which month" without pulling a
                // calendar crate in for one division.
                let z = days as i64 + 719_468;
                let era = z.div_euclid(146_097);
                let doe = z.rem_euclid(146_097);
                let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
                let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
                let mp = (5 * doy + 2) / 153;
                let m = if mp < 10 { mp + 3 } else { mp - 9 };
                let y = yoe + era * 400 + i64::from(m <= 2);
                (y, m as u32)
            }
        };
        // The month's bounds, in the same civil arithmetic, run forward.
        let days_from = |y: i64, m: u32| -> i64 {
            let y = if m <= 2 { y - 1 } else { y };
            let era = y.div_euclid(400);
            let yoe = y.rem_euclid(400);
            let mp = if m > 2 { m - 3 } else { m + 9 } as i64;
            let doy = (153 * mp + 2) / 5;
            era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468
        };
        let start = Timestamp(days_from(year, month_no) as u64 * 86_400_000);
        let (next_y, next_m) = if month_no == 12 {
            (year + 1, 1)
        } else {
            (year, month_no + 1)
        };
        let end = Timestamp(days_from(next_y, next_m) as u64 * 86_400_000);

        let records = self.readings_between(name, start, end).await?;
        let mut hours: u64 = 0;
        let mut vcpu_hours: u64 = 0;
        let mut memory_mib_hours: u64 = 0;
        let mut volume_gib_hours: u64 = 0;
        let mut instance_hours: u64 = 0;
        let mut floating_ip_hours: u64 = 0;
        // The four that were counted and never billed. A quota dimension the
        // platform tracks and the billing answer omits is worse than one it
        // does not track at all: the operator sees a number on the project and
        // no line for it on the bill, and has no way to tell whether that is a
        // pricing decision or a bug.
        let mut load_balancer_hours: u64 = 0;
        let mut device_hours: u64 = 0;
        let mut snapshot_gib_hours: u64 = 0;
        let mut backup_gib_hours: u64 = 0;
        // The one line on a cloud bill that is a flow rather than a level.
        // Summed, never differenced: each reading already holds its own
        // interval's traffic, so a month is the sum of its hours and a gap in
        // the readings is a gap in the bill rather than a number invented from
        // two ends of it.
        let mut rx_bytes: u64 = 0;
        let mut tx_bytes: u64 = 0;
        for r in &records {
            if r.spec.at.0 < start.0 || r.spec.at.0 >= end.0 {
                continue;
            }
            hours += 1;
            vcpu_hours += u64::from(r.spec.used.vcpus);
            memory_mib_hours += r.spec.used.memory_mib;
            volume_gib_hours += r.spec.used.volume_gib;
            instance_hours += u64::from(r.spec.used.instances);
            floating_ip_hours += u64::from(r.spec.used.floating_ips);
            load_balancer_hours += u64::from(r.spec.used.load_balancers);
            device_hours += u64::from(r.spec.used.devices);
            snapshot_gib_hours += r.spec.used.snapshot_gib;
            backup_gib_hours += r.spec.used.backup_gib;
            rx_bytes = rx_bytes.saturating_add(r.spec.traffic.rx_bytes);
            tx_bytes = tx_bytes.saturating_add(r.spec.traffic.tx_bytes);
        }
        // How many billable hours the month has held so far, so a gap is a
        // number and not a suspicion.
        let elapsed_ms = now.0.clamp(start.0, end.0).saturating_sub(start.0);
        Ok(json!({
            "month": format!("{year:04}-{month_no:02}"),
            "hours": hours,
            "hoursInMonthSoFar": elapsed_ms / velstra_cloud_model::usage::INTERVAL_MS,
            "vcpuHours": vcpu_hours,
            "memoryGibHours": memory_mib_hours / 1024,
            "volumeGibHours": volume_gib_hours,
            "instanceHours": instance_hours,
            "floatingIpHours": floating_ip_hours,
            "loadBalancerHours": load_balancer_hours,
            "deviceHours": device_hours,
            "snapshotGibHours": snapshot_gib_hours,
            "backupGibHours": backup_gib_hours,
            "rxBytes": rx_bytes,
            "txBytes": tx_bytes,
        }))
    }

    /// The cell as numbers, in Prometheus' text format.
    ///
    /// What a person watches the overview for, made scrapeable — because
    /// production is when nobody is watching the overview. Deliberately small:
    /// the numbers an alert would fire on (a silent node, a full pool, guests
    /// off their asked state), not a metric per field. An operator's read,
    /// like the overview it mirrors: these lines carry machine names.
    pub async fn metrics(&self, who: &Identity) -> ApiResult<String> {
        self.authorize_for(who, Verb::Read, &ResourceName::parse("nodes/any")?, "nodes")
            .await?;
        let now = Timestamp::now();
        let mut out = String::new();
        use std::fmt::Write;

        let nodes: Vec<Node> = self.typed_list("", "nodes").await?;
        let _ = writeln!(out, "# TYPE velstra_node_heartbeat_age_seconds gauge");
        for n in &nodes {
            let age = now.0.saturating_sub(n.status.last_heartbeat.0) / 1000;
            let _ = writeln!(
                out,
                "velstra_node_heartbeat_age_seconds{{node=\"{}\"}} {age}",
                n.meta.name.id()
            );
        }
        let _ = writeln!(out, "# TYPE velstra_node_memory_mib gauge");
        for n in &nodes {
            let _ = writeln!(
                out,
                "velstra_node_memory_mib{{node=\"{}\",kind=\"capacity\"}} {}",
                n.meta.name.id(),
                n.status.capacity.memory_mib
            );
            let _ = writeln!(
                out,
                "velstra_node_memory_mib{{node=\"{}\",kind=\"allocated\"}} {}",
                n.meta.name.id(),
                n.status.allocated.memory_mib
            );
        }

        let pools: Vec<Resource<PoolSpec, PoolStatus>> = self.typed_list("", "pools").await?;
        let _ = writeln!(out, "# TYPE velstra_pool_gib gauge");
        for p in &pools {
            for (kind, v) in [
                ("capacity", p.status.capacity_gib),
                ("allocated", p.status.allocated_gib),
            ] {
                let _ = writeln!(
                    out,
                    "velstra_pool_gib{{pool=\"{}\",kind=\"{kind}\"}} {v}",
                    p.meta.name.id()
                );
            }
        }

        // Guests by state, cell-wide — and, the alertable one, how many are
        // not in the state they were asked for.
        let instances: Vec<Instance> = self.typed_list("", "instances").await?;
        let mut by_state: BTreeMap<String, u64> = BTreeMap::new();
        let mut drifting = 0u64;
        for i in &instances {
            *by_state.entry(format!("{:?}", i.status.state)).or_default() += 1;
            let wants_running =
                i.spec.desired_state == velstra_cloud_model::resources::DesiredState::Running;
            let is_running =
                i.status.state == velstra_cloud_model::resources::InstanceState::Running;
            if wants_running != is_running && i.meta.deleted_at.is_none() {
                drifting += 1;
            }
        }
        let _ = writeln!(out, "# TYPE velstra_instances gauge");
        for (state, n) in &by_state {
            let _ = writeln!(out, "velstra_instances{{state=\"{state}\"}} {n}");
        }
        let _ = writeln!(out, "# TYPE velstra_instances_off_desired_state gauge");
        let _ = writeln!(out, "velstra_instances_off_desired_state {drifting}");

        // The store's high-water mark: rising fast is the alarm the quota
        // incident would have fired.
        if let Ok(rev) = self.inner.store.revision().await {
            let _ = writeln!(out, "# TYPE velstra_store_revision counter");
            let _ = writeln!(out, "velstra_store_revision {}", rev.0);
        }
        // What this instance has been asked to do. Every other metric here is
        // about the cell; these are about the API itself, which is the half an
        // operator needs when the question is "is it slow" or "who is
        // hammering it".
        out.push_str(&self.inner.requests.text());
        Ok(out)
    }

    /// The request counters, for the layer that fills them.
    pub fn requests(&self) -> &Requests {
        &self.inner.requests
    }

    /// What maintenance is planned for one node, and what it will cost.
    ///
    /// The question an operator asks *before* the window opens: is anything
    /// scheduled, will the guests move, and — the one that matters — which of
    /// them cannot. A guest holding a passed-through device is bound to this
    /// machine and will be stopped rather than moved, and finding that out
    /// while the machine is on a trolley is finding it out too late.
    pub async fn explain_maintenance(
        &self,
        name: &ResourceName,
        who: &Identity,
    ) -> ApiResult<Value> {
        places::one_of("nodes", name)?;
        self.authorize(who, Verb::Read, name).await?;
        let node: Node = self.typed(name).await?;
        let here = node.meta.name.id().to_string();
        let now = velstra_cloud_model::meta::Timestamp::now();

        let (views, unread) = self.windows(now).await?;
        let is_unread = |name: &str| unread.iter().any(|u| u.name == name);
        let open = velstra_cloud_model::maintenance::open_on(&here, &views, now);
        let next = velstra_cloud_model::maintenance::next_on(&here, &views, now);

        let describe = |w: &velstra_cloud_model::maintenance::WindowView| {
            json!({
                "window": w.name,
                "startsAt": w.starts_at.0,
                "endsAt": w.ends_at().0,
                "minutes": w.minutes,
                // `null` is "nobody can say", and then no guest is moved.
                "drain": (!is_unread(&w.name)).then_some(w.drain),
                "note": w.note,
                "opensInMinutes": velstra_cloud_model::maintenance::opens_in_minutes(w, now),
            })
        };

        // What the drain would cost, computed whether or not one is running:
        // the answer is only useful *before* somebody commits to the window,
        // and after it has opened it is too late to be told.
        //
        // Any open window that says so drains the node, not only the one shown.
        let draining =
            velstra_cloud_model::maintenance::draining(&here, &views, now) || node.spec.evacuate;
        let (going, stranded) = if draining || next.is_some_and(|w| w.drain) {
            let all: Vec<Instance> = self.typed_list("", "instances").await?;
            let nodes = self.nodes_with_promises().await?;
            let mine: Vec<&Instance> = all
                .iter()
                .filter(|i| {
                    i.status.node.as_deref() == Some(here.as_str())
                        && i.status.state == velstra_cloud_model::resources::InstanceState::Running
                        && !i.meta.is_deleting()
                })
                .collect();
            let others: Vec<&Node> = nodes
                .iter()
                .filter(|n| n.meta.name.id() != here && !n.meta.is_deleting())
                .collect();
            // By image, because a node files the bytes under their digest and only
            // the object says which that is.
            let mut scratch = Scratch::default();
            let mut holding: BTreeMap<String, Vec<String>> = BTreeMap::new();
            for guest in &mine {
                let image = &guest.spec.image;
                if !holding.contains_key(image) {
                    let nodes = self.image_cached_on(image, &mut scratch).await?;
                    holding.insert(image.clone(), nodes);
                }
            }
            let cached = |image: &str| holding.get(image).cloned().unwrap_or_default();
            let migrations: Vec<
                velstra_cloud_model::resources::Resource<
                    velstra_cloud_model::migration::MigrationSpec,
                    velstra_cloud_model::migration::MigrationStatus,
                >,
            > = self.typed_list("", "migrations").await?;
            let moving: Vec<String> = migrations
                .iter()
                .filter(|m| velstra_cloud_model::migration::is_open(m))
                .map(|m| m.spec.instance.clone())
                .collect();
            let ports: Vec<velstra_cloud_model::resources::Port> =
                self.typed_list("", "ports").await?;
            let subnets: Vec<velstra_cloud_model::resources::Subnet> =
                self.typed_list("", "subnets").await?;
            let footprint_of = |guest: &Instance| {
                velstra_cloud_model::reconcile::Footprint::of(guest, &all, &ports, &subnets)
            };
            let closed = velstra_cloud_model::maintenance::closed_now(&views, now);
            velstra_cloud_model::migration::evacuate(
                &node,
                &mine,
                &others,
                &cached,
                &moving,
                &footprint_of,
                &|to| velstra_cloud_model::migration::out_of_service(to, &closed, now),
            )
        } else {
            (Vec::new(), Vec::new())
        };

        Ok(json!({
            "node": here,
            "open": open.map(describe),
            "next": next.map(describe),
            // Whether the guests are being asked to leave right now, from
            // either source: the switch an operator flipped, or a window that
            // is open with `drain` set.
            "draining": draining,
            // Windows that may be this node's and cannot be read. Somebody who
            // waits for a drain has to be told that none is coming from these.
            "unreadableWindows": unread
                .iter()
                .filter(|u| u.may_be("spec/node", &here))
                .map(|u| u.name.as_str())
                .collect::<Vec<_>>(),
            "willMove": going.iter().map(|h| json!({
                "instance": h.instance,
                "to": h.to_node,
            })).collect::<Vec<_>>(),
            // The half that decides whether tonight goes well. A guest that
            // cannot move will be stopped when the machine is, and the reason
            // is on each line rather than in a footnote.
            "cannotMove": stranded.iter().map(|s| json!({
                "instance": s.instance,
                // Every node's verdict, not a flattened "no host found": the
                // remedy for "node-b is a generation too old" and the remedy
                // for "it holds a GPU" are nothing like each other.
                "why": s.refusals.iter().map(|(node, why)| json!({
                    "node": node,
                    "detail": why.to_string(),
                })).collect::<Vec<_>>(),
            })).collect::<Vec<_>>(),
        }))
    }

    async fn refuse_a_disk_that_is_not_free(&self, spec: &Value) -> ApiResult<()> {
        let Some(osds) = spec.get("osds").and_then(Value::as_array) else {
            return Ok(());
        };
        if osds.is_empty() {
            return Ok(());
        }
        let nodes: Vec<Node> = self.typed_list("", "nodes").await?;
        for (at, osd) in osds.iter().enumerate() {
            let (Some(node), Some(device)) = (
                osd.get("node").and_then(Value::as_str),
                osd.get("device").and_then(Value::as_str),
            ) else {
                continue;
            };
            let Some(reporting) = nodes.iter().find(|n| n.meta.name.id() == node) else {
                continue;
            };
            // Already an OSD is the answer "this one is doing the job", not a
            // refusal — and it is the ordinary state of every disk in a cluster
            // that is already up, so refusing it would make a settled spec
            // un-editable.
            let Some(disk) = reporting
                .status
                .devices
                .iter()
                .find(|d| d.path == device || d.kernel_name == device)
            else {
                continue;
            };
            if matches!(disk.state, velstra_cloud_model::ceph::DeviceUse::Osd { .. }) {
                continue;
            }
            // The lab waiver, and only for the one refusal that is an opinion:
            // a removable disk asked for with `evenIfUnsuitable` is the
            // operator overriding taste, not safety. Everything else —
            // filesystems, mounts, the root disk — still refuses.
            if osd.get("even_if_unsuitable").and_then(Value::as_bool) == Some(true)
                && matches!(
                    disk.state,
                    velstra_cloud_model::ceph::DeviceUse::Unsuitable { .. }
                )
            {
                continue;
            }
            if let Err(why) = velstra_cloud_model::ceph::may_consume(disk) {
                return Err(
                    ApiError::invalid(format!("{node} will not give up {device}: {why}"))
                        .at(format!("spec.osds[{at}].device")),
                );
            }
        }
        Ok(())
    }

    /// An attachment names two objects that are there.
    ///
    /// Found by walking the platform as a customer: an attachment whose
    /// `spec.volume` named a volume that had never been created was accepted,
    /// written down, and left for a node to act on — which it cannot. It joins
    /// nothing to nothing, for ever, and says so nowhere.
    ///
    /// The other end was refused already, by accident rather than on purpose:
    /// [`Api::settle_node`] needs the guest's machine and turns away what it
    /// cannot find, so a mistyped guest was answered *"… is not on a node yet,
    /// so there is no node to open the volume"* — a sentence about placement,
    /// addressed to somebody who got a name wrong. Asking here, first, leaves
    /// that sentence for the case it was written for: a guest that really does
    /// exist and has not been placed yet.
    ///
    /// Only ever reached for references the caller may already read:
    /// `authorize_references` runs before this and refuses anything belonging
    /// to a project that is not theirs, so "there is no such volume" can only
    /// ever be said about a name that is theirs to ask about.
    async fn refuse_an_attachment_to_something_that_is_not_there(
        &self,
        spec: &Value,
    ) -> ApiResult<()> {
        for (field, kind, what) in [
            ("volume", "volumes", "disk"),
            ("instance", "instances", "guest"),
        ] {
            let Some(named) = spec.get(field).and_then(Value::as_str) else {
                continue;
            };
            if named.is_empty() {
                continue;
            }
            let Ok(collection) = self.collection(kind) else {
                continue;
            };
            // A name that does not parse is somebody's typo too, and is refused
            // by the same sentence rather than waved through as "not a name I
            // can look up".
            let there = match ResourceName::parse(named) {
                Ok(name) if name.collection() == kind => {
                    matches!(collection.get(&name.to_string()).await, Ok(Some(_)))
                }
                _ => false,
            };
            if !there {
                return Err(ApiError::new(
                    Code::FailedPrecondition,
                    format!(
                        "there is no {what} called `{named}`. An attachment joins a disk to a \
                         guest, and one naming something that is not there would be opened by \
                         nobody, for ever."
                    ),
                )
                .at(format!("spec.{field}")));
            }
        }
        Ok(())
    }

    /// A guest's root disk is one nothing else is holding.
    ///
    /// Booting from a volume makes it the guest's root: the machine opens it
    /// read-write at start and keeps it open for as long as it runs. Two
    /// machines with the same disk open is the corruption an attachment's
    /// finalizer exists to prevent, and a *boot* disk is no different for being
    /// first — so the same volume may not also be attached, and no second guest
    /// may boot from it.
    ///
    /// Asked at the door because every part of it is knowable there, and
    /// because the alternative is a guest that starts, writes, and finds out
    /// later. What is deliberately *not* asked here is whether the machine that
    /// ends up running this guest can reach the volume's pool: at create time
    /// there is no machine yet. That is the scheduler's question, and it is
    /// answered where placement is decided.
    async fn refuse_a_boot_volume_that_is_not_free(
        &self,
        parent: &str,
        instance: &ResourceName,
        spec: &Value,
    ) -> ApiResult<()> {
        let Some(asked) = spec.get("boot_volume").and_then(Value::as_str) else {
            return Ok(());
        };
        if asked.is_empty() {
            return Ok(());
        }
        // Its own project's, and said as such. A name from somewhere else is a
        // typo far more often than it is an attempt at anything, and the
        // sentence that helps is the one that says where it looked.
        let home = if parent.is_empty() {
            String::new()
        } else {
            parent.to_string()
        };
        if !asked.starts_with(&format!("{home}/volumes/")) {
            return Err(ApiError::invalid(format!(
                "a guest boots from a volume in its own project. `{asked}` is not one of \
                 {home}'s."
            ))
            .at("spec.bootVolume"));
        }

        let Ok(volumes) = self.collection("volumes") else {
            return Ok(());
        };
        if !matches!(volumes.get(asked).await, Ok(Some(_))) {
            return Err(ApiError::new(
                Code::FailedPrecondition,
                format!(
                    "there is no volume called `{asked}`. A guest that boots from one needs it \
                     to exist first — make the volume, from an image if it is to be bootable, \
                     and name it here."
                ),
            )
            .at("spec.bootVolume"));
        }

        // Held by an attachment, which is the same disk open twice.
        if let Ok(attachments) = self.collection("attachments") {
            let held = attachments.list().await.unwrap_or_default();
            if let Some(holder) = held.iter().find(|a| {
                a.get("spec")
                    .and_then(|s| s.get("volume"))
                    .and_then(Value::as_str)
                    == Some(asked)
            }) {
                let by = holder
                    .get("meta")
                    .and_then(|m| m.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or("something");
                return Err(ApiError::new(
                    Code::FailedPrecondition,
                    format!(
                        "`{asked}` is attached by {by}, and a root disk is opened read-write for \
                         as long as the guest runs. Detach it first, or boot from another volume."
                    ),
                )
                .at("spec.bootVolume"));
            }
        }

        // Held by another guest's boot.
        if let Ok(instances) = self.collection("instances") {
            let guests = instances.list().await.unwrap_or_default();
            if let Some(other) = guests.iter().find(|g| {
                g.get("spec")
                    .and_then(|s| s.get("boot_volume"))
                    .and_then(Value::as_str)
                    == Some(asked)
                    && g.get("meta")
                        .and_then(|m| m.get("name"))
                        .and_then(Value::as_str)
                        != Some(instance.to_string().as_str())
            }) {
                let by = other
                    .get("meta")
                    .and_then(|m| m.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or("another guest");
                return Err(ApiError::new(
                    Code::FailedPrecondition,
                    format!(
                        "{by} already boots from `{asked}`. Two machines with the same root disk \
                         open is the way to lose what is on it."
                    ),
                )
                .at("spec.bootVolume"));
            }
        }
        Ok(())
    }

    /// A disk on one machine cannot be opened by a guest on another.
    ///
    /// The volume names a pool, the pool may name the machine its bytes are on,
    /// and the instance names the machine it runs on. When those two machines
    /// are different the attachment can never succeed, and until this refusal
    /// existed the platform accepted it, wrote it down, and let the node answer
    /// `Could not open '/var/lib/velstra/pool/…qcow2': No such file or
    /// directory` — the only sentence anybody ever saw, addressed to a tenant
    /// who may list neither pools nor nodes and so could not have chosen
    /// differently. The way out was to delete the guest and make another until
    /// the scheduler happened to agree with the storage.
    ///
    /// Said at the door, and said differently to each reader. To an operator,
    /// naming both machines, because pinning the guest is the fix and the names
    /// are the fact that makes it work. To a tenant, naming neither: the
    /// sentence this refusal replaced told a customer which hypervisor runs
    /// their guest — the leak [`Api::redact_for`] exists to prevent — and then
    /// advised them to move it, which a tenant may not do.
    async fn refuse_a_disk_the_guest_cannot_reach(
        &self,
        parent: &str,
        spec: &Value,
        who: &Identity,
    ) -> ApiResult<()> {
        let (Some(volume), Some(instance)) = (
            spec.get("volume").and_then(Value::as_str),
            spec.get("instance").and_then(Value::as_str),
        ) else {
            return Ok(());
        };
        let Ok(volumes) = self.collection("volumes") else {
            return Ok(());
        };
        let Ok(Some(volume_doc)) = volumes.get(volume).await else {
            return Ok(());
        };
        // The pool the volume actually landed in, which the platform chooses
        // when the tenant names none — so this is read from the object rather
        // than from what was asked for.
        let pool = volume_doc
            .get("spec")
            .and_then(|s| s.get("pool"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        if pool.is_empty() {
            return Ok(());
        }
        let Ok(pools) = self.collection("pools") else {
            return Ok(());
        };
        let full = if pool.contains('/') {
            pool.to_string()
        } else {
            format!("pools/{pool}")
        };
        let Ok(Some(pool_doc)) = pools.get(&full).await else {
            return Ok(());
        };
        let holds = pool_doc
            .get("spec")
            .and_then(|s| s.get("node"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        // A pool that has not said where it is is taken to be reachable
        // everywhere. Guessing the other way would refuse every attachment on
        // every cell that has not been told, which is every cell today.
        if holds.is_empty() {
            return Ok(());
        }
        let Ok(instances) = self.collection("instances") else {
            return Ok(());
        };
        let Ok(Some(instance_doc)) = instances.get(instance).await else {
            return Ok(());
        };
        // Where it *is*, then where it was asked to be: a guest that has not
        // started yet has only the second, and a pinned guest has both.
        let runs_on = instance_doc
            .get("status")
            .and_then(|s| s.get("node"))
            .and_then(Value::as_str)
            .or_else(|| {
                instance_doc
                    .get("spec")
                    .and_then(|s| s.get("node"))
                    .and_then(Value::as_str)
            })
            .unwrap_or_default();
        if runs_on.is_empty() || runs_on == holds {
            return Ok(());
        }
        let _ = parent;
        // What each reader can act on is what each reader is told. An operator
        // pins the guest, so the machines are the useful half. A tenant can do
        // neither of those things, but the pool *is* theirs — a field they
        // filled in on their own volume — so that is the half they get.
        let why = if self.may_see_machines(who) {
            format!(
                "{volume} is on {holds} and {instance} runs on {runs_on}, \
                 so {runs_on} cannot open it. Put the guest on {holds}, \
                 or make the volume in a pool both machines can reach."
            )
        } else {
            format!(
                "{volume} is in pool {pool}, which only one machine can reach, and \
                 {instance} does not run on that machine — so it cannot open the disk. \
                 Make the disk in a different pool, or ask an operator to move the guest."
            )
        };
        Err(ApiError::new(Code::FailedPrecondition, why).at("spec.volume"))
    }

    /// An image **is** its bytes, and a patch does not change them.
    ///
    /// Content-addressed and immutable is what the model says, what the console
    /// blurb says, and what the Signature column means — and nothing enforced
    /// it. A patch could point a name every guest built from it already carries
    /// at different bytes, leaving `spec.signature` standing over a digest
    /// nobody signed.
    ///
    /// Not a blanket refusal of any patch carrying `digest`: the console's edit
    /// form offers the box, so every save would come back refused and images
    /// would be uneditable — the scar `Document::Part` records. Sending back
    /// what is already there is not a change.
    ///
    /// Compared **parsed**, so that correcting an old object's spelling —
    /// `SHA256:AB…` to `sha256:ab…` — is the same digest and goes through. A
    /// case-only difference is not different bytes.
    async fn refuse_a_new_digest(&self, name: &ResourceName, spec: &Value) -> ApiResult<()> {
        use velstra_cloud_model::images::Digest;
        let Some(asked) = spec.get("digest").and_then(Value::as_str) else {
            return Ok(());
        };
        let stored: velstra_cloud_model::resources::Image = self.typed(name).await?;
        let same = match (Digest::parse(asked), Digest::parse(&stored.spec.digest)) {
            (Some(a), Some(b)) => a.value() == b.value(),
            // One of them is not a digest at all — a legacy object, or a value
            // this patch is trying to correct. Fall back to the raw comparison
            // so such an object stays editable.
            _ => asked == stored.spec.digest,
        };
        if same {
            return Ok(());
        }
        Err(ApiError::invalid(format!(
            "{name} is {}: the digest is this object's identity, and every guest built from it \
             holds that name. Changing it points a name instances already carry at different \
             bytes, and leaves spec.signature standing over a digest nobody signed. Publish \
             another image and retire this one.",
            stored.spec.digest
        ))
        .at("spec.digest"))
    }

    async fn refuse_a_new_source(&self, name: &ResourceName, spec: &Value) -> ApiResult<()> {
        let asked = |field: &str| -> Option<Option<String>> {
            spec.get(field).map(|value| match value {
                Value::String(s) if !s.is_empty() => Some(s.clone()),
                _ => None,
            })
        };
        let (snapshot, image) = (asked("source_snapshot"), asked("source_image"));
        if snapshot.is_none() && image.is_none() {
            return Ok(());
        }
        let stored: Volume = self.typed(name).await?;

        // Sending back what is already there is not a change. A client that
        // read an object and is writing part of it back must not be refused for
        // carrying a field it did not touch.
        if let Some(asked) = snapshot
            && asked != stored.spec.source_snapshot
        {
            let what = asked.unwrap_or_else(|| "nothing".to_string());
            return Err(ApiError::invalid(format!(
                "{name} cannot be restored in place from {what}: writing a snapshot back over the \
                 volume it came from would overwrite whatever a guest has open, and asking for it \
                 again — which every resync does — would undo everything written since. Create a \
                 volume with spec.sourceSnapshot set to the copy you want and attach that instead"
            ))
            .at("spec.sourceSnapshot"));
        }
        if let Some(asked) = image
            && asked != stored.spec.source_image
        {
            return Err(ApiError::invalid(format!(
                "{name} was cloned when it was created, and spec.sourceImage says what from; \
                 changing it now re-clones nothing and would describe a volume that does not \
                 exist — make a new volume from the image you want"
            ))
            .at("spec.sourceImage"));
        }
        Ok(())
    }

    /// A volume's pool is where its bytes are, and re-pointing it moves none.
    ///
    /// This was accepted until now, and what it produced was worse than a
    /// refusal. A pool agent watches for `spec.pool == its own name` and claims
    /// what it finds by writing `status.pool`. Change the spec and the old
    /// pool's filter stops matching, so it lets go without being asked; the new
    /// pool's filter matches, sees a volume another pool still has claimed, and
    /// declines to touch something that is not its own. The volume then sits
    /// there converging on nothing, its bytes intact and unmanaged on a disk
    /// nobody is looking at any more, with no condition, no event and no log
    /// line saying so — because from every component's point of view it did
    /// exactly the right thing.
    ///
    /// So it is refused here, where the answer is still a form somebody has
    /// open, and the refusal names the way that does work.
    /// A volume whose pool this cell does not have would never become real.
    ///
    /// Shape is not enough here. A pool agent watches for volumes naming *its*
    /// id, so a volume naming a pool that is not there is claimed by nobody: it
    /// sits with an empty status and `provisioned: false` for ever, and there is
    /// nothing on the object, in any log, or in any answer to say why. It is the
    /// quietest way this platform can fail, and the fix is one list at the
    /// moment somebody is still asking.
    ///
    /// Named in the refusal, because the usual cause is a spelling — `local`
    /// against `pools/local` — and a message that says which pools exist ends
    /// the guessing.
    /// Choose the pool for a volume whose caller named none, and write it down.
    ///
    /// Which pool holds a volume's bytes is the platform's business, not the
    /// customer's — no tenant of any large provider names a storage pool, and
    /// this one *could not*: pools are the cell's own, refused to a tenant's
    /// list, so the form asked for a name the caller had no way to learn.
    ///
    /// Worse than the awkwardness was the failure. An **empty** pool slipped
    /// past the wrong-pool guard, matched no pool agent's filter, and the
    /// volume sat unprovisioned for ever with an empty status — the quietest
    /// failure this platform has, reachable by leaving a field blank.
    ///
    /// The choice: among pools that are accepting, the one with the most room
    /// left. Settled **at create and stored**, like a family reference or a
    /// backup's node, so the object records where its bytes are and the answer
    /// cannot drift with the pool population. An operator who wants a specific
    /// pool still names it, and is still checked against what exists.
    /// The VNI, the MTU, and the CIDR nobody should have to choose.
    ///
    /// A tenant of any provider clicks "new network" and gets one. Here they were
    /// asked for a **VXLAN network identifier** — a number whose only correct
    /// value is "one nothing else in this cell uses", which a tenant cannot know
    /// and has no business knowing. The model's own comment says as much: "the
    /// VNI on the Velstra fabric, assigned by the controller from the cell's
    /// range, never chosen by a tenant." The form asked anyway.
    ///
    /// Chosen from what exists rather than from a counter: a counter is state to
    /// keep, to lose, and to disagree with reality after a restore. The smallest
    /// free number above the floor is a fact about the cell, recomputed every
    /// time and correct after anything.
    /// Create one object the platform decided on, with no authorisation and no
    /// quota check.
    ///
    /// Both omissions are deliberate and both are the point. The caller has
    /// already been authorised for the thing they *asked* for; a default network
    /// made on their behalf is the platform's own act, and asking whether they
    /// may create a network would refuse a viewer their machine's NIC. The quota
    /// is counted over what a project holds, and these are not what a customer
    /// meant to spend it on.
    async fn make(&self, name: &str, kind: &str, spec: Value) -> ApiResult<()> {
        self.make_marked(None, name, kind, spec).await
    }

    /// The same, marked as made *for* one object.
    ///
    /// The mark is what lets it be collected again. A port minted for a guest is
    /// the platform's own object: nobody asked for it, nobody knows its name,
    /// and when the guest goes there is nothing left that would ever think to
    /// remove it. Six of them accumulated in one project over an afternoon of
    /// testing, each holding an address, and — until the datapath learned to
    /// take things away — each leaving a gateway behind on a bridge.
    ///
    /// Same label the disk controller uses, for the same reason: only work this
    /// platform made is work this platform may remove.
    async fn make_for(
        &self,
        owner: &ResourceName,
        name: &str,
        kind: &str,
        spec: Value,
    ) -> ApiResult<()> {
        self.make_marked(Some(owner), name, kind, spec).await
    }

    /// The network a project gets with its first guest, against the numbers it
    /// was given one of.
    async fn make_the_default_network(
        &self,
        name: &str,
        spec: Value,
        numbers: velstra_cloud_store::Admission,
    ) -> ApiResult<u64> {
        let sent = spec["vni"].as_u64().unwrap_or_default();
        let meta = Meta::new(ResourceName::parse(name)?, self.inner.placement.clone());
        let meta = serde_json::to_value(meta).expect("meta always serialises");
        let networks = self.collection("networks")?;
        match networks.create_admitted(meta, spec, numbers).await {
            Ok(_) => Ok(sent),
            // Another guest of this project came first, and its network serves.
            Err(e) if e.code == Code::AlreadyExists => {
                let first = networks.get(name).await?;
                Ok(first
                    .and_then(|n| n["spec"]["vni"].as_u64())
                    .unwrap_or(sent))
            }
            Err(e) => Err(e),
        }
    }

    async fn make_marked(
        &self,
        owner: Option<&ResourceName>,
        name: &str,
        kind: &str,
        spec: Value,
    ) -> ApiResult<()> {
        let parsed = ResourceName::parse(name)?;
        let mut object = Meta::new(parsed, self.inner.placement.clone());
        if let Some(owner) = owner {
            object.labels.insert(
                velstra_cloud_model::resources::MINTED_FOR.to_string(),
                owner.to_string(),
            );
        }
        let meta = serde_json::to_value(object).expect("meta always serialises");
        match self.collection(kind)?.create(meta, spec).await {
            Ok(_) => Ok(()),
            // Two guests created at once both find no default network and both
            // make one. The loser takes the winner's, which is the right answer
            // and the reason this is not a transaction.
            Err(e) if e.code == Code::AlreadyExists => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// Give a guest with no ports a wire, making the project's default network
    /// if it has none.
    ///
    /// The largest gap between this platform and one somebody would buy. A
    /// customer who wanted one machine had to create a **network**, then a
    /// **subnet** on it, then a **port** on that, in that order, and only then
    /// the guest — four objects and a dependency order, none of which they asked
    /// about. Every provider hands you a default network and puts the NIC on the
    /// machine; the parts stay there for whoever needs them.
    ///
    /// So: no ports named means "give it the usual one". The default network,
    /// its subnet and the port are made once per project, and after that reused
    /// — a second guest joins the first one's network, which is what makes two
    /// machines in a project able to talk without anybody configuring anything.
    ///
    /// A guest that genuinely wants no network says so by sending `ports: []`.
    /// Saying nothing and saying "none" are different requests, and only the
    /// **sent** body can tell them apart: the parsed spec renders both as an
    /// empty list. So the raw body is what is asked, and a field nobody invented
    /// carries the meaning.
    async fn settle_default_network(
        &self,
        guest: &ResourceName,
        parent: &str,
        sent: Option<&Value>,
        spec: &mut Value,
    ) -> ApiResult<()> {
        if parent.is_empty() {
            return Ok(());
        }
        let named_ports = sent
            .and_then(|s| s.get("ports"))
            .and_then(Value::as_array)
            .is_some_and(|p| !p.is_empty());
        let asked = spec
            .get("networks")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();

        if !asked.is_empty() {
            if named_ports {
                return Err(ApiError::invalid(
                    "name networks or name ports, not both: they are two answers to one \
                     question, and picking one silently is how a machine ends up on a network \
                     nobody asked for",
                )
                .at("spec.networks"));
            }
            let mut minted = Vec::new();
            for entry in &asked {
                let Some(network) = entry.as_str().filter(|n| !n.is_empty()) else {
                    return Err(ApiError::invalid(
                        "a network is named, as in `projects/p1/networks/default`",
                    )
                    .at("spec.networks"));
                };
                minted.push(Value::String(
                    self.mint_a_port_on(guest, parent, network).await?,
                ));
            }
            spec["ports"] = Value::Array(minted);
            // Consumed: what gets stored is `ports`. Two fields describing one
            // set of interfaces is two fields that drift.
            spec["networks"] = json!([]);
            return Ok(());
        }
        spec["networks"] = json!([]);

        // Named some: theirs. Named none at all: ours. Named an empty list: a
        // guest on no network, which the console already warns about.
        match sent.and_then(|s| s.get("ports")).and_then(Value::as_array) {
            Some(named) if !named.is_empty() => return Ok(()),
            Some(_) => return Ok(()),
            None => {}
        }

        let network = format!("{parent}/networks/default");
        let subnet = format!("{parent}/subnets/default");

        if self
            .collection("networks")?
            .get(&network)
            .await
            .ok()
            .flatten()
            .is_none()
        {
            let mut net = json!({ "mtu": 1450, "vni": 0 });
            let numbers = self.numbers_of_networks().await?;
            self.settle_network(&mut net).await?;
            let vni = self
                .make_the_default_network(&network, net, numbers)
                .await?;
            // A range that is this project's and nobody else's. Derived from the
            // VNI rather than counted, so two cells restoring from a backup do
            // not hand out the same /24 to different tenants.
            let cidr = format!("10.{}.{}.0/24", (vni / 256) % 256, vni % 256);
            let gateway = cidr.replace(".0/24", ".1");
            self.make(
                &subnet,
                "subnets",
                json!({
                    "network": network,
                    "cidr": cidr,
                    "gateway": gateway,
                    "dns": [],
                    "reserved": []
                }),
            )
            .await?;
        }

        let port = format!("{parent}/ports/{}", minted("ports"));
        self.make_for(
            guest,
            &port,
            "ports",
            json!({ "network": network, "subnet": subnet, "security_groups": [] }),
        )
        .await?;
        spec["ports"] = json!([port]);
        Ok(())
    }

    /// One port where a guest was asked to be: a network, or one of its subnets.
    ///
    /// Two spellings for one question, the same way `image` takes a family or a
    /// concrete build. A network is what most people mean — "put it on my
    /// network" — and it is a complete answer exactly when that network has one
    /// subnet. A subnet is the answer when it does not, and it is the more
    /// precise one: a subnet is where the range an address comes out of lives.
    ///
    /// Whichever is named has to be this project's. `make` does not authorise —
    /// it is for objects the platform decided on — so a name from somewhere else
    /// would mint a port in a stranger's project on their behalf, which is the
    /// whole hole. Checked here rather than trusted.
    async fn mint_a_port_on(
        &self,
        guest: &ResourceName,
        parent: &str,
        asked: &str,
    ) -> ApiResult<String> {
        let subnets: Vec<velstra_cloud_model::resources::Subnet> =
            self.typed_list(parent, "subnets").await?;
        let alive = |s: &&velstra_cloud_model::resources::Subnet| s.meta.deleted_at.is_none();

        // A subnet, named directly. Its network is the subnet's own — asking for
        // both would be asking the same question twice and inviting them to
        // disagree.
        if asked.starts_with(&format!("{parent}/subnets/")) {
            let Some(subnet) = subnets
                .iter()
                .filter(alive)
                .find(|s| s.meta.name.to_string() == asked)
            else {
                return Err(ApiError::new(
                    Code::FailedPrecondition,
                    format!("there is no subnet called `{asked}`"),
                )
                .at("spec.networks"));
            };
            return self
                .port_on(
                    guest,
                    parent,
                    &subnet.spec.network,
                    &subnet.meta.name.to_string(),
                )
                .await;
        }

        let network = asked;
        if !network.starts_with(&format!("{parent}/networks/")) {
            return Err(ApiError::invalid(format!(
                "`{network}` is neither a network nor a subnet of this project. A guest can \
                 only be put on a network its own project holds."
            ))
            .at("spec.networks"));
        }
        if self
            .collection("networks")?
            .get(network)
            .await
            .ok()
            .flatten()
            .is_none()
        {
            return Err(ApiError::new(
                Code::FailedPrecondition,
                format!("there is no network called `{network}`"),
            )
            .at("spec.networks"));
        }

        // The subnet is what carries the range an address comes out of, and a
        // network without one can hold a port that never gets an address —
        // a guest that boots with a dead NIC and no sign of why.
        let mut on_it = subnets
            .iter()
            .filter(alive)
            .filter(|s| s.spec.network == network);
        let Some(subnet) = on_it.next() else {
            return Err(ApiError::new(
                Code::FailedPrecondition,
                format!(
                    "`{network}` has no subnet, so a port on it could never be given an \
                     address. Add a subnet to it first."
                ),
            )
            .at("spec.networks"));
        };
        // More than one, and the network is no longer a complete answer. This
        // used to take whichever came first by name — an address out of a range
        // nobody chose, decided silently, which is the same thing this create
        // refuses when both `networks` and `ports` are named.
        if let Some(second) = on_it.next() {
            let mut all: Vec<String> = vec![
                format!("{} ({})", subnet.meta.name, subnet.spec.cidr),
                format!("{} ({})", second.meta.name, second.spec.cidr),
            ];
            all.extend(on_it.map(|s| format!("{} ({})", s.meta.name, s.spec.cidr)));
            return Err(ApiError::new(
                Code::FailedPrecondition,
                format!(
                    "`{network}` has more than one subnet, so naming it does not say which \
                     range this guest's address comes out of. Name the subnet instead: {}",
                    all.join(", ")
                ),
            )
            .at("spec.networks"));
        }
        let subnet = subnet.meta.name.to_string();
        self.port_on(guest, parent, network, &subnet).await
    }

    /// The port itself, once it is settled which network and which subnet.
    async fn port_on(
        &self,
        guest: &ResourceName,
        parent: &str,
        network: &str,
        subnet: &str,
    ) -> ApiResult<String> {
        let port = format!("{parent}/ports/{}", minted("ports"));
        self.make_for(
            guest,
            &port,
            "ports",
            json!({
                "network": network,
                "subnet": subnet,
                "security_groups": []
            }),
        )
        .await?;
        Ok(port)
    }

    /// A binding may only name a role that exists.
    ///
    /// The strict half of a deliberate pair. The *read* path is lenient — a name
    /// that is not a rung reads as `viewer`, and a `roles/…` nobody defined
    /// grants nothing — because a typo must land on the least and never on the
    /// most, and because a role deleted under a project must not refuse every
    /// request in it. Neither of those tells anybody about their typo.
    ///
    /// This is where they are told: at the door, naming the field, while they
    /// still have the tab open.
    async fn refuse_a_role_nobody_defined(&self, spec: &Value) -> ApiResult<()> {
        let Some(bindings) = spec.get("bindings").and_then(Value::as_array) else {
            return Ok(());
        };
        for (i, binding) in bindings.iter().enumerate() {
            let named = binding
                .get("role")
                .and_then(Value::as_str)
                .unwrap_or_default();
            // A rung has no slash in it. Anything that has names a role, and
            // the cell is where those are.
            if !named.contains('/') {
                continue;
            }
            let known = self.collection("roles")?.get(named).await?.is_some();
            if !known {
                return Err(ApiError::new(
                    Code::FailedPrecondition,
                    format!(
                        "there is no role called `{named}`. A binding naming one grants nothing \
                         at all, which reads exactly like a grant that was never made."
                    ),
                )
                .at(format!("spec.bindings[{i}].role")));
            }
        }
        Ok(())
    }

    /// A grant has to be able to reach somebody.
    ///
    /// The sibling of [`Self::refuse_a_role_nobody_defined`], and the same
    /// failure from the other end — but a narrower refusal, because an identity
    /// does not have to be a `users/` object: a cell may authenticate against
    /// something else, the authorisation tests grant to identities that were
    /// never written down, and a live cell was found carrying a binding to a
    /// name with no object behind it. Refusing every member the `users`
    /// collection does not know would make those cells unsaveable.
    ///
    /// What **can** be refused with certainty is a member shaped like an email
    /// address. Accounts are named by id here — `dba`, never
    /// `dba@example.com` — so an address can never name one, and it is exactly
    /// what the console's own field induced: its placeholder read
    /// `ada@example.com` while the platform wanted an id, so typing what the
    /// form asked for stored access for nobody, in silence, and the
    /// administrator went away believing the customer could sign in.
    ///
    /// A plain id the console cannot resolve is left to the console, which can
    /// see the account list and say so beside the box, where it is still a
    /// question rather than a refusal.
    ///
    /// **Only what this change adds.** A cell already carrying such a binding
    /// must stay editable: refusing the whole save because of a member nobody
    /// is touching would make the panel that fixes it the one thing that cannot
    /// be used.
    async fn refuse_a_member_nobody_knows(
        &self,
        stored: Option<&Value>,
        spec: &Value,
    ) -> ApiResult<()> {
        let members_of = |v: &Value| -> Vec<String> {
            v.get("bindings")
                .and_then(Value::as_array)
                .map(|bs| {
                    bs.iter()
                        .filter_map(|b| b.get("members").and_then(Value::as_array))
                        .flatten()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default()
        };
        let asked = members_of(spec);
        if asked.is_empty() {
            return Ok(());
        }
        let already: Vec<String> = stored.map(members_of).unwrap_or_default();
        for member in asked {
            if already.contains(&member) || !member.contains('@') {
                continue;
            }
            return Err(ApiError::new(
                Code::FailedPrecondition,
                format!(
                    "there is no account called `{member}`. Accounts are named by id here, \
                     not by address — `dba`, not `dba@example.com` — and a binding naming \
                     nobody grants nothing at all."
                ),
            )
            .at("spec.bindings"));
        }
        Ok(())
    }

    /// A parent has to be a folder, and it has to be one that is there.
    ///
    /// Either spelling arrives: `engineering` — which is how the console writes
    /// every cell-scoped reference, and how a node and a device class are named
    /// — or `folders/engineering`, which is what the field has claimed to hold
    /// since before anything read it. [`settle_parent`] makes them one before
    /// this runs, so what is stored is always the full name and the model's own
    /// gate (`hierarchy::folder_above`) still catches a `parent` that names
    /// something which is not a folder at all.
    ///
    /// `parent` used to be a free string nothing read — the field said it named
    /// "`organizations/o1` or `folders/f2`" and the platform walked nothing, so
    /// any text at all was as good as any other. Now that it decides who may do
    /// what, a value that names nothing is a grant that silently does not apply,
    /// and a loop is a chain whose top is wherever the depth bound happens to
    /// fall.
    async fn refuse_a_parent_that_cannot_be_one(
        &self,
        kind: &str,
        name: &ResourceName,
        spec: &Value,
    ) -> ApiResult<()> {
        use velstra_cloud_model::hierarchy::folder_above;

        let parent = spec.get("parent").and_then(Value::as_str).unwrap_or("");
        if parent.is_empty() {
            return Ok(());
        }
        if folder_above(parent).is_none() {
            return Err(ApiError::invalid(format!(
                "a parent is a folder, as in `folders/engineering` — `{parent}` is not one"
            ))
            .at("spec.parent"));
        }
        if self.typed_folder_checked(parent).await?.is_none() {
            return Err(ApiError::new(
                Code::FailedPrecondition,
                format!("there is no folder called `{parent}`"),
            )
            .at("spec.parent"));
        }
        if kind == "folders" {
            let me = name.to_string();
            let mut seen: Vec<String> = Vec::new();
            let mut here = Some(parent.to_string());
            while let Some(step) = here.and_then(|p| folder_above(&p).map(str::to_string)) {
                if step == me {
                    return Err(ApiError::invalid(
                        "that would put this folder inside itself. A folder above another one \
                         cannot also be below it — the tree is what makes \"who may do this\" \
                         answerable by reading upward once.",
                    )
                    .at("spec.parent"));
                }
                if seen.contains(&step) || seen.len() >= velstra_cloud_model::hierarchy::MAX_DEPTH {
                    break;
                }
                seen.push(step.clone());
                here = self
                    .typed_folder_checked(&step)
                    .await?
                    .map(|f| f.spec.parent);
            }
            if seen.len() >= velstra_cloud_model::hierarchy::MAX_DEPTH {
                return Err(ApiError::invalid(format!(
                    "folders go {} deep and this would be deeper. A permission question is \
                     answered by reading every level above the object, so the depth is what \
                     one of those costs.",
                    velstra_cloud_model::hierarchy::MAX_DEPTH
                ))
                .at("spec.parent"));
            }
        }
        Ok(())
    }

    /// Publish an image that already exists somewhere else.
    ///
    /// `spec.from` names one; everything that describes the bytes is copied from
    /// it and the field is consumed. What this is *for* is the case an operator
    /// had no way to do: a tenant captures a guest, gets an image in their own
    /// project, and the cell wants it in the catalogue for everybody. Before
    /// this, that meant reading the digest, the format, the size and the source
    /// off one object and typing them into another — correctly, or publishing
    /// bytes nobody tested.
    ///
    /// Nothing is copied. An image is content-addressed, so a cell-wide image
    /// with the same digest **is** the same bytes: every node that had them
    /// cached still has them, under that digest, and a guest booting the
    /// published one boots what it booted before.
    ///
    /// Whatever the caller also sent wins over what is copied — a published
    /// image may be given a different family or version, which is exactly what
    /// somebody promoting `our-base` from a project into `debian-13-hardened`
    /// wants. Only what they did not say is taken.
    async fn settle_published_image(
        &self,
        who: &Identity,
        sent: Option<&Value>,
        spec: &mut Value,
    ) -> ApiResult<()> {
        let Some(from) = spec
            .get("from")
            .and_then(Value::as_str)
            .filter(|f| !f.is_empty())
            .map(str::to_string)
        else {
            return Ok(());
        };
        let name = ResourceName::parse(&from).map_err(ApiError::from)?;
        if name.collection() != "images" {
            return Err(ApiError::invalid(
                "`from` names an image to publish, as in \
                                   `projects/p1/images/sha256-3f9a2b`",
            )
            .at("spec.from"));
        }
        // Asked before the read, not after. `from` is the one reference this
        // platform consumes at create — it is copied out and stored empty — so
        // it is not in `refs::fields`, and nothing else was asking. Without this
        // a tenant could publish from any image in the cell, including another
        // project's capture of a running guest, which is that guest's disk; and
        // the "there is no image called X" refusal below was an existence oracle
        // over every image name in the cell.
        //
        // The cell's own catalogue still publishes: a cell-scoped image has no
        // governing project and `judge` lets everybody read those.
        if let Ok(name) = ResourceName::parse(&from) {
            self.authorize(who, Verb::Read, &name).await?;
        }
        let Some(source) =
            self.collection("images")?.get(&from).await?.and_then(|d| {
                serde_json::from_value::<velstra_cloud_model::resources::Image>(d).ok()
            })
        else {
            return Err(ApiError::new(
                Code::FailedPrecondition,
                format!("there is no image called `{from}`"),
            )
            .at("spec.from"));
        };

        // **A retired image is not published under another name.**
        //
        // Everything else in the platform asks `usable()` before building from
        // an image — an instance does, a volume does — and this door did not.
        // So a withdrawn build could be published under a fresh name, come out
        // `Active` carrying the same digest, and be resolved by
        // `families/<name>` as though it had never been taken away.
        if !source.spec.state.usable() {
            let instead = if source.spec.replacement.is_empty() {
                String::from("Nothing was named to replace it; ask whoever retired it what to use.")
            } else {
                format!("Use {} instead.", source.spec.replacement)
            };
            return Err(ApiError::new(
                Code::FailedPrecondition,
                format!(
                    "{from} has been retired, so nothing new is built from it — publishing it \
                     under another name would put the same bytes back in the catalogue as though \
                     they had never been withdrawn. Guests already running on it are unaffected. \
                     {instead}"
                ),
            )
            .at("spec.from"));
        }

        // The model's spelling, not the wire's: by the time a spec reaches a
        // settle step the wire layer has already turned `sizeBytes` into
        // `size_bytes`, and a camelCase key here writes a field nothing reads.
        // It fails silently — the image publishes, with a size of zero.
        //
        // **The signature travels with the digest it is over.** A signature is
        // a statement about *these bytes*, and the bytes are what is copied —
        // dropping it turned a signed image into an unsigned one, which on a
        // node started with `--require-signed-images` will not boot. The copy is
        // re-judged below like any other create, so a signature that no longer
        // verifies is refused at the door rather than stored; somebody who
        // wants an unsigned copy says `"signature": ""` and gets one, because
        // only what the caller left out is taken.
        //
        // Three fields are deliberately **not** copied. `state` and
        // `replacement` because a retired image cannot be published at all (see
        // above) and a published one starts its own life in the catalogue —
        // carrying a judgement about one object's place in a family onto
        // another is not the same statement. `shared_with` because a grant is
        // made by whoever holds an image, and publishing makes a new holder:
        // copying it would re-grant projects that holder never chose.
        let copied = json!({
            "digest": source.spec.digest,
            "format": source.spec.format,
            "size_bytes": source.spec.size_bytes,
            "source_url": source.spec.source_url,
            "family": source.spec.family,
            "version": source.spec.version,
            "source_instance": source.spec.source_instance,
            "signature": source.spec.signature,
        });
        for (key, value) in copied.as_object().expect("an object") {
            // **What the caller left out — read off what the caller sent.**
            //
            // `spec` here is the default spec with the request merged onto it,
            // so every field is present and "did they say this" cannot be
            // asked of it. It was asked of it anyway, by treating a default
            // value as absence — which works for a string and a zero and does
            // not work for an enum: `ImageFormat`'s default is `Raw`, so
            // `format` never looked absent, and every publish of a qcow2 image
            // came out declared `Raw`. A node handed that refuses the disk.
            //
            // Reading the sent body settles it in both directions: a caller who
            // says nothing gets the source's value, and a caller who says
            // `"signature": ""` gets the unsigned copy they asked for. Same
            // lesson as `settle_default_network`, which reads the raw body for
            // exactly this reason.
            let said = sent.and_then(|s| {
                s.get(key.as_str())
                    .or_else(|| s.get(crate::json::to_camel(key)))
            });
            let empty = matches!(said, None | Some(Value::Null))
                || said.and_then(Value::as_str) == Some("")
                || said.and_then(Value::as_u64) == Some(0);
            if empty && !value.is_null() && said.is_none() {
                spec[key.as_str()] = value.clone();
            } else if empty && said.is_some() {
                // Said, and said to be nothing: honour it. `"signature": ""`
                // is a request for an unsigned copy, not a field left blank.
                spec[key.as_str()] = said.cloned().unwrap_or(Value::Null);
            }
        }
        spec["from"] = Value::String(String::new());
        Ok(())
    }

    async fn settle_network(&self, spec: &mut Value) -> ApiResult<()> {
        if spec.get("mtu").and_then(Value::as_u64).unwrap_or(0) == 0 {
            // 1450, not 1500: a VXLAN header is 50 bytes, and a tenant network
            // handed the wire's own MTU black-holes every large packet in a way
            // that looks like an application bug for a week.
            spec["mtu"] = json!(1450);
        }
        let asked = spec.get("vni").and_then(Value::as_u64).unwrap_or(0);
        spec["vni"] = json!(self.number_for_a_network(asked).await?);
        Ok(())
    }

    /// Answer a floating IP's two questions the way a customer asks them.
    ///
    /// **The guest, not the port.** `spec.instance` names a VM; the API
    /// resolves its port and stores that, the same way an instance's
    /// `networks` becomes `ports`. Naming both is refused rather than merged.
    /// A guest with two NICs is asked which, by name — silently picking one
    /// would put a public address in front of an interface nobody chose.
    ///
    /// **The pool, not the subnet.** Left empty, `spec.subnet` settles to one
    /// of the cell's public subnets — an external network at cell scope, which
    /// is what an operator declares a pool *as*. IPv4 wins a tie because it is
    /// what "give my VM a public IP" means until somebody says `v6`; naming
    /// the subnet is how they say it.
    async fn settle_floating_ip(&self, parent: &str, spec: &mut Value) -> ApiResult<()> {
        let named_instance = spec
            .get("instance")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        if !named_instance.is_empty() {
            if spec
                .get("port")
                .and_then(Value::as_str)
                .is_some_and(|p| !p.is_empty())
            {
                return Err(ApiError::invalid(
                    "name instance or name port, not both: they are two answers to one \
                     question, and picking one silently is how an address ends up in front \
                     of an interface nobody chose",
                )
                .at("spec.instance"));
            }
            if !named_instance.starts_with(&format!("{parent}/instances/")) {
                return Err(ApiError::invalid(format!(
                    "`{named_instance}` is not an instance of this project. A public address \
                     can only be put in front of a guest its own project holds."
                ))
                .at("spec.instance"));
            }
            let instance: Instance = self
                .typed(&ResourceName::parse(&named_instance)?)
                .await
                .map_err(|e| {
                    if e.code == Code::NotFound {
                        ApiError::new(
                            Code::FailedPrecondition,
                            format!("there is no instance called `{named_instance}`"),
                        )
                        .at("spec.instance")
                    } else {
                        e
                    }
                })?;
            let port = match instance.spec.ports.as_slice() {
                [] => {
                    return Err(ApiError::new(
                        Code::FailedPrecondition,
                        format!(
                            "`{named_instance}` has no network interface, so there is nothing \
                             to put an address in front of"
                        ),
                    )
                    .at("spec.instance"));
                }
                [one] => one.clone(),
                many => {
                    return Err(ApiError::new(
                        Code::FailedPrecondition,
                        format!(
                            "`{named_instance}` has {} interfaces, so naming it does not say \
                             which one the address fronts. Name the port instead: {}",
                            many.len(),
                            many.join(", ")
                        ),
                    )
                    .at("spec.instance"));
                }
            };
            spec["port"] = Value::String(port);
            // Consumed: what is stored is `port`.
            spec["instance"] = Value::String(String::new());
        }

        let named_subnet = spec
            .get("subnet")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        if !named_subnet.is_empty() {
            return Ok(());
        }
        let networks: Vec<Resource<NetworkSpec, NetworkStatus>> =
            self.typed_list("", "networks").await?;
        let public: Vec<String> = networks
            .iter()
            .filter(|n| n.spec.external && n.meta.deleted_at.is_none())
            .filter(|n| n.meta.name.project().is_none())
            .map(|n| n.meta.name.to_string())
            .collect();
        let subnets: Vec<velstra_cloud_model::resources::Subnet> =
            self.typed_list("", "subnets").await?;
        let mut candidates: Vec<&velstra_cloud_model::resources::Subnet> = subnets
            .iter()
            .filter(|s| s.meta.deleted_at.is_none() && public.contains(&s.spec.network))
            .collect();
        // IPv4 first, then by name, so the same cell always answers the same.
        candidates.sort_by_key(|s| (s.spec.cidr.contains(':'), s.meta.name.to_string()));
        let Some(chosen) = candidates.first() else {
            return Err(ApiError::new(
                Code::FailedPrecondition,
                "this cell offers no public addresses: no external network with a subnet \
                 exists at cell scope. A cell operator declares one — a network with \
                 `external: true` and a subnet carrying a real prefix.",
            )
            .at("spec.subnet"));
        };
        spec["subnet"] = Value::String(chosen.meta.name.to_string());
        Ok(())
    }

    async fn settle_volume_pool(&self, project: Option<&str>, spec: &mut Value) -> ApiResult<()> {
        let named = spec.get("pool").and_then(Value::as_str).unwrap_or_default();
        if !named.is_empty() {
            return Ok(());
        }
        let pools: Vec<Resource<PoolSpec, PoolStatus>> = self.typed_list("", "pools").await?;
        let chosen = pools
            .iter()
            .filter(|p| {
                p.spec.accepting
                    && p.meta.deleted_at.is_none()
                    && project.is_none_or(|project| {
                        velstra_cloud_model::resources::pool_allows_project(&p.spec, project)
                    })
            })
            .max_by_key(|p| p.status.capacity_gib.saturating_sub(p.status.allocated_gib));
        let Some(pool) = chosen else {
            return Err(ApiError::new(
                Code::FailedPrecondition,
                "no storage pool is accepting volumes, so there is nowhere to put this \
                 one. A cell operator brings a pool up or sets `accepting` on one that \
                 exists.",
            )
            .at("spec.pool"));
        };
        spec["pool"] = Value::String(pool.meta.name.id().to_string());
        Ok(())
    }

    async fn refuse_a_bgp_peer_on_non_gateway(&self, spec: &Value) -> ApiResult<()> {
        let node = spec.get("node").and_then(Value::as_str).unwrap_or_default();
        let node_id = node.strip_prefix("nodes/").unwrap_or(node);
        let nodes: Vec<Resource<NodeSpec, NodeStatus>> = self.typed_list("", "nodes").await?;
        if nodes.iter().any(|candidate| {
            candidate.meta.name.id() == node_id
                && candidate.meta.deleted_at.is_none()
                && candidate.spec.gateway
        }) {
            return Ok(());
        }
        Err(ApiError::new(
            Code::FailedPrecondition,
            "the selected node is not an active gateway; enable its gateway role before assigning a BGP peer",
        )
        .at("spec.node"))
    }

    async fn refuse_a_pool_this_cell_does_not_have(
        &self,
        project: Option<&str>,
        spec: &Value,
    ) -> ApiResult<()> {
        let Some(asked) = spec.get("pool").and_then(Value::as_str) else {
            return Ok(());
        };
        if asked.is_empty() {
            return Ok(());
        }
        let pools: Vec<Resource<PoolSpec, PoolStatus>> = self.typed_list("", "pools").await?;
        let ids: Vec<String> = pools.iter().map(|p| p.meta.name.id().to_string()).collect();
        if let Some(pool) = pools.iter().find(|p| p.meta.name.id() == asked) {
            if let Some(project) = project
                && !velstra_cloud_model::resources::pool_allows_project(&pool.spec, project)
            {
                return Err(ApiError::new(
                    Code::FailedPrecondition,
                    format!(
                        "`{asked}` does not admit new volumes from projects/{project}. Nothing was created: grant that project on the pool or leave the pool empty so the cell chooses an allowed one."
                    ),
                )
                .at("spec.pool"));
            }
            // The pool exists — does it have the room? Refused here, before a
            // byte moves, for the same reason a migration is: the far end
            // refusing after the object exists is the same refusal, later and
            // quieter. On a real cell a volume on a full pool sat unprovisioned
            // with `lvcreate: insufficient free space` repeating in a journal
            // on another machine — an answer, in a place nobody was looking.
            //
            // Only for a pool that has *reported*: one whose agent has not
            // spoken yet has capacity 0 because nothing is known, and refusing
            // every volume until the first heartbeat would make a freshly
            // registered pool unusable for no stated reason.
            // **Will this pool take it at all**, before asking whether it has
            // the room. Two ways it will not, and the platform knew both.
            //
            // The first is the operator's own switch. `accepting` is described
            // in the model as draining — "nothing new is provisioned into it,
            // what exists stays" — and on the pools form as whether the pool
            // "takes new work". [`Api::settle_volume_pool`] already obeys it
            // when the *platform* chooses a pool. It was ignored the moment
            // somebody named one themselves, which is the asymmetry: the same
            // flag decided for the cell and meant nothing for the customer.
            if !pool.spec.accepting {
                return Err(ApiError::new(
                    Code::FailedPrecondition,
                    format!(
                        "`{asked}` is not taking new volumes — it is being drained, so what \
                         is in it stays and nothing new goes there. Nothing was created: \
                         name another pool, or leave the pool out and the cell picks one \
                         that is taking work."
                    ),
                )
                .at("spec.pool"));
            }
            // The second is that nobody is watching it. Found on a live cell: a
            // pool object left behind by an earlier install, its agent long
            // gone, its Ready condition still reading "the pool agent is
            // running and answering" from four months ago. A volume put there
            // was accepted, never claimed, never provisioned — and then could
            // not be deleted, because release waits for the pool that never
            // took it. The project could not be deleted either.
            //
            // A pool that has *never* reported is still allowed: that is a pool
            // being registered, and refusing it would make a fresh cell
            // unusable for no stated reason.
            let quiet = pool.status.last_heartbeat;
            if quiet != velstra_cloud_model::meta::Timestamp(0) {
                let silence = quiet.age(velstra_cloud_model::meta::Timestamp::now());
                if silence > velstra_cloud_model::resources::POOL_SILENT_AFTER {
                    return Err(ApiError::new(
                        Code::FailedPrecondition,
                        format!(
                            "no agent has reported on `{asked}` for {} s, so a volume put \
                             there would sit unprovisioned. Nothing was created: the pool's \
                             agent has to be running, or name a pool that is being watched.",
                            silence.as_secs()
                        ),
                    )
                    .at("spec.pool"));
                }
            }
            let asked_gib = spec.get("size_gib").and_then(Value::as_u64).unwrap_or(0);
            let has_reported = !pool.status.backend.is_empty();
            let free = pool
                .status
                .capacity_gib
                .saturating_sub(pool.status.allocated_gib);
            if has_reported && asked_gib > free {
                return Err(ApiError::new(
                    Code::FailedPrecondition,
                    format!(
                        "`{asked}` has {free} GiB left and this volume wants {asked_gib} GiB. \
                         Nothing was created: a volume on a pool that cannot hold it would sit \
                         unprovisioned for ever."
                    ),
                )
                .at("spec.size_gib"));
            }
            return Ok(());
        }
        if ids.iter().any(|id| id == asked) {
            return Ok(());
        }
        Err(ApiError::new(
            Code::FailedPrecondition,
            if ids.is_empty() {
                format!(
                    "there is no storage pool called `{asked}` — this cell has no pools at all. \
                     A volume names the pool that will hold its bytes, and one nothing holds is \
                     never made."
                )
            } else {
                format!(
                    "there is no storage pool called `{asked}`. This cell has {}. A pool is \
                     named by its id, not by its resource name.",
                    ids.iter()
                        .map(|i| format!("`{i}`"))
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            },
        )
        .at("spec.pool"))
    }

    /// Turn `families/debian-13` into the image it means, once, here.
    ///
    /// The resolution happens **at create time and is written down**, so the
    /// object records the concrete image it was built from. A family reference
    /// that stayed a family reference would be a guest whose operating system
    /// changed on the next restart, at a moment nobody chose — which is the
    /// opposite of what somebody asking for "the newest" wants. What they want
    /// is that *new* machines get the newest, and that is what this does.
    ///
    /// The scope is the caller's: a project's own family beats the cell's, so a
    /// tenant who publishes `debian-13` of their own gets theirs, and a tenant
    /// who does not gets the catalogue's. Anything else would let one project's
    /// choice of name decide what another project boots.
    async fn settle_image_family(&self, parent: &str, spec: &mut Value) -> ApiResult<()> {
        let Some(asked) = spec.get("image").and_then(Value::as_str) else {
            return Ok(());
        };
        let Some(family) = asked.strip_prefix(velstra_cloud_model::resources::FAMILY_PREFIX) else {
            return Ok(());
        };
        let family = family.to_string();
        if family.is_empty() {
            return Err(ApiError::invalid(
                "a family reference names the family after the prefix, as in `families/debian-13`",
            )
            .at("spec.image"));
        }

        let mut candidates: Vec<velstra_cloud_model::resources::Image> = Vec::new();
        if !parent.is_empty() {
            candidates.extend(self.typed_list(parent, "images").await?);
        }
        candidates.extend(self.typed_list("", "images").await?);

        // The project's own first, then the cell's — `newest_of_family` orders by
        // age, so the two lists are asked separately rather than merged.
        let chosen = if parent.is_empty() {
            velstra_cloud_model::resources::newest_of_family(candidates.iter(), &family).cloned()
        } else {
            let mine: Vec<_> = candidates
                .iter()
                .filter(|i| i.meta.name.to_string().starts_with(&format!("{parent}/")))
                .collect();
            velstra_cloud_model::resources::newest_of_family(mine, &family)
                .cloned()
                .or_else(|| {
                    let theirs: Vec<_> = candidates
                        .iter()
                        .filter(|i| !i.meta.name.to_string().starts_with("projects/"))
                        .collect();
                    velstra_cloud_model::resources::newest_of_family(theirs, &family).cloned()
                })
        };

        let Some(image) = chosen else {
            let mut families: Vec<String> = candidates
                .iter()
                .filter(|i| !i.spec.family.is_empty())
                .map(|i| i.spec.family.clone())
                .collect();
            families.sort();
            families.dedup();
            return Err(ApiError::new(
                Code::FailedPrecondition,
                if families.is_empty() {
                    format!(
                        "there is no image family called `{family}`, and no image here declares a \
                         family at all. Publish one with `spec.family` set, or name an image by \
                         its digest."
                    )
                } else {
                    format!(
                        "there is no image family called `{family}`. This cell offers {}.",
                        families
                            .iter()
                            .map(|f| format!("`{f}`"))
                            .collect::<Vec<_>>()
                            .join(", ")
                    )
                },
            )
            .at("spec.image"));
        };

        spec["image"] = Value::String(image.meta.name.to_string());
        Ok(())
    }

    /// Ask the caps about the object this change would leave behind.
    ///
    /// A patch carries only what it changes, so the question cannot be put to
    /// the patch: `{"vcpus": 512}` says nothing about the memory that is also
    /// counted. What is checked is the **stored spec with the change laid over
    /// it** — the guest as it would be — and the stored object is taken out of
    /// the sums, so a tenant sitting at their cap may still make a guest
    /// smaller.
    ///
    /// Only for the collections that are capped at all; everything else does
    /// not read the object.
    async fn check_quota_after_this_change(
        &self,
        name: &ResourceName,
        spec: &Value,
    ) -> ApiResult<()> {
        let kind = name.collection();
        if !matches!(
            kind,
            "instances" | "volumes" | "floatingips" | "load-balancers" | "snapshots" | "backups"
        ) {
            return Ok(());
        }
        // What is stored, as the wire has it. A patch is judged against the
        // whole object rather than against its own fields, and the merge is the
        // same one the write itself performs.
        let Some(stored) = self.collection(kind)?.get(&name.to_string()).await? else {
            return Ok(());
        };
        let Some(mut whole) = stored.get("spec").cloned() else {
            return Ok(());
        };
        crate::collection::overlay(&mut whole, spec);
        // Only the answer this is here for. A merged spec that will not parse
        // is a *shape* problem, and the write itself reports one far better —
        // it measures the failure against the stored copy and names the field.
        // Quota reporting it first would replace "spec.rootDiskGib does not
        // take that value" with a bare parse error naming nothing.
        match self.check_quota(name, kind, &whole, Some(name)).await {
            Err(e) if e.code == Code::ResourceExhausted => Err(e),
            _ => Ok(()),
        }
    }

    async fn refuse_a_moved_pool(&self, name: &ResourceName, spec: &Value) -> ApiResult<()> {
        let Some(asked) = spec.get("pool").and_then(Value::as_str) else {
            return Ok(());
        };
        let stored: Volume = self.typed(name).await?;
        // Writing back what is already there is not a change — the same rule
        // every other field check here follows, so that a client echoing an
        // object it read is never refused for a field it did not touch.
        if asked == stored.spec.pool {
            return Ok(());
        }
        Err(ApiError::invalid(format!(
            "{name} has its bytes in {}, and changing spec.pool moves none of them: the \
             pool that has it would stop watching and the named pool would decline a \
             volume it does not own, leaving this converging on nothing. To put it on \
             {asked}: back it up to a target, create a volume there with spec.sourceBackup \
             set to that copy, point whatever uses this at the new one, and delete this",
            stored.spec.pool
        ))
        .at("spec.pool"))
    }

    /// A change to either list is judged against both — the one it carries and
    /// the one already stored.
    ///
    /// A patch carries what it changes, so `draining` usually arrives alone,
    /// and checking it against the members in the same document would pass
    /// anything. Reading the stored members is what makes the check mean
    /// something on the request that actually sets a member draining.
    async fn refuse_draining_that_is_not_a_member(
        &self,
        name: &ResourceName,
        spec: &Value,
    ) -> ApiResult<()> {
        if spec.get("draining").is_none() && spec.get("members").is_none() {
            return Ok(());
        }
        let stored: velstra_cloud_model::loadbalancer::LoadBalancer = self.typed(name).await?;
        let whole = json!({
            "draining": spec.get("draining").cloned()
                .unwrap_or_else(|| json!(stored.spec.draining)),
            "members": spec.get("members").cloned()
                .unwrap_or_else(|| json!(stored.spec.members)),
        });
        check_draining(&whole)
    }

    // ---- migration --------------------------------------------------------

    /// Fill in where the guest is now, and refuse a move that cannot work.
    ///
    /// `from_node` is derived from the instance for the same reason an
    /// attachment's node is: it is one fact, the platform has it, and a
    /// migration claiming to start somewhere the guest is not is a migration
    /// whose source agent will never find its own work.
    ///
    /// It is taken from `status.node` — the node's own report — and not from
    /// `spec.node`, which is only where the instance was *assigned*. The two
    /// disagree for as long as a handover takes, and the machine that can send
    /// a guest is the machine that has it. Reading the assignment would name
    /// the wrong source in exactly the case that matters: a second migration
    /// asked for while the first is still in flight.
    ///
    /// The refusal happens **here**, before the object exists, because every
    /// reason a migration cannot work is knowable in advance — and the
    /// alternative is finding out after the memory has been copied, which is
    /// the most expensive moment to fail.
    async fn settle_migration(&self, spec: &mut Value) -> ApiResult<()> {
        let instance_name = spec
            .get("instance")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let to = spec
            .get("to_node")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        if to.is_empty() {
            return Err(
                ApiError::invalid("a migration says which node the guest should move to")
                    .at("spec.toNode"),
            );
        }

        let name = ResourceName::parse(&instance_name).map_err(|_| {
            ApiError::invalid("a migration names the instance to move").at("spec.instance")
        })?;
        let instance: Instance = self.typed(&name).await?;
        let pending: Vec<Migration> = self
            .typed_list(
                &name.parent().map(|p| p.to_string()).unwrap_or_default(),
                "migrations",
            )
            .await?;
        if let Some(active) = pending.iter().find(|m| {
            m.spec.instance == instance_name
                && !m.meta.is_deleting()
                && m.status.completed_at.is_none()
        }) {
            return Err(ApiError::new(Code::FailedPrecondition,
                format!("{} is still active; wait for completion or cancel it before starting another migration", active.meta.name))
                .at("spec.instance"));
        }

        let Some(from) = instance.status.node.clone().filter(|n| !n.is_empty()) else {
            return Err(ApiError::new(
                Code::FailedPrecondition,
                format!("{instance_name} is not on a node, so there is nothing to move it from"),
            )
            .at("spec.instance"));
        };

        // Stated and wrong is refused rather than corrected — the same rule as
        // an attachment's node, and for the same reason.
        match spec.get("from_node").and_then(Value::as_str) {
            Some(said) if !said.is_empty() && said != from => {
                return Err(ApiError::invalid(format!(
                    "{instance_name} is on {from}, not on {said}"
                ))
                .at("spec.fromNode"));
            }
            _ => {}
        }
        spec["from_node"] = Value::String(from.clone());

        let (source, destination) = (self.node(&from).await?, self.node(&to).await?);
        let source = source.ok_or_else(|| {
            ApiError::new(
                Code::FailedPrecondition,
                format!("{from} is not a node this cell knows"),
            )
            .at("spec.fromNode")
        })?;
        let destination = destination.ok_or_else(|| {
            ApiError::new(
                Code::FailedPrecondition,
                format!("{to} is not a node this cell knows"),
            )
            .at("spec.toNode")
        })?;
        if migration_node_is_silent(&destination, Timestamp::now()) {
            return Err(ApiError::new(
                Code::FailedPrecondition,
                format!(
                    "{instance_name} cannot move to {to}: {to} has not reported within the last {} seconds",
                    velstra_cloud_model::ceph::NODE_STALE_AFTER_MS / 1000
                ),
            )
            .at("spec.toNode"));
        }

        let destination = self.with_promises(vec![destination]).await?.remove(0);
        let cached = self
            .image_cached_on(&instance.spec.image, &mut Scratch::default())
            .await?;
        // The mode the caller asked for, because it decides one of the
        // refusals: only `Reboot` can carry a guest that holds hardware, and
        // answering as though every migration were live would refuse a move
        // the platform can actually make.
        let mode: velstra_cloud_model::migration::MigrationMode = spec
            .get("mode")
            .and_then(|m| serde_json::from_value(m.clone()).ok())
            .unwrap_or_default();
        let instances: Vec<Instance> = self.typed_list("", "instances").await?;
        let footprint = self
            .footprint(&instance, &instances, std::slice::from_ref(&destination))
            .await?;
        if let Err(refusal) =
            may_migrate(&instance, &source, &destination, &cached, mode, &footprint)
        {
            // The field is the control an operator can act on: a destination
            // that cannot receive is a different problem from a guest that is
            // not running.
            let field = match &refusal {
                velstra_cloud_model::migration::Refusal::NotRunning { .. }
                | velstra_cloud_model::migration::Refusal::NotFromThere { .. } => "spec.instance",
                _ => "spec.toNode",
            };
            return Err(ApiError::new(
                Code::FailedPrecondition,
                format!("{instance_name} cannot move to {to}: {refusal}"),
            )
            .at(field));
        }
        Ok(())
    }

    /// What this cell has, what is spoken for, and what would actually fit.
    ///
    /// A verb on the node collection, like `:explainCpu`: it is a property of
    /// the fleet, and hanging it off one node would read as that node's answer.
    ///
    /// The field worth pointing at is `largestFit`. Free memory does **not**
    /// add up into a guest — sixty-four gibibytes spread over eight nodes fits
    /// no sixteen-gibibyte guest — and a summary that showed only the sum would
    /// tell somebody a guest fits when it does not. That is the whole reason
    /// this is computed here rather than left to whoever draws the dashboard.
    pub async fn explain_capacity(&self, who: &Identity) -> ApiResult<Value> {
        // The whole fleet, by name — so the question is the same one listing
        // the nodes asks, and it is asked. The comment above `explain_cpu` used
        // to *say* this was authorised as a read of the collection while the
        // code threw `who` away, and a tenant's overview rendered the cell's
        // machine names, free memory and CPU domains. Found by signing in as
        // one.
        self.authorize_for(who, Verb::Read, &ResourceName::parse("nodes/any")?, "nodes")
            .await?;
        let nodes = self.nodes_with_promises().await?;
        let h = velstra_cloud_model::reconcile::headroom(
            &nodes,
            &self.closed_nodes().await?,
            velstra_cloud_model::meta::Timestamp::now(),
        );

        let cap = |c: &velstra_cloud_model::resources::Capacity| {
            json!({
                "vcpus": c.vcpus,
                "memoryMib": c.memory_mib,
                "diskGib": c.disk_gib,
            })
        };
        Ok(json!({
            "usableNodes": h.usable_nodes,
            // Silicon and promise, side by side. They differ exactly where an
            // operator has set a ratio, and one without the other reads as
            // though the cell had grown a processor.
            "offeredVcpus": h.offered_vcpus,
            // Named rather than folded into a total: "we have twelve nodes"
            // and "eight will take a guest" are different sentences, and the
            // second is the one somebody planning capacity needs.
            "unusableNodes": h.unusable_nodes,
            "total": cap(&h.total),
            "allocated": cap(&h.allocated),
            // Across the usable nodes only, so this and `total` disagree by
            // exactly the drained capacity — on purpose.
            "free": cap(&h.free),
            "largestFit": cap(&h.largest_fit),
        }))
    }

    /// What a project has left, and what it could actually start with it.
    ///
    /// Both halves in one answer, because either alone answers the wrong
    /// question. "24 vCPUs of quota left" is what a tenant reads before
    /// creating a guest that will never be placed; "no valid host" is what they
    /// get afterwards, from a scheduler that knows nothing about quotas. The
    /// binding side is named, because "your quota" and "the cell" are two
    /// different afternoons: one is a message to an operator, the other is
    /// waiting or picking a smaller shape.
    pub async fn explain_quota(&self, name: &ResourceName, who: &Identity) -> ApiResult<Value> {
        // A read of the project, which is exactly what it is — so a tenant sees
        // their own allowance and nobody sees somebody else's.
        places::one_of("projects", name)?;
        self.authorize(who, Verb::Read, name).await?;
        let project: velstra_cloud_model::resources::Resource<ProjectSpec, ProjectStatus> =
            self.typed(name).await?;

        let dimensions = velstra_cloud_model::allowance::dimensions(
            &project.spec.quota,
            // Counted by the quota controller from the objects that exist,
            // never from a running total: a total incremented on create and
            // decremented on delete is wrong the first time either half is
            // missed, and it fails closed.
            &project.status.used,
        );
        let nodes = self.nodes_with_promises().await?;
        let room = velstra_cloud_model::reconcile::headroom(
            &nodes,
            &self.closed_nodes().await?,
            velstra_cloud_model::meta::Timestamp::now(),
        );
        let startable = velstra_cloud_model::allowance::largest_startable(&dimensions, &room);

        Ok(json!({
            "project": name.to_string(),
            "dimensions": dimensions.iter().map(|d| json!({
                "name": d.name,
                "limit": d.limit,
                "used": d.used,
                // `null` where nobody set a limit, which is not the same
                // answer as zero and must not render as one.
                "left": d.left(),
                "unlimited": d.unlimited(),
                "exhausted": d.exhausted(),
            })).collect::<Vec<_>>(),
            "largestStartable": startable,
        }))
    }

    /// What the fleet's processors look like, and what to do about them.
    ///
    /// One answer rather than three endpoints, because the three parts are only
    /// useful together: the domains say what you have, the advice says what
    /// could change, and the pending list says what the last change is still
    /// working through. An operator asking "can this cell migrate freely" is
    /// asking all three at once.
    ///
    /// Computed on every read and stored nowhere. A cached answer about a fleet
    /// outlives the fleet that justified it, and this one is cheap: it is set
    /// arithmetic over what the nodes already report.
    pub async fn explain_cpu(&self, who: &Identity) -> ApiResult<Value> {
        // Every node in the cell, because a migration domain is a property of
        // the whole set. Authorised as a read of the node collection, which is
        // what it is — and enforced, not just said: see `explain_capacity`.
        self.authorize_for(who, Verb::Read, &ResourceName::parse("nodes/any")?, "nodes")
            .await?;
        let nodes: Vec<Node> = self.typed_list("", "nodes").await?;
        let entries: Vec<velstra_cloud_model::cpu::NodeEntry> = nodes
            .iter()
            .filter_map(|n| {
                Some(velstra_cloud_model::cpu::NodeEntry {
                    node: n.meta.name.id().to_string(),
                    cpu: n.status.cpu.clone()?,
                })
            })
            .collect();

        // Only running guests have a CPU to be pending about; a stopped one
        // adopts whatever it is given when it next starts, so listing it would
        // be inventing work.
        let instances: Vec<Instance> = self.typed_list("", "instances").await?;
        let guests: Vec<(String, String, velstra_cloud_model::cpu::GuestCpu)> = instances
            .iter()
            .filter_map(|i| {
                Some((
                    i.meta.name.to_string(),
                    i.status.node.clone()?,
                    i.status.cpu.clone()?,
                ))
            })
            .collect();

        let domains = velstra_cloud_model::cpu::migration_domains(&entries);
        let advice = velstra_cloud_model::cpu::advise(&entries, &guests);
        let pending = velstra_cloud_model::cpu::pending_adoption(&guests, &entries);

        Ok(json!({
            // Nodes that have not reported a CPU are named rather than
            // silently dropped: "3 of 5 nodes" with no list is how an operator
            // concludes the report is broken.
            "unreported": nodes
                .iter()
                .filter(|n| n.status.cpu.is_none())
                .map(|n| n.meta.name.id().to_string())
                .collect::<Vec<_>>(),
            "domains": domains.iter().map(|d| json!({
                "nodes": d.nodes,
                "arch": d.arch,
                "level": d.level.map(|l| l.as_str()),
                "canBaseline": d.can_mask,
            })).collect::<Vec<_>>(),
            "advice": advice.iter().map(advice_json).collect::<Vec<_>>(),
            "pendingAdoption": pending.iter().map(|p| json!({
                "instance": p.instance,
                "node": p.node,
                "running": p.running.map(|l| l.as_str()),
                "wouldGet": p.would_get.map(|l| l.as_str()),
            })).collect::<Vec<_>>(),
        }))
    }

    /// Why a guest has, or has not, been brought back from a node that stopped
    /// answering.
    ///
    /// Computed on demand rather than written onto the instance, and that is
    /// not a nicety. The agent on the node owns that status — the access rule
    /// refuses a controller writing it — so a note about recovery could only
    /// exist by having two parties write one object, which is the thing this
    /// platform is built to prevent.
    ///
    /// The same function the recovery controller runs, on the same objects, so
    /// the two can never tell different stories about one guest.
    pub async fn explain_recovery(&self, name: &ResourceName, who: &Identity) -> ApiResult<Value> {
        places::one_of("instances", name)?;
        self.authorize(who, Verb::Read, name).await?;
        let instance: Instance = self.typed(name).await?;
        let Some(node_name) = instance.spec.node.clone().filter(|n| !n.is_empty()) else {
            return Ok(json!({
                "node": null,
                "recoverable": false,
                "why": "NotPlaced",
                "detail": "it is not on a node, so there is nothing to recover it from",
            }));
        };
        // `spec.node` is a **bare id** — `node-a` — as every node reference in
        // this API is, for the reason `crate::refs` states: a node is a
        // cell-wide object under no parent, so there is no parent to spell.
        // Parsing it as a whole resource name answered `500` for every guest
        // that was actually placed, which is every guest this method exists
        // for. Found by the recorded-shape test on its first run.
        let node: velstra_cloud_model::resources::Node = self
            .typed(
                &ResourceName::parse(&format!("nodes/{node_name}")).map_err(|e| {
                    ApiError::internal(format!(
                        "a guest names {node_name}, which is not an id: {e}"
                    ))
                })?,
            )
            .await?;

        let guest = velstra_cloud_model::ha::GuestView {
            name: name.to_string(),
            on_node_loss: instance.spec.on_node_loss,
            was_running: instance.status.state
                == velstra_cloud_model::resources::InstanceState::Running,
            devices: instance.status.devices.clone(),
            deleting: instance.meta.is_deleting(),
        };
        let view = velstra_cloud_model::ha::NodeView {
            name: node_name.clone(),
            last_heartbeat: node.status.last_heartbeat,
            fenced_heartbeat: velstra_cloud_model::ha::confirmed_heartbeat(&node.meta.labels),
            fence_after_s: node.spec.fence_after_s,
            ready: velstra_cloud_model::meta::condition(&node.status.conditions, "Ready")
                .is_some_and(|c| c.status == velstra_cloud_model::meta::ConditionStatus::True),
        };

        let verdict = velstra_cloud_model::ha::may_recover(
            &guest,
            &view,
            velstra_cloud_model::meta::Timestamp::now(),
            velstra_cloud_model::ha::RECOVERY_MARGIN_S,
        );
        Ok(match verdict {
            Ok(()) => json!({
                "node": node_name,
                "recoverable": true,
                "why": "",
                "detail": "",
            }),
            Err(why) => {
                use velstra_cloud_model::ha::NotRecoverable as N;
                // A stable token beside the sentence, because the four reasons
                // are four different actions and a console branches on which.
                let token = match &why {
                    N::PolicyIsLeave => "PolicyIsLeave",
                    N::FenceNotConfirmed { .. } => "FenceNotConfirmed",
                    N::NotQuietLongEnough { .. } => "WaitingForFencing",
                    N::NodeDoesNotFence { .. } => "NodeDoesNotFence",
                    N::HoldsDevices { .. } => "HoldsDevices",
                    N::NotRunning => "NotRunning",
                };
                json!({
                    "node": node_name,
                    "recoverable": false,
                    "why": token,
                    "detail": why.to_string(),
                })
            }
        })
    }

    /// Where this guest could go, with a verdict for **every** node.
    ///
    /// Placement and migration ask different questions, so they cannot share an
    /// answer: a scheduler picks, and `place` returns the one it picked; a
    /// person picks, and needs to know about each candidate. `may_migrate` is
    /// per-destination, so this enumerates rather than choosing — and a node
    /// missing from the list means it does not exist, never that it is
    /// undecided.
    pub async fn explain_migration(
        &self,
        name: &ResourceName,
        mode: velstra_cloud_model::migration::MigrationMode,
        who: &Identity,
    ) -> ApiResult<Value> {
        places::one_of("instances", name)?;
        self.authorize(who, Verb::Read, name).await?;
        // The seventh door, and the widest: this answered a tenant with both
        // machine names *and their CPU models*. Migrations are a cell
        // operator's entirely — the create, the read, the list, and the
        // rehearsal alike.
        if !self.is_operator(who) {
            return Err(ApiError::new(
                Code::PermissionDenied,
                "migrations are a cell operator's: they name the machines a guest moves \
                 between, and those are not part of a project's view.",
            ));
        }
        let instance: Instance = self.typed(name).await?;
        // The report, not the assignment — the same rule the create follows, so
        // the two answers cannot disagree about where a guest is.
        let Some(from) = instance.status.node.clone().filter(|n| !n.is_empty()) else {
            return Err(ApiError::new(
                Code::FailedPrecondition,
                format!("{name} is not on a node, so there is nowhere to move it from"),
            )
            .at("spec.node"));
        };
        let nodes = self.nodes_with_promises().await?;
        let source = nodes
            .iter()
            .find(|n| n.meta.name.id() == from)
            .ok_or_else(|| {
                ApiError::new(
                    Code::FailedPrecondition,
                    format!("{name} is on {from}, which is not a node this cell knows"),
                )
            })?;
        let cached = self
            .image_cached_on(&instance.spec.image, &mut Scratch::default())
            .await?;
        let instances: Vec<Instance> = self.typed_list("", "instances").await?;
        let footprint = self.footprint(&instance, &instances, &nodes).await?;

        let now = Timestamp::now();
        let destinations: Vec<Value> = nodes
            .iter()
            .map(|to| {
                let id = to.meta.name.id();
                // Answered for the mode being asked about, defaulting to
                // `Live` — which is what a console's picker opens on.
                //
                // It used to answer for `Live` and nothing else, which was
                // fine while the two modes refused the same things. They do
                // not: a cold move crosses processors a live one cannot, so a
                // fleet of unlike machines was being told its guests could not
                // move at all when every one of them could, with a restart.
                if migration_node_is_silent(to, now) {
                    return json!({
                        "node": id,
                        "allowed": false,
                        "why": "DestinationUnreachable",
                        "detail": format!(
                            "{id} has not reported within the last {} seconds",
                            velstra_cloud_model::ceph::NODE_STALE_AFTER_MS / 1000
                        )
                    });
                }
                let verdict = may_migrate(&instance, source, to, &cached, mode, &footprint);
                let d = velstra_cloud_proto::convert::destination_of(id, verdict.as_ref().err());
                json!({ "node": d.node, "allowed": d.allowed, "why": d.why, "detail": d.detail })
            })
            .collect();
        // Echoed back, because the answer is only true of one mode and a client
        // that asked for the other should be able to tell.
        Ok(json!({ "from": from, "mode": mode, "destinations": destinations }))
    }

    async fn node(&self, id: &str) -> ApiResult<Option<Node>> {
        let Ok(name) = ResourceName::parse(&format!("nodes/{id}")) else {
            return Ok(None);
        };
        match self.typed::<NodeSpec, NodeStatus>(&name).await {
            Ok(node) => Ok(Some(node)),
            Err(e) if e.code == Code::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// The nodes holding a verified copy of an image. An image nobody has is
    /// not an error here — it is a destination that cannot receive, which is
    /// what `may_migrate` says about it.
    ///
    /// Worked out from what each node reports about itself, not read off the
    /// image. Which nodes hold a copy is an *aggregate*, and an aggregate is not
    /// a fact anybody owns — a `cached_on` list on the image would need every
    /// node in the cell writing into one field, which is the shared mutable list
    /// invariant 1 exists to forbid. So each node says what it holds and this
    /// adds them up, which also means the answer cannot be stale in the way a
    /// list maintained by a departed node would be.
    async fn image_cached_on(&self, image: &str, scratch: &mut Scratch) -> ApiResult<Vec<String>> {
        let Ok(name) = ResourceName::parse(image) else {
            return Ok(Vec::new());
        };
        if name.collection() != "images" {
            return Ok(Vec::new());
        }
        // Through the object, because a node files the bytes under their digest
        // and the object's name is a name. Comparing the two directly answered
        // "cached nowhere" about every image in the cell, including one a guest
        // was demonstrably running from.
        let Ok(object): ApiResult<velstra_cloud_model::resources::Image> = self.typed(&name).await
        else {
            return Ok(Vec::new());
        };
        let Some(stored) = velstra_cloud_model::images::stored_name(&object.spec.digest) else {
            return Ok(Vec::new());
        };
        let nodes = scratch.nodes(self).await?;
        Ok(nodes_holding(&stored, &nodes))
    }

    // ---- quota ------------------------------------------------------------

    /// Refuse a create that would take a project past what it may have.
    ///
    /// Counted from the store every time, never from a running total: a total
    /// that is incremented on create and decremented on delete is wrong the
    /// first time either half is missed, and it fails closed — a project that
    /// slowly loses capacity it never used is the classic version of this bug.
    ///
    /// A zero limit means "no limit set" rather than "nothing allowed",
    /// because a project created without a quota is one nobody has decided
    /// about yet, and the alternative is an API that refuses everything until
    /// somebody notices.
    /// Refuse to create a resource in a cell that does not own its project.
    ///
    /// A project records where its resources live (`ProjectSpec.cell`), and that
    /// is what a router resolves. This is the check behind the router: without
    /// it, a request that reached the wrong cell — a stale directory, a client
    /// with a hardcoded endpoint, a router that has not learned a new project
    /// yet — would be answered rather than redirected, and the project's
    /// resources would end up scattered across cells with nothing recording
    /// that they are.
    ///
    /// The refusal **names the cell that should have answered**. That is the
    /// difference between an error a client can act on and one that only says
    /// no: a router follows it, and a person reading it knows where to look.
    ///
    /// A project with no recorded home is answered here, which is what makes a
    /// single-cell installation need no configuration at all and what keeps a
    /// project created a moment ago from being refused while the record
    /// propagates. Only a project that has *said* it lives elsewhere is refused.
    async fn check_cell(&self, name: &ResourceName, kind: &str) -> ApiResult<()> {
        // Global collections are not routed: every cell holds every project.
        if velstra_cloud_model::routing::is_global_collection(kind) {
            return Ok(());
        }
        let Some(project) = velstra_cloud_model::routing::project_of(name) else {
            // A cell's own hardware. It never moves, so the cell being asked is
            // the cell that owns it.
            return Ok(());
        };
        let project_name = ResourceName::parse(&format!("projects/{project}"))?;
        let Ok(project) = self
            .typed::<ProjectSpec, ProjectStatus>(&project_name)
            .await
        else {
            // No such project here. Refusing on that basis would be this check
            // deciding a question that belongs to the create itself, which
            // reports a missing parent in its own words.
            return Ok(());
        };
        let home = &project.spec.cell;
        if home.is_empty() || home == &self.inner.placement.cell {
            return Ok(());
        }
        Err(ApiError::new(
            Code::FailedPrecondition,
            format!(
                "{} lives in cell {home}, and this is cell {}; send this request there",
                project_name, self.inner.placement.cell
            ),
        )
        .at("meta.name"))
    }

    /// Refuse a spec that would put a project over one of its caps.
    ///
    /// `replacing` is the object whose spec this one takes the place of, or
    /// `None` for something being made. It exists because this is asked on
    /// **both** doors: a cap enforced only at create is not a cap, it is a
    /// speed bump — a tenant capped at eight vCPUs made a one-vCPU guest and
    /// patched it to five hundred and twelve, and the platform said 200 and
    /// then reported itself as sixty-four times over its own limit.
    ///
    /// Every dimension below is a fresh sum over what exists plus the one being
    /// written. On a change the object being changed is taken out of that sum
    /// first, so what is counted is the world as it would be afterwards — not
    /// the old guest and the new one together, which would refuse a tenant at
    /// their cap for making their guest *smaller*.
    async fn check_quota(
        &self,
        name: &ResourceName,
        kind: &str,
        spec: &Value,
        replacing: Option<&ResourceName>,
    ) -> ApiResult<()> {
        if kind != "instances"
            && kind != "volumes"
            && kind != "floatingips"
            && kind != "load-balancers"
            && kind != "snapshots"
            && kind != "backups"
        {
            // `device-classes` is deliberately absent: a class is a definition
            // of what hardware exists, not a thing a project holds. What is
            // capped is how many devices an *instance* asks for, which is
            // counted on the instance above.
            return Ok(());
        }
        let Some(project) = name.project() else {
            return Ok(());
        };
        let project_name = ResourceName::parse(&format!("projects/{project}"))?;
        // Nothing to charge against. Refusing here would add a precondition the
        // contract does not state; the create stands, uncounted.
        let Ok(project) = self
            .typed::<ProjectSpec, ProjectStatus>(&project_name)
            .await
        else {
            return Ok(());
        };
        let quota = &project.spec.quota;
        let parent = project_name.to_string();

        // Counted from what is stored each time, never from a running total, for
        // the reason the whole quota system is: a total that is incremented on
        // create and decremented on delete is wrong the first time either half
        // is missed, and it fails closed — a project that slowly loses capacity
        // it never used. So every dimension here is a fresh sum over the objects
        // that exist plus the one being created.
        match kind {
            "instances" => {
                let wanted: InstanceSpec = serde_json::from_value(spec.clone())?;
                let existing = without(
                    self.typed_list::<InstanceSpec, InstanceStatus>(&parent, "instances")
                        .await?,
                    replacing,
                );
                let count = existing.len() as u32 + 1;
                let vcpus = existing.iter().map(|i| i.spec.vcpus).sum::<u32>() + wanted.vcpus;
                let memory =
                    existing.iter().map(|i| i.spec.memory_mib).sum::<u64>() + wanted.memory_mib;
                exceeded(quota.instances as u64, count as u64, "instances", "spec")?;
                exceeded(quota.vcpus as u64, vcpus as u64, "vCPUs", "spec.vcpus")?;
                exceeded(quota.memory_mib, memory, "MiB of memory", "spec.memoryMib")?;
                // A guest's root disk is storage the project holds, and the
                // count that the project's own status reports has always said
                // so — this door did not, so a project capped at a hundred
                // gibibytes could take a terabyte in root disks and read back
                // a status saying it was ten times over. Admission and the
                // count now ask the same question.
                let disks = self.volume_gib_now(&parent, &existing).await? + wanted.root_disk_gib;
                exceeded(quota.volume_gib, disks, "GiB of volume", "spec.rootDiskGib")?;
                // Counted since the field existed, enforced from here. Hardware
                // exists once, so a dimension that is reported and not enforced
                // is the one shape of limit that is purely decorative.
                let devices = existing
                    .iter()
                    .map(|i| i.spec.devices.len() as u64)
                    .sum::<u64>()
                    + wanted.devices.len() as u64;
                exceeded(quota.devices as u64, devices, "devices", "spec.devices")?;
            }
            "volumes" => {
                let wanted: VolumeSpec = serde_json::from_value(spec.clone())?;
                let existing = without(
                    self.typed_list::<VolumeSpec, velstra_cloud_model::resources::VolumeStatus>(
                        &parent, "volumes",
                    )
                    .await?,
                    replacing,
                );
                let count = existing.len() as u32 + 1;
                // Not filtered: a volume's change never alters an instance's
                // root disk, and vice versa.
                let instances: Vec<Instance> = self.typed_list(&parent, "instances").await?;
                let gib = existing.iter().map(|v| v.spec.size_gib).sum::<u64>()
                    + instances.iter().map(|i| i.spec.root_disk_gib).sum::<u64>()
                    + wanted.size_gib;
                // Two independent limits on the same collection: a count of
                // objects and a sum of gibibytes. Either can be the one a
                // project hits, so both are checked and the one that fails names
                // itself.
                exceeded(quota.volumes as u64, count as u64, "volumes", "spec")?;
                exceeded(quota.volume_gib, gib, "GiB of volume", "spec.sizeGib")?;
            }
            "floatingips" => {
                let existing = without(
                    self.typed_list::<
                        velstra_cloud_model::resources::FloatingIpSpec,
                        velstra_cloud_model::resources::FloatingIpStatus,
                    >(&parent, "floatingips")
                    .await?,
                    replacing,
                );
                let count = existing.len() as u64 + 1;
                exceeded(quota.floating_ips as u64, count, "floating IPs", "spec")?;
            }
            "snapshots" => {
                let existing = without(
                    self.typed_list::<SnapshotSpec, SnapshotStatus>(&parent, "snapshots")
                        .await?,
                    replacing,
                );
                let count = existing.len() as u64 + 1;
                exceeded(quota.snapshots as u64, count, "snapshots", "spec")?;
                // What the ones that exist occupy. The new one adds nothing
                // here because nothing has been written yet — how much a
                // snapshot takes is the pool's answer, and it arrives on the
                // status afterwards. So this refuses the request *after* the
                // project is already over, which is the honest bound a size
                // nobody can state in advance allows.
                let gib = existing.iter().map(|s| s.status.size_gib).sum::<u64>();
                exceeded(quota.snapshot_gib, gib, "GiB of snapshot", "spec")?;
            }
            "backups" => {
                let existing = without(
                    self.typed_list::<
                        velstra_cloud_model::backup::BackupSpec,
                        velstra_cloud_model::backup::BackupStatus,
                    >(&parent, "backups")
                    .await?,
                    replacing,
                );
                let count = existing.len() as u64 + 1;
                exceeded(quota.backups as u64, count, "backups", "spec")?;
                let gib = existing.iter().map(|b| b.status.size_gib).sum::<u64>();
                exceeded(quota.backup_gib, gib, "GiB of backup", "spec")?;
            }
            _ => {
                let existing = without(
                    self.typed_list::<LoadBalancerSpec, LoadBalancerStatus>(
                        &parent,
                        "load-balancers",
                    )
                    .await?,
                    replacing,
                );
                let count = existing.len() as u64 + 1;
                exceeded(quota.load_balancers as u64, count, "load balancers", "spec")?;
            }
        }
        Ok(())
    }

    /// One project's readings for one month, read as a key range.
    ///
    /// **Why not simply list them.** A reading is filed under the zero-padded
    /// millisecond of its interval, so the lexical order of the names *is* time
    /// order — and listing the collection to answer "what did this project have
    /// in August" decoded every reading of every project since the cell was
    /// built. Ninety days hourly is two thousand rows per project; a tenant
    /// asking about their own bill made the API decode everybody's.
    ///
    /// So it starts at the month's own key and stops at the first row past it.
    /// A month is at most a few hundred readings whatever the cell has been
    /// doing since.
    async fn readings_between(
        &self,
        project: &ResourceName,
        from: Timestamp,
        until: Timestamp,
    ) -> ApiResult<Vec<velstra_cloud_model::resources::UsageRecord>> {
        use velstra_cloud_model::usage::id_for;

        let collection = self.collection("usage")?;
        let under = format!("{project}/usage/");
        // Exclusive, so the first key asked for is the one *below* the month's
        // first id. The ids are fixed-width, so subtracting a millisecond is a
        // string one place below the boundary and never skips a reading taken
        // exactly on it.
        let mut after = Some(format!(
            "{under}{}",
            id_for(Timestamp(from.0.saturating_sub(1)))
        ));
        let mut found = Vec::new();
        loop {
            let page = collection
                .list_page(after.as_deref(), READINGS_PER_PAGE)
                .await?;
            let Some(end) = page.last else {
                return Ok(found);
            };
            for document in page.documents {
                // Through `joined`, because a stored name serialises as its
                // segments and not as a string — the mistake that made this
                // scan find nothing at all the first time.
                let Some(name) = joined(&document["meta"]["name"]) else {
                    continue;
                };
                // Past this project's rows entirely: the listing is one range
                // over every project, and the next project's keys sort after
                // this one's.
                if !name.starts_with(&under) {
                    return Ok(found);
                }
                let Ok(record) =
                    serde_json::from_value::<velstra_cloud_model::resources::UsageRecord>(document)
                else {
                    continue;
                };
                if record.spec.at.0 >= until.0 {
                    return Ok(found);
                }
                found.push(record);
            }
            if !page.more {
                return Ok(found);
            }
            after = Some(end);
        }
    }

    /// The gibibytes a project already holds: its volumes, plus the root disks
    /// of the guests it is running.
    ///
    /// One place, because the two doors that ask — creating a volume and
    /// creating a guest — were answering differently, and the count the
    /// project's own status reports was a third answer again.
    async fn volume_gib_now(&self, parent: &str, instances: &[Instance]) -> ApiResult<u64> {
        let volumes: Vec<Volume> = self.typed_list(parent, "volumes").await?;
        Ok(volumes.iter().map(|v| v.spec.size_gib).sum::<u64>()
            + instances.iter().map(|i| i.spec.root_disk_gib).sum::<u64>())
    }

    // ---- typed helpers ----------------------------------------------------

    /// Read an object as the model type it is. The round trip through JSON is
    /// the price of one erased collection layer, and it is paid on reads that
    /// need the real type — placement and quota — rather than on every request.
    pub async fn typed<S, T>(&self, name: &ResourceName) -> ApiResult<Resource<S, T>>
    where
        S: serde::de::DeserializeOwned,
        T: serde::de::DeserializeOwned,
    {
        let collection = self.collection(name.collection())?;
        let document = collection
            .get(&name.to_string())
            .await?
            .ok_or_else(|| ApiError::not_found(name))?;
        Ok(serde_json::from_value(document)?)
    }

    pub async fn typed_list<S, T>(&self, parent: &str, kind: &str) -> ApiResult<Vec<Resource<S, T>>>
    where
        S: serde::de::DeserializeOwned,
        T: serde::de::DeserializeOwned,
    {
        let collection = self.collection(kind)?;
        collection
            .list_strict()
            .await?
            .into_iter()
            .filter(|document| under(document, parent))
            .map(|document| serde_json::from_value(document).map_err(ApiError::from))
            .collect()
    }

    fn name_for(&self, parent: &str, kind: &str, body: &Value) -> ApiResult<ResourceName> {
        let stated = body
            .get("meta")
            .and_then(|m| m.get("name"))
            .and_then(joined);
        let id = body
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty());
        // An image's name is for people; its bytes are addressed by their
        // digest, which is a separate thing and lives in the spec.
        //
        // Those two were one string for a while and it was wrong in both
        // directions: the node parsed the digest out of the *name*, so an image
        // called `debian13` failed at boot with "carries no sha256 digest in its
        // name" — and the fix that made the name *be* the digest gave every
        // operator a list of `sha256-cbf3e1f588f02f8d738dbecb…` to choose an
        // operating system from. The node reads `spec.digest` now, so a name can
        // be a name.
        //
        // What is minted when nobody supplies one is readable: the family and
        // enough of the digest to tell two builds apart — `debian-13-cbf3e1f5`
        // — because an id nobody can say out loud is an id nobody will use.
        if kind == "images"
            && stated.is_none()
            && id.is_none()
            && let Some(digest) = body
                .get("spec")
                .and_then(|s| s.get("digest"))
                .and_then(Value::as_str)
                .filter(|d| !d.is_empty())
        {
            let short: String = digest
                .rsplit(':')
                .next()
                .unwrap_or(digest)
                .chars()
                .take(8)
                .collect();
            let family = body
                .get("spec")
                .and_then(|s| s.get("family"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            let readable = if family.is_empty() {
                format!("image-{short}")
            } else {
                format!("{family}-{short}")
            };
            let full = if parent.is_empty() {
                format!("{kind}/{readable}")
            } else {
                format!("{parent}/{kind}/{readable}")
            };
            return Ok(ResourceName::parse(&full)?);
        }
        let name = match (stated, id) {
            (Some(name), _) => name,
            (None, Some(id)) if parent.is_empty() => format!("{kind}/{id}"),
            (None, Some(id)) => format!("{parent}/{kind}/{id}"),
            // Minted, because the alternative is asking a person to invent an
            // identifier before they may have a machine. That was the old
            // behaviour and it put the platform's naming scheme in front of
            // every first use of it — a console cannot offer "create" without
            // first teaching what a resource id is.
            //
            // The trade is real and is the reason this used to be refused: a
            // create with no id is **not idempotent**, so a client that retries
            // a request whose answer it never saw gets a second object. A client
            // that needs a retry to be safe sends the id, which is still the way
            // every controller and every script here does it. The name is in the
            // response either way.
            (None, None) if parent.is_empty() => format!("{kind}/{}", minted(kind)),
            (None, None) => format!("{parent}/{kind}/{}", minted(kind)),
        };
        let name = ResourceName::parse(&name)?;
        if name.collection() != kind {
            return Err(ApiError::invalid(format!(
                "{name} is not in {kind}; the name in the body and the collection in the path must agree"
            ))
            .at("meta.name"));
        }
        let stated_parent = name.parent().map(|p| p.to_string()).unwrap_or_default();
        if stated_parent != parent {
            return Err(
                ApiError::invalid(format!("{name} does not live under {parent}")).at("meta.name"),
            );
        }
        Ok(name)
    }
}

/// An id for a caller who did not bring one.
///
/// The kind in the singular and enough of a uuid to be unique in a cell —
/// `instance-3f9a2c81` — because an id nobody chose still has to be readable in
/// a list, a URL and an error message. Not a uuid on its own: a person reading
/// `projects/home/instances/3f9a2c81-…` cannot tell what they are looking at.
fn minted(kind: &str) -> String {
    // Every collection this API serves is a plain plural — instances, images,
    // networks, floatingips — so one `s` is the whole of it. A kind that is not
    // keeps its name rather than losing a letter.
    let singular = kind.strip_suffix('s').unwrap_or(kind);
    let uid = uuid::Uuid::new_v4().to_string();
    format!("{singular}-{}", &uid[..8])
}

/// The answer to "that name is taken", as a sentence about the thing the caller
/// asked for.
///
/// The store can only say that a key exists, and the key is not what anybody
/// typed. Here the collection and the id are both known, and the id is the
/// control the operator has to change — so the error names it, and lands on the
/// field rather than in a banner.
fn taken(error: ApiError, kind: &str, name: &ResourceName) -> ApiError {
    if error.code != Code::AlreadyExists {
        return error;
    }
    let singular = kind.strip_suffix('s').unwrap_or(kind);
    // "a instance" is the sort of thing that makes an interface look
    // machine-written, and this sentence is read by a person every time
    // somebody reuses a name.
    let article = match singular.chars().next() {
        Some('a' | 'e' | 'i' | 'o' | 'u') => "an",
        _ => "a",
    };
    let message = match name.parent() {
        Some(parent) => format!(
            "{article} {singular} called {} already exists in {parent}",
            name.id()
        ),
        None => format!("{article} {singular} called {} already exists", name.id()),
    };
    ApiError::new(Code::AlreadyExists, message).at("id")
}
/// The same list without the object a change is about.
///
/// Quota counts the world as it would be after the write, so the object being
/// replaced is not also counted in its old shape.
fn without<S, T>(
    objects: Vec<Resource<S, T>>,
    replacing: Option<&ResourceName>,
) -> Vec<Resource<S, T>> {
    let Some(name) = replacing else {
        return objects;
    };
    objects
        .into_iter()
        .filter(|o| &o.meta.name != name)
        .collect()
}

/// Refuse a dimension that would go over, and say that waiting will not help.
///
/// A quota refusal and a rate-limit refusal are both `RESOURCE_EXHAUSTED` and
/// both arrive as `429`, which is AIP-consistent and is a trap: a client
/// library that retries a `429` on a backoff retries a full project for ever.
/// The two are told apart by `Retry-After` — the limiter sets one, this never
/// will, because there is no moment at which this request starts working on
/// its own. The sentence says so outright, because a header is not what the
/// person reading a log sees.
fn exceeded(limit: u64, wanted: u64, what: &str, field: &str) -> ApiResult<()> {
    if limit == 0 || wanted <= limit {
        return Ok(());
    }
    Err(ApiError::new(
        Code::ResourceExhausted,
        format!(
            "the project may have {limit} {what}, and this would make {wanted}. Waiting will \
             not change that: delete something, or ask the cell for a higher limit."
        ),
    )
    .at(field))
}

/// Who a read is for, as far as the page loop and the event stream are
/// concerned.
///
/// Two cases and no third: either every object that survives the filter goes
/// through, or each one is checked against a caller first. Modelled as a type
/// rather than an `Option<Identity>` so "no identity" cannot be read as "deny
/// everything" by a future reader — it means the caller has *already* been
/// authorised, on the parent, which is the common path and the one where being
/// wrong is silent.
///
/// One type for both paths on purpose. A list and a watch answer the same
/// question about the same objects, and the moment they answer it in two
/// different shapes is the moment one of them grows a case the other does not —
/// which is how the watch came to have no authorisation at all while the list
/// had it all along.
///
/// Owns its identity rather than borrowing: the stream outlives the call that
/// built it, and a lifetime here would push that problem into every caller.
#[derive(Clone)]
enum Gate {
    Everything,
    /// A node agent's stream. Everything it may read, and *raw*: the computed
    /// answers below are presentation for people, and an agent that reads a
    /// decorated object writes its own undecorated one straight back — every
    /// pass, for ever. Found live as three writes a second on a settled cell:
    /// `answer_port` rewrote `Ready` on the way out, the agent rewrote it on
    /// the way back, and each write woke the watch that started the next pass.
    ///
    /// Except for who is in a security group, which nobody but the API can tell
    /// it and which it never writes back. See [`crate::membership`].
    Machine,
    Readable(Identity),
}

/// A document's resource name, which is also the order everything is paged in.
///
/// The store keys an object as its collection prefix plus this exact string, so
/// key order inside a collection *is* name order — which is what lets a page
/// token carry a name and still be honoured by a read that goes to the store.
fn name_of(document: &Value) -> Option<String> {
    joined(&document["meta"]["name"])
}

/// Whether a document's name sits under `parent`. An empty parent is the whole
/// collection, which is what a root collection like `nodes` always is.
fn under(document: &Value, parent: &str) -> bool {
    parent.is_empty()
        || name_of(document).is_some_and(|name| {
            name.strip_prefix(parent)
                .is_some_and(|rest| rest.starts_with('/'))
        })
}

/// The halves a client does not own.
///
/// `status` is the agent's, and every other piece of `meta` is the platform's:
/// a uid it did not mint, a generation it did not earn, a finalizer it does not
/// hold. Naming the field is the whole point — "invalid request" on a body with
/// forty fields is a guessing game.
/// Refuse an image that arrives carrying a signature nothing will check.
///
/// The reason is on the field itself
/// ([`velstra_cloud_model::resources::ImageSpec::signature`]); the short version
/// is that the platform will not hold a security claim it cannot verify,
/// because everywhere it is displayed becomes evidence somebody will cite.
///
/// A tenant that could mark a network external could mint itself a public
/// range by writing a CIDR into a subnet.
///
/// So the flag is an operator's, and it is refused rather than ignored: a
/// silently dropped `external: true` would leave somebody believing they had a
/// public network and wondering why nothing reaches it.
/// What else comes with each of a node's passable devices.
///
/// Passing one device through takes its whole IOMMU group — the hardware cannot
/// isolate less than that — and an operator who learns it afterwards learns it
/// from an outage. [`velstra_cloud_model::pci::offerable`] already refuses a
/// device whose group has a busy member, so nothing unsafe can be *assigned*;
/// what was missing is the sentence before the decision.
///
/// Computed rather than reported, for one specific reason. The wire already
/// carries every device's `iommuGroup`, so a console could group them itself —
/// and would get the interesting case backwards. A device with no group means
/// "this machine cannot isolate it", and `group_members` answers with the
/// device alone; a client-side filter on equality would instead collect every
/// IOMMU-less device on the node into one imaginary group, which reads as "all
/// of these come together" when the truth is that none of them can be passed at
/// all.
fn answer_node(document: &mut Value) {
    // `pci_devices`, not `devices` — the latter is this node's *block* devices,
    // which the Ceph disk picker reads. Two inventories of one machine's
    // hardware, and they are not the same list.
    let Some(devices) = document
        .get("status")
        .and_then(|s| s.get("pci_devices"))
        .and_then(Value::as_array)
    else {
        return;
    };
    let Ok(parsed) =
        serde_json::from_value::<Vec<velstra_cloud_model::pci::PciDevice>>(json!(devices))
    else {
        return;
    };
    let with: Vec<Value> = parsed
        .iter()
        .map(|d| json!(velstra_cloud_model::pci::group_members(d, &parsed)))
        .collect();
    for (device, members) in document["status"]["pci_devices"]
        .as_array_mut()
        .into_iter()
        .flatten()
        .zip(with)
    {
        device["group_with"] = members;
    }
}

/// What a running guest has been asked for and will only get when it restarts.
///
/// The fifth computed field, and the one with the sharpest reason for existing.
/// A guest that is resized while it runs takes the new numbers at its next
/// start, not now — that is ordinary and correct. What was not correct is that
/// nothing said so: the spec read 8 vCPUs, `observedGeneration` caught up
/// because the agent had genuinely handled the change, `Ready` was true, and
/// the guest went on running on 4. Every screen agreed it had converged.
///
/// The arithmetic and the reason were written down in
/// [`velstra_cloud_model::resources::pending_changes`] — whose own comment says
/// the alternative "is a spec that reads as applied while the guest runs on the
/// old numbers", because that is what shipped — and then nothing ever called
/// it. The agent already reports `status.runningSize`; this is the half that
/// reads it.
///
/// Computed rather than stored, like the four above: it is a comparison between
/// a spec and a status, and a third copy of it could disagree with both.
/// Absent, rather than an empty list, when there is nothing pending — a field
/// that is always there is one a reader has to inspect to learn nothing.
fn answer_instance(document: &mut Value) {
    // Only a guest has one, and only a running guest has it set: a stopped one
    // has nothing to differ from, and its next start gives it the spec by
    // construction.
    if document
        .get("status")
        .and_then(|s| s.get("running_size"))
        .is_none_or(Value::is_null)
    {
        return;
    }
    let Ok(instance) =
        serde_json::from_value::<velstra_cloud_model::resources::Instance>(document.clone())
    else {
        // A document that will not parse as an instance is not one. Reading it
        // as a guest with nothing pending would be an answer about an object
        // this function never understood.
        return;
    };
    let pending = velstra_cloud_model::resources::pending_changes(&instance);
    if pending.is_empty() {
        return;
    }
    document["status"]["pending_changes"] = json!(pending);
}

/// A `file://` source names a file on the platform's own machines.
///
/// A capture writes such an image itself, and publishing one copies what is
/// already there. Beyond that it is an operator's to say. `before` is what the
/// image has now, so that sending the whole object back changes nothing.
fn refuse_a_local_source_from_a_tenant(
    sent: Option<&Value>,
    before: Option<&str>,
    is_operator: bool,
) -> ApiResult<()> {
    let Some(source) = sent
        .and_then(|spec| spec.get("source_url"))
        .and_then(Value::as_str)
    else {
        return Ok(());
    };
    let is_local = source
        .trim_start()
        .get(..5)
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("file:"));
    if !is_local || is_operator || before == Some(source) {
        return Ok(());
    }
    Err(ApiError::forbidden(
        "only a cell operator may name a file on the platform's machines as an image's source. \
         Give an http:// or https:// source, or make an image of a guest with a capture.",
    )
    .at("spec.source_url"))
}

/// Which machine types there are for a guest. Who may choose one is said in
/// [`fields`].
fn refuse_an_unknown_machine_type(spec: &Value) -> ApiResult<()> {
    let Some(stated) = spec.get("machine_type").filter(|t| !t.is_null()) else {
        return Ok(());
    };
    let is_known = stated
        .as_str()
        .is_some_and(|t| velstra_cloud_model::hypervisor::board_version(t).is_some());
    if is_known {
        return Ok(());
    }
    Err(ApiError::new(
        Code::InvalidArgument,
        format!("{stated} is not a machine type guests are started with; one is `pc-i440fx-10.0`"),
    )
    .at("spec.machineType"))
}

/// A ratio that would promise a cell's worth of processor out of one machine.
///
/// There is no correct number here and the platform does not pretend to know
/// one — four is ordinary, sixteen is a lab, and the right answer depends on
/// what the guests do all day. What is refused is the range where the ratio has
/// stopped being a trade and become a way of hiding that a cell is full: past
/// thirty-two, a machine's guests are getting a thirty-second of a core each
/// and "it is slow" stops being diagnosable from anything the platform reports.
const MOST_VCPUS_PER_CORE: u64 = 32;

fn refuse_an_unusable_overcommit(spec: &Value) -> ApiResult<()> {
    let Some(ratio) = spec.get("vcpu_overcommit") else {
        return Ok(());
    };
    let Some(ratio) = ratio.as_u64() else {
        return Err(
            ApiError::invalid("a vcpu overcommit is a whole number of vcpus per core")
                .at("spec.vcpuOvercommit"),
        );
    };
    if ratio > MOST_VCPUS_PER_CORE {
        return Err(ApiError::invalid(format!(
            "{ratio} vcpus per core is past {MOST_VCPUS_PER_CORE}, where the ratio stops being a              trade and becomes a way of hiding that the cell is full — every guest on the machine              would get a fraction of a core and being slow would stop being diagnosable"
        ))
        .at("spec.vcpuOvercommit"));
    }
    Ok(())
}

/// An explicitly *empty* signature is not a claim and is not refused: a client
/// echoing back an object it read, or clearing the field, must not be told off
/// for it.
impl Api {
    /// Judge `spec.signature` before an image is stored.
    ///
    /// Three answers, and only two of them store anything: no signature is an
    /// unsigned image and is fine; one that verifies under a configured key is
    /// kept; one that does not — or one offered to a cell with no keys — is
    /// refused at the field with the reason. Nothing that failed is ever
    /// stored, which is what makes a stored signature mean *verified*.
    fn judge_image_signature(&self, spec: &Value, digest: Option<&str>) -> ApiResult<()> {
        use velstra_cloud_model::images::{SignatureVerdict, judge_signature};
        let signature = spec.get("signature").and_then(Value::as_str);
        if signature.is_none_or(|s| s.trim().is_empty()) {
            return Ok(());
        }
        let Some(digest) = digest else {
            return Err(ApiError::invalid(
                "spec.signature is over the digest, and this image has none yet; publish the \
                 image with its digest (or from one that has it) and sign that",
            )
            .at("spec.signature"));
        };
        match judge_signature(digest, signature, &self.inner.image_signing_keys) {
            SignatureVerdict::Unsigned | SignatureVerdict::Verified { .. } => Ok(()),
            SignatureVerdict::Refused(why) => Err(ApiError::invalid(why).at("spec.signature")),
        }
    }
}

fn refuse_unwritable(body: &Value) -> ApiResult<()> {
    if body.get("status").is_some() {
        return Err(ApiError::invalid(
            "status is written by the agent that owns the object, and is read-only here",
        )
        .at("status"));
    }
    crate::shape::an_object(body.get("spec"), "spec")?;
    crate::shape::an_object(body.get("meta"), "meta")?;
    if let Some(Value::Object(meta)) = body.get("meta") {
        crate::shape::an_object(meta.get("labels"), "meta.labels")?;
        for key in meta.keys() {
            if key != "labels" && key != "name" {
                return Err(ApiError::invalid(format!(
                    "meta.{key} is maintained by the platform; a client writes spec and labels"
                ))
                .at(format!("meta.{key}")));
            }
        }
    }
    Ok(())
}

/// The shape a create answers with, per the contract: the operation to follow
/// and the object it is about.
pub fn created_body(created: &Created) -> Value {
    let mut body = Map::new();
    body.insert(
        "operation".into(),
        Value::String(joined(&created.operation["meta"]["name"]).unwrap_or_default()),
    );
    body.insert("target".into(), Value::String(created.target.clone()));
    // Present only when a node was registered, and even then it is the one field
    // in this API returned once and never again — the node's agent token.
    if let Some(token) = &created.node_token {
        body.insert("nodeToken".into(), Value::String(token.clone()));
    }
    if let Some(token) = &created.pool_token {
        body.insert("poolToken".into(), Value::String(token.clone()));
    }
    // The whole hand-off in one string, when this API can be reached at all.
    // See docs/joining.md.
    if let Some(join) = &created.join_token {
        body.insert("joinToken".into(), Value::String(join.clone()));
    }
    Value::Object(body)
}

/// Refuse a security-group rule that cannot mean what it says.
///
/// At the edge rather than in the agent, because the alternative is a rule that
/// is accepted, stored, shown back on read and then quietly skipped by whichever
/// node reads it — which is the failure this whole feature exists to remove, in
/// miniature. The agent skips such a rule too, but only as the belt to this
/// brace, for a group written by an older version of this software.
/// A role has to grant something, and something narrower than a rung.
///
/// Every grant names the collections it applies to and the list may not be
/// empty. There is no wildcard, and that is the whole shape of the feature: a
/// custom role is **always narrower than a rung, by construction**. Somebody who
/// wants "everything" has four of those already, and a custom role that could
/// mean it would be a second spelling of `admin` with no way to tell them apart
/// in a list of who may do what.
fn check_role(spec: &Value) -> ApiResult<()> {
    let grants = spec.get("grants").and_then(Value::as_array);
    if grants.is_none_or(|g| g.is_empty()) {
        return Err(ApiError::invalid(
            "a role grants something. Name at least one verb and the collections it applies to, \
             as in `[{\"verb\": \"operate\", \"collections\": [\"instances\"]}]`.",
        )
        .at("spec.grants"));
    }
    for (i, grant) in grants.expect("checked").iter().enumerate() {
        let collections = grant.get("collections").and_then(Value::as_array);
        if collections.is_none_or(|c| c.is_empty()) {
            return Err(ApiError::invalid(
                "a grant names the collections it applies to, and there is no wildcard: a role \
                 that meant `everything` would be a second spelling of one of the four rungs.",
            )
            .at(format!("spec.grants[{i}].collections")));
        }
        for (j, named) in collections.expect("checked").iter().enumerate() {
            let named = named.as_str().unwrap_or_default();
            if !COLLECTIONS.contains(&named) {
                return Err(ApiError::invalid(format!(
                    "there is no collection called `{named}`. A grant over one that does not \
                     exist is a permission nobody will ever hold, which reads exactly like a \
                     permission that was never granted."
                ))
                .at(format!("spec.grants[{i}].collections[{j}]")));
            }
        }
    }
    Ok(())
}

/// An image has to say what bytes it is.
///
/// Checked here rather than left to the console, because the console cannot
/// express it: `from` supplies the digest, the format and the source, so those
/// three are required *unless* it is set — and a form field is required or it is
/// not. The browser asks for what it can; the API is what decides.
///
/// Without this an image with no digest was a perfectly acceptable object, and
/// the first thing to notice would have been a node with nothing to fetch.
/// Whether the document being checked is a whole spec or the part of one a
/// change carries.
///
/// It matters for exactly one class of rule: "this field must be present".
/// A patch carries what it changes, so judging one as if it were a whole spec
/// refuses every change for want of a field the object already has. That is
/// not hypothetical — it made images uneditable: the console offered a form,
/// and every save came back "an image says which bytes it is".
#[derive(Clone, Copy, PartialEq, Eq)]
enum Document {
    Whole,
    Part,
}

fn check_image(spec: &Value, document: Document) -> ApiResult<()> {
    let said = |key: &str| {
        spec.get(key)
            .and_then(Value::as_str)
            .is_some_and(|v| !v.is_empty())
    };
    if document == Document::Part {
        // Nothing below is about a field's *value*; they are all about a field
        // being there at all, which a change does not have to restate.
        return Ok(());
    }
    if said("from") {
        // Publishing. What is missing comes off the image being published from,
        // and `settle_published_image` has already put it here — so anything
        // still absent means that image was itself incomplete, which the
        // checks below then say.
        return Ok(());
    }
    if !said("digest") {
        return Err(ApiError::invalid(
            "an image says which bytes it is — `sha256:…` or `sha512:…` — because that is \
             what makes fetching \
             one verifiable. Name an existing image in `from` to publish it instead, and \
             everything describing the bytes is taken from that one.",
        )
        .at("spec.digest"));
    }
    // A URL *or* a guest. An image captured from a running machine has no URL
    // and never did: it says which instance it came from, which is the same
    // question answered the other way. Demanding the URL refused every capture
    // this platform makes.
    if !said("source_url") && !said("source_instance") {
        return Err(ApiError::invalid(
            "an image says where it came from: `sourceUrl` for bytes to fetch, or \
             `sourceInstance` for a guest it was captured from. Name an existing image in \
             `from` to publish it instead.",
        )
        .at("spec.source_url"));
    }
    Ok(())
}

/// Refuse a subnet that describes a segment the node cannot build.
///
/// **Where this was missing.** Nothing validated a subnet at all, and a node
/// takes its two fields almost verbatim: `plan` runs
/// `ip addr replace <gateway>/<prefix> dev <bridge>`, and the NAT rule is
/// written from the CIDR. The only check anywhere was that the gateway's
/// *family* matched the range — so a tenant could write `10.0.0.0/24` with a
/// gateway of `192.168.1.1` and put a route on the node that competes with its
/// own management address, or a CIDR of `0.0.0.0/0` and have the node
/// masquerade the world.
///
/// A subnet is one of the few things a tenant writes that a node acts on
/// directly, so this is where it is judged: a refusal here is a sentence
/// somebody reads, and the same mistake found on the node is a warning in a
/// journal on a machine they do not have.
fn check_subnet(spec: &Value, document: Document) -> ApiResult<()> {
    use velstra_cloud_model::network::Cidr;

    let text = |key: &str| spec.get(key).and_then(Value::as_str).unwrap_or_default();
    let (cidr, gateway) = (text("cidr"), text("gateway"));
    // A change carries what it changes, so a patch that names neither is not
    // about the shape of the segment.
    if document == Document::Part && cidr.is_empty() && gateway.is_empty() {
        return Ok(());
    }
    let Ok(range) = Cidr::parse(cidr) else {
        return Err(ApiError::invalid(format!(
            "`{cidr}` is not a range — a subnet is written `10.0.0.0/24` or `fd00:1::/64`, and \
             the node builds its segment out of exactly this"
        ))
        .at("spec.cidr"));
    };
    // A range this wide is not a subnet, it is every address there is: the
    // node would masquerade out of it and route into it, and nothing else on
    // the machine would be reachable.
    let too_wide = if range.address.is_ipv4() { 8 } else { 16 };
    if range.prefix_len < too_wide {
        return Err(ApiError::invalid(format!(
            "/{} is wider than a segment can be (/{too_wide} at most): the node holds this \
             range on a bridge and translates out of it, so a range that covers the machine's \
             own addresses takes the machine off its network",
            range.prefix_len
        ))
        .at("spec.cidr"));
    }
    // The gateway has to be inside the range, so this is about both.
    if let Some(what) = range.no_hosts_address() {
        return Err(ApiError::invalid(format!(
            "{cidr} has {what}, which no machine can hold as its own: no node could be the \
             gateway of this segment"
        ))
        .at("spec.cidr"));
    }
    if gateway.is_empty() {
        return Ok(());
    }
    let Ok(address) = gateway.parse::<std::net::IpAddr>() else {
        return Err(ApiError::invalid(format!(
            "`{gateway}` is not an address, and the node puts this one on a bridge as the \
             segment's way out"
        ))
        .at("spec.gateway"));
    };
    // The check that was actually missing. A gateway outside its own range is
    // a route the node installs on itself for somebody else's network.
    if !range.contains(address) {
        return Err(ApiError::invalid(format!(
            "the gateway {gateway} is not inside {cidr}, so no guest on this segment could \
             reach it — and the node would hold that address on its bridge, competing with \
             whatever else on this machine is on {gateway}"
        ))
        .at("spec.gateway"));
    }
    Ok(())
}

/// Refuse a network MTU no wire could carry.
///
/// A shape check, like `check_subnet`'s `/8` rule: it catches the typo, not the
/// mismatch. Whether a given MTU fits a given node's wire is a fact about that
/// node and is judged there, on the port. What *is* knowable here is that
/// nothing below 1280 is an MTU on a network that has or could have a v6
/// subnet, and nothing above 9000 is one at all — and `mtu: 42` used to be
/// stored and handed to every guest on the network over DHCP.
///
/// Zero is not refused: it means "the default", which `settle_network` fills
/// in with 1450.
fn check_network(spec: &Value, document: Document) -> ApiResult<()> {
    const SMALLEST: u64 = 1280;
    const LARGEST: u64 = 9000;
    let _ = document;
    let Some(mtu) = spec.get("mtu").and_then(Value::as_u64) else {
        return Ok(());
    };
    if mtu == 0 || (SMALLEST..=LARGEST).contains(&mtu) {
        return Ok(());
    }
    Err(ApiError::invalid(format!(
        "{mtu} is not an MTU a wire carries: between {SMALLEST} (IPv6's minimum) and \
         {LARGEST} (jumbo). Whether it fits *this cell's* wires is judged on each node that \
         carries a port of this network, and said on the port."
    ))
    .at("spec.mtu"))
}

/// Refuse a port whose pinned address is not an address.
///
/// **A range is not an address.** The node takes `spec.address` almost verbatim
/// into two nftables tables: the filter jumps into this port's chains on
/// `ip daddr <address>` and `ip saddr <address>`, and every one of those chains
/// ends in a terminal drop — so `10.20.0.0/24` sends every guest on the segment
/// into one tenant's rules and drops whatever those rules do not name. The
/// anti-spoof table widens by the same string, and a remote-group expansion
/// becomes the whole prefix.
///
/// Nothing else in the platform agrees about what such a value means, which is
/// the argument for one door rather than four patches: the balancer parses it
/// with `parse::<IpAddr>()` and silently drops the member, the metadata service
/// refuses it, the filter widens. It is refused here instead — and *not*
/// normalised down to its host part, because a value that quietly means
/// something other than what was typed is the failure this exists to prevent.
///
/// **And a MAC is six bytes.** A node starts no guest whose port says anything
/// else. Better said here, to whoever is writing it.
fn check_port(spec: &Value, document: Document) -> ApiResult<()> {
    let mac = spec.get("mac").and_then(Value::as_str);
    if mac.is_some_and(|m| velstra_cloud_model::network::parse_mac(m).is_none()) {
        return Err(
            ApiError::invalid("a MAC address is six bytes, like 52:54:00:12:34:56").at("spec.mac"),
        );
    }
    let address = spec
        .get("address")
        .and_then(Value::as_str)
        .unwrap_or_default();
    // A change carries what it changes, and an empty address is the ordinary
    // case: the IPAM controller gives one out.
    if address.is_empty() {
        return Ok(());
    }
    let _ = document;
    if address.parse::<std::net::IpAddr>().is_ok() {
        return Ok(());
    }
    Err(ApiError::invalid(format!(
        "`{address}` is a range, not an address. A port holds one address, and the node's \
         firewall jumps into this port's own chains on it — a range would send every guest on \
         the segment into one port's rules, each of which ends in a drop."
    ))
    .at("spec.address"))
}

/// Refuse a balancer address no node could answer on.
fn check_vip(spec: &Value) -> ApiResult<()> {
    use velstra_cloud_model::network::{Cidr, host_address};

    let vip = spec.get("vip").and_then(Value::as_str).unwrap_or_default();
    match host_address(vip).and_then(|address| Cidr::host(address).no_hosts_address()) {
        None => Ok(()),
        Some(what) => Err(ApiError::invalid(format!(
            "{vip} is one of {what}, which no machine can hold as its own: no node could answer \
             on it"
        ))
        .at("spec.vip")),
    }
}

fn check_rules(kind: &str, spec: &Value, document: Document) -> ApiResult<()> {
    if kind == "device-classes" {
        return check_device_class(spec, document);
    }
    if kind == "flavors" {
        return check_flavor(spec, document);
    }
    if kind == "load-balancers" {
        check_listeners(spec)?;
        check_vip(spec)?;
        // A change carrying only one of the two lists cannot be judged from
        // itself; `refuse_draining_that_is_not_a_member` reads the other half
        // off the stored object for that case.
        if document == Document::Whole {
            check_draining(spec)?;
        }
        return Ok(());
    }
    if kind == "images" {
        return check_image(spec, document);
    }
    if kind == "roles" {
        return check_role(spec);
    }
    if kind == "subnets" {
        return check_subnet(spec, document);
    }
    if kind == "ports" {
        return check_port(spec, document);
    }
    if kind == "networks" {
        return check_network(spec, document);
    }
    if kind == "pools" {
        return check_pool_projects(spec);
    }
    if kind != "security-groups" {
        return Ok(());
    }
    let Some(rules) = spec.get("rules").and_then(Value::as_array) else {
        return Ok(());
    };
    for (i, rule) in rules.iter().enumerate() {
        let parsed: velstra_cloud_model::security::SecurityRule =
            serde_json::from_value(rule.clone())
                .map_err(|e| ApiError::invalid(format!("{e}")).at(format!("spec.rules[{i}]")))?;
        validate(&parsed)
            .map_err(|e| ApiError::invalid(e.to_string()).at(format!("spec.rules[{i}]")))?;
        // And whether a datapath could be given it. A rule that is coherent
        // and unprogrammable used to be accepted, stored and shown — and then
        // the whole *port* failed to program and the guest waiting on it never
        // started, with the reason only in an agent's journal on a machine the
        // person who wrote the rule does not have.
        velstra_cloud_model::security::programmable(&parsed).map_err(|e| {
            ApiError::new(Code::FailedPrecondition, e.to_string()).at(format!("spec.rules[{i}]"))
        })?;
    }
    Ok(())
}

fn check_device_class(spec: &Value, document: Document) -> ApiResult<()> {
    let Some(matches) = spec.get("matches") else {
        return if document == Document::Part {
            Ok(())
        } else {
            Err(ApiError::invalid("name at least one PCI vendor:device ID").at("spec.matches"))
        };
    };
    let Some(matches) = matches.as_array() else {
        return Err(ApiError::invalid("PCI IDs must be a list").at("spec.matches"));
    };
    if matches.is_empty() {
        return Err(ApiError::invalid("name at least one PCI vendor:device ID").at("spec.matches"));
    }
    for (index, id) in matches.iter().enumerate() {
        let valid = id.as_str().is_some_and(|id| {
            let bytes = id.as_bytes();
            bytes.len() == 9
                && bytes[4] == b':'
                && bytes[..4].iter().all(u8::is_ascii_hexdigit)
                && bytes[5..].iter().all(u8::is_ascii_hexdigit)
        });
        if !valid {
            return Err(ApiError::invalid(
                "use four hex digits for the vendor and device, such as 10de:2204",
            )
            .at(format!("spec.matches[{index}]")));
        }
    }
    Ok(())
}

fn check_flavor(spec: &Value, document: Document) -> ApiResult<()> {
    for (field, public_field, minimum) in [
        ("vcpus", "vcpus", 1),
        ("memory_mib", "memoryMib", 256),
        ("root_disk_gib", "rootDiskGib", 1),
    ] {
        let value = spec.get(field);
        if value.is_none() && document == Document::Part {
            continue;
        }
        if value
            .and_then(Value::as_u64)
            .is_none_or(|value| value < minimum)
        {
            return Err(ApiError::invalid(format!(
                "a flavor needs at least {minimum} {}",
                match field {
                    "vcpus" => "vCPU",
                    "memory_mib" => "MiB of memory",
                    _ => "GiB of root disk",
                }
            ))
            .at(format!("spec.{public_field}")));
        }
    }
    Ok(())
}

fn check_pool_projects(spec: &Value) -> ApiResult<()> {
    let Some(projects) = spec.get("projects").and_then(Value::as_array) else {
        return Ok(());
    };
    for (index, project) in projects.iter().enumerate() {
        let Some(raw) = project.as_str() else {
            continue;
        };
        if raw == "*" {
            continue;
        }
        let full = if raw.starts_with("projects/") {
            raw.to_string()
        } else {
            format!("projects/{raw}")
        };
        let valid = ResourceName::parse(&full)
            .is_ok_and(|name| name.collection() == "projects" && name.parent().is_none());
        if !valid {
            return Err(ApiError::invalid(format!(
                "`{raw}` is not a project; use a project id, `projects/<id>`, or `*`"
            ))
            .at(format!("spec.projects[{index}]")));
        }
    }
    Ok(())
}

/// Refuse a listener that cannot mean what it says, at the edge and by index.
///
/// The same reasoning as a security-group rule: the alternative is a spec that
/// is accepted, shown back on read, and then quietly refused by the fabric
/// with an error naming a service id nobody typed. The controller checks again
/// for an object written by an older version of this software — belt to this
/// brace.
fn check_draining(spec: &Value) -> ApiResult<()> {
    let list = |key: &str| -> Vec<String> {
        spec.get(key)
            .and_then(Value::as_array)
            .map(|xs| {
                xs.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default()
    };
    let draining = list("draining");
    if draining.is_empty() {
        return Ok(());
    }
    // The model's own words, unadorned: it already names the port and says why
    // the change would do nothing. Anything added here restates it, and the
    // sentence a person reads at the API is the sentence they act on.
    velstra_cloud_model::loadbalancer::validate_draining(&list("members"), &draining)
        .map_err(|why| ApiError::invalid(why.to_string()).at("spec.draining"))
}

fn check_listeners(spec: &Value) -> ApiResult<()> {
    let Some(listeners) = spec.get("listeners").and_then(Value::as_array) else {
        return Ok(());
    };
    let mut parsed = Vec::with_capacity(listeners.len());
    for (i, listener) in listeners.iter().enumerate() {
        let one: velstra_cloud_model::loadbalancer::Listener =
            serde_json::from_value(listener.clone()).map_err(|e| {
                ApiError::invalid(format!("{e}")).at(format!("spec.listeners[{i}]"))
            })?;
        parsed.push(one);
    }
    velstra_cloud_model::loadbalancer::validate_listeners(&parsed).map_err(|why| {
        ApiError::invalid(why.to_string()).at(format!("spec.listeners[{}]", why.at()))
    })
}

/// One piece of advice as JSON.
///
/// A tagged shape — every variant carries `kind` — so a console can branch on
/// what it is rather than sniffing which fields are present. The cost of each
/// recommendation travels with it: a suggestion that names only the benefit
/// arrives wearing the platform's authority.
fn advice_json(a: &velstra_cloud_model::cpu::Advice) -> Value {
    use velstra_cloud_model::cpu::{Advice, CannotMerge};
    match a {
        Advice::AlreadyUniform { nodes, level } => json!({
            "kind": "AlreadyUniform",
            "nodes": nodes,
            "level": level.map(|l| l.as_str()),
        }),
        Advice::BaselineWouldMerge {
            nodes,
            level,
            features_lost,
        } => json!({
            "kind": "BaselineWouldMerge",
            "nodes": nodes,
            "level": level.as_str(),
            // Per node, and only for the nodes that pay. A single number here
            // would be a decision nobody can make.
            "featuresLost": features_lost.iter().map(|(node, lost)| json!({
                "node": node,
                "flags": lost,
            })).collect::<Vec<_>>(),
        }),
        Advice::CannotMerge { nodes, reason } => json!({
            "kind": "CannotMerge",
            "nodes": nodes,
            "reason": match reason {
                CannotMerge::VmmCannotMask { nodes } => json!({
                    "kind": "VmmCannotMask",
                    "nodes": nodes,
                }),
                CannotMerge::WouldDropBelow { level } => json!({
                    "kind": "WouldDropBelow",
                    "level": level.as_str(),
                }),
            },
        }),
        Advice::SplitByArch { groups } => json!({
            "kind": "SplitByArch",
            "groups": groups.iter().map(|(arch, nodes)| json!({
                "arch": arch,
                "nodes": nodes,
            })).collect::<Vec<_>>(),
        }),
        Advice::NodeOutsideTheAggregate {
            node,
            presents,
            aggregate,
            aggregate_nodes,
            missing,
        } => json!({
            "kind": "NodeOutsideTheAggregate",
            "node": node,
            "presents": presents,
            "aggregate": aggregate,
            "aggregateNodes": aggregate_nodes,
            // Empty means it could join and simply has not been told. Non-empty
            // means it never can, and the honest remedy is a second aggregate.
            "missing": missing,
        }),
        Advice::AdoptionPending { guests, target } => json!({
            "kind": "AdoptionPending",
            "guests": guests,
            "target": target.map(|l| l.as_str()),
        }),
    }
}

/// Everything about a source that can be judged before anybody waits on a
/// network. Chief among them: the checksums file is fetched over https, because
/// it is the one value the whole arrangement trusts.
fn refuse_an_unusable_image_source(spec: &Value) -> ApiResult<()> {
    let parsed: velstra_cloud_model::images::ImageSourceSpec =
        serde_json::from_value(spec.clone()).map_err(|e| ApiError::invalid(e.to_string()))?;
    velstra_cloud_model::images::refuse_an_unusable_source(&parsed).map_err(|e| {
        use velstra_cloud_model::images::Unusable;
        let field = match e {
            Unusable::ChecksumsNotHttps => "spec.checksums",
            Unusable::NoFamily => "spec.family",
            Unusable::NoUrl | Unusable::NoFilename => "spec.url",
            Unusable::NoFormat => "spec.format",
        };
        ApiError::invalid(e.to_string()).at(field)
    })
}

/// The two artefacts are formatting, and formatting is where a file nobody can
/// use comes from.
#[cfg(test)]
mod join_artifacts {
    use super::*;

    const TOKEN: &str = "velstra1.eyJ2IjoxfQ";

    /// The installer reads past comments, so the file says which machine it is
    /// for — it will be found by somebody who did not write it, possibly on a
    /// stick with three others.
    #[test]
    fn the_file_says_which_machine_it_is_for() {
        let text = join_file("peter", "cell-1", TOKEN);
        assert!(text.contains("node peter"), "{text}");
        assert!(text.contains("cell cell-1"), "{text}");
        assert!(text.contains(TOKEN), "{text}");
        // And that it is one, because a kilobyte of base64 on a stick in a
        // drawer is otherwise indistinguishable from junk.
        assert!(text.to_lowercase().contains("credential"), "{text}");
        // On a line of its own: the installer tries each line before it tries
        // the whole tail, and a token sharing a line with a comment marker
        // would only ever be found by the slow path.
        assert!(
            text.lines().any(|l| l.trim() == TOKEN),
            "the token shares its line: {text}"
        );
    }

    /// cloud-init never sees the token on a command line: an argument is in
    /// `ps` for every user on the machine, and this one registers a node.
    #[test]
    fn cloud_init_writes_a_file_and_never_an_argument() {
        let text = cloud_config("peter", TOKEN);
        assert!(text.starts_with("#cloud-config\n"), "{text}");
        assert!(text.contains("write_files:"), "{text}");
        assert!(text.contains("--join-file"), "{text}");
        assert!(
            !text.contains(&format!("--join, {TOKEN}")),
            "the token reached a command line: {text}"
        );
        // 0600 and root, and gone afterwards: the file exists for the length
        // of one boot, and in between it is a credential.
        assert!(text.contains("'0600'"), "{text}");
        assert!(text.contains("owner: root:root"), "{text}");
        assert!(text.contains("shred"), "{text}");
    }

    /// Byte for byte, because cloud-init failing to parse this is a machine
    /// that boots, does nothing, and says so only in its own log — and because
    /// this exact text was checked through a YAML parser once, which is a thing
    /// a test cannot do without taking a dependency for it. Pinning the output
    /// is how that one check keeps counting.
    #[test]
    fn the_cloud_config_is_the_yaml_that_was_checked() {
        let want = concat!(
            "#cloud-config\n",
            "# Velstra Cloud: make this machine node peter.\n",
            "#\n",
            "# The package is not installed from here: which repository a fleet\n",
            "# takes it from is the fleet's decision, and a cloud-config that\n",
            "# pulled a binary from an address this platform chose would be one\n",
            "# nobody could audit. Install velstra-cloud first, by whatever means\n",
            "# you install packages, then this seeds it.\n",
            "write_files:\n",
            "  - path: /etc/velstra/join\n",
            "    permissions: '0600'\n",
            "    owner: root:root\n",
            "    content: |\n",
            "      velstra1.eyJ2IjoxfQ\n",
            "runcmd:\n",
            "  - [ velstra-cloud-node, setup, --join-file, /etc/velstra/join ]\n",
            "  - [ shred, -u, /etc/velstra/join ]\n",
        );
        assert_eq!(cloud_config("peter", TOKEN), want);
    }
}
