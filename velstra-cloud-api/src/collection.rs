//! Ten resource types, one set of handlers.
//!
//! The handlers above this file do not know what an instance is. They know that
//! a collection can be read, listed, created into, patched, deleted from and
//! watched — and that every object in it is `meta`/`spec`/`status`. That is why
//! there is one implementation of "generation moves iff spec changed" rather
//! than ten, and why adding a resource type is a line in a registry rather than
//! a new REST handler that will drift from its siblings.
//!
//! Erasure is at the JSON boundary and nowhere else: a document is deserialised
//! into the real typed resource before anything is decided about it, so the
//! comparison that drives `generation` is the model's `PartialEq` and not a
//! guess about how two JSON objects relate.

use std::{marker::PhantomData, sync::Arc};

use async_trait::async_trait;
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use velstra_cloud_model::{
    access::Writer,
    meta::{Revision, Timestamp},
    reconcile::may_delete,
    resources::{Assigned, Observed, Resource},
    unread::Unread,
};
use velstra_cloud_store::{Entry, Event, Store, TypedStore};

use crate::{
    error::{ApiError, ApiResult, Code},
    shape,
};

/// Refuse a change to a label that says who may run a guest or open a volume.
///
/// One sent back exactly as it is stored is no change: a client that reads an
/// object, alters something else and writes all of it back must go on working.
pub(crate) fn refuse_labels_of_the_cell(
    stored: &std::collections::BTreeMap<String, String>,
    sent: &Value,
) -> ApiResult<()> {
    let Some(sent) = sent.as_object() else {
        return Ok(());
    };
    for (label, value) in sent {
        if velstra_cloud_model::handover::is_written_by_the_cell(label)
            && value.as_str() != stored.get(label).map(String::as_str)
        {
            return Err(written_by_the_cell(label));
        }
    }
    Ok(())
}

pub(crate) fn written_by_the_cell(label: &str) -> ApiError {
    let what = match label == velstra_cloud_model::resources::HELD_BY {
        true => "which attachment has the volume",
        false => "which node may run a guest",
    };
    ApiError::invalid(format!(
        "{label} is written by the cell alone: it says {what}"
    ))
    .at("meta.labels")
}

/// The identity every write from this API is made under.
///
/// The API is a controller: it writes `spec` and metadata on an operator's
/// behalf, and it may not write `status` — the store refuses it, and this is
/// the name that appears in the refusal.
pub const API_WRITER: &str = "api";

/// How many times a write that said "last writer wins" will re-read and try
/// again before giving up. Small on purpose: this is for the ordinary case of
/// two writers meeting, not for an object somebody is hammering.
const ATTEMPTS: usize = 4;

/// What a client asked to change. Only the two halves it owns.
#[derive(Clone, Debug, Default)]
pub struct Patch {
    pub spec: Option<Value>,
    pub labels: Option<Value>,
    /// The platform's own stamp on the status, written in the same revision
    /// as the change it accompanies — who approved a machine, beside the
    /// flag that approves it. Never from a client: the API refuses a body
    /// that carries a status before a `Patch` is ever built. And never on
    /// its own: a stamp with nothing to accompany is a status write, which
    /// has its own door.
    pub status: Option<Value>,
}

impl Patch {
    pub fn is_empty(&self) -> bool {
        self.spec.is_none() && self.labels.is_none()
    }
}

/// The outcome of a delete: the object as it now stands, and whether it is
/// really gone.
pub struct Deleted {
    pub resource: Value,
    pub gone: bool,
    /// The operation minted for the removal, when one was.
    ///
    /// Set a layer up, by [`crate::core::Api::delete`] — this type is the
    /// collection's answer, and the collection does not know about operations.
    /// `None` for a delete that finished on the spot, because there is nothing
    /// left to follow.
    pub operation: Option<String>,
}

/// One page of a collection, as documents.
#[derive(Debug, Default)]
pub struct DocumentPage {
    pub documents: Vec<Value>,
    /// What the store holds in this stretch and could not be read.
    pub unreadable: Vec<Unread>,
    /// The last name of the page, readable or not: where the next one starts.
    pub last: Option<String>,
    /// Whether anything follows.
    pub more: bool,
}

/// One collection, with its types erased. Every document in and out is
/// model-shaped JSON — the wire spelling is applied a layer up.
#[async_trait]
pub trait Collection: Send + Sync {
    /// Which collection this is, for the read paths that decorate a document
    /// with something computed rather than stored.
    fn kind(&self) -> &'static str;

    async fn get(&self, name: &str) -> ApiResult<Option<Value>>;
    async fn list(&self) -> ApiResult<Vec<Value>>;
    async fn list_strict(&self) -> ApiResult<Vec<Value>>;

    /// The whole collection as one page: [`Self::list`], with the names of what
    /// it had to leave out.
    async fn list_accounted(&self) -> ApiResult<DocumentPage>;

    /// One page of the collection, resuming strictly after the object named
    /// `after`, what could not be read in it, and whether anything follows.
    ///
    /// Separate from `list` rather than a parameter on it because the callers
    /// differ in kind: a controller reconciling a collection wants all of it and
    /// would only re-implement this loop, while an API answering a person wants
    /// a bounded read. Both are legitimate; conflating them is what produced an
    /// API whose cost grew with the cell.
    async fn list_page(&self, after: Option<&str>, limit: usize) -> ApiResult<DocumentPage>;

    /// This collection's spec with every field at its default.
    ///
    /// A create merges the client's `spec` onto this rather than deserialising
    /// what arrived: a client that sends three of an instance's ten fields
    /// means "the rest as they come", and the alternative is an API where
    /// creating a machine requires spelling out every field the model has ever
    /// grown.
    fn empty_spec(&self) -> Value;

    /// Every field a spec of this kind has, also those that are left out while
    /// they are empty.
    fn spec_fields(&self) -> &'static [&'static str];

    /// Check that a complete spec really is one, naming the field if it is not.
    ///
    /// Separate from `create` because everything a create does before writing —
    /// counting quota, above all — has to read the spec as its real type, and
    /// whichever of those touches it first would otherwise be the one to report
    /// the failure, in its own words and without the field.
    fn check_spec(&self, spec: &Value) -> ApiResult<()> {
        self.settled(spec).map(|_| ())
    }

    /// A complete spec as it would be stored, with everything it leaves out.
    fn settled(&self, spec: &Value) -> ApiResult<Value>;

    /// Refuse a field this platform has never heard of.
    ///
    /// Serde ignores what it does not recognise, which is the right default for
    /// **reading stored objects** — a field removed from the code must not make
    /// yesterday's data unreadable — and precisely the wrong answer at the
    /// door. An operator who sets `memoryOvercommit: 2`, is answered `200`, and
    /// goes home believing memory is overcommitted has been told something
    /// untrue by a success.
    ///
    /// So the strictness lives here, at the boundary, and not on the types.
    fn check_known(&self, sent: &Value) -> ApiResult<()>;

    /// Refuse what has another shape than this collection's spec writes there:
    /// a list where the type has fields, an object where it has a word.
    ///
    /// `before` is the spec `sent` is laid over, and what is judged is what that
    /// makes. Asked before any rule about a field, because a rule finds a field
    /// by its name.
    fn check_shape(&self, before: &Value, sent: &Value) -> ApiResult<()>;

    /// Create from a complete `meta` and a complete `spec`.
    async fn create(&self, meta: Value, spec: Value) -> ApiResult<Value>;
    async fn create_admitted(
        &self,
        meta: Value,
        spec: Value,
        admission: velstra_cloud_store::Admission,
    ) -> ApiResult<Value>;
    async fn patch_admitted(
        &self,
        name: &str,
        patch: &Patch,
        expect: Option<Revision>,
        admission: velstra_cloud_store::Admission,
    ) -> ApiResult<Value>;

    async fn patch(&self, name: &str, patch: &Patch, expect: Option<Revision>) -> ApiResult<Value>;
    async fn delete(&self, name: &str, expect: Option<Revision>) -> ApiResult<Deleted>;

    /// Go on with a delete without whoever holds the object by this finalizer.
    async fn delete_without(
        &self,
        name: &str,
        finalizer: &str,
        expect: Revision,
    ) -> ApiResult<Deleted>;

    /// Write only the `status` of an object, as `writer` — the one write a node
    /// agent makes, and the seam that makes `--api` mode a real trust boundary.
    ///
    /// The stored `spec` and `meta` are kept verbatim: an agent that sent a
    /// different spec through this path changes nothing, because this reads the
    /// stored object and overlays only the incoming status onto it. The write
    /// then goes through the same `store.update` every writer uses, so
    /// [`velstra_cloud_model::access::judge`] does the enforcing — a node may
    /// write status only of an object it owns or was assigned, and touching spec
    /// or another node's object is refused there, in one place, rather than
    /// re-checked here.
    async fn report_status(
        &self,
        name: &str,
        status: &Value,
        expect: Option<Revision>,
        writer: &Writer,
    ) -> ApiResult<Value>;

    fn watch(&self, from: Option<Revision>) -> tokio::sync::mpsc::Receiver<Event>;

    /// Decode what a watch handed over. Bytes rather than a document because a
    /// store event carries the stored form, and this is the only place that
    /// knows which type it is.
    ///
    /// Checked exactly as a read is — the same refusal of an object that says
    /// it lives in another cell, the same revision stamped on it — because an
    /// event is a read that arrives on its own.
    fn decode(&self, bytes: &[u8], revision: Revision) -> ApiResult<Value>;

    /// The stored entries, undecoded, and the revision they were read at: for
    /// a cache that decodes them as it decodes events, and has to start its
    /// watch exactly where this read ended. See
    /// [`velstra_cloud_store::Store::list_at`].
    async fn entries_at(&self) -> ApiResult<(Vec<Entry>, Revision)>;

    /// Current store revision, for a list that will be watched from.
    async fn revision(&self) -> ApiResult<Revision>;
}

pub struct TypedCollection<S, T> {
    store: TypedStore<S, T>,
    kind: &'static str,
    _marker: PhantomData<(S, T)>,
}

impl<S, T> TypedCollection<S, T>
where
    S: Serialize + DeserializeOwned + Default + PartialEq + Assigned + Send + Sync + 'static,
    T: Serialize + DeserializeOwned + Default + PartialEq + Observed + Send + Sync + 'static,
{
    pub fn new(store: Arc<dyn Store>, cell: &str, kind: &'static str) -> Self {
        Self {
            store: TypedStore::new(store, cell, kind),
            kind,
            _marker: PhantomData,
        }
    }

    fn documents(resources: &[Resource<S, T>]) -> ApiResult<Vec<Value>> {
        resources.iter().map(Self::document).collect()
    }

    fn document(resource: &Resource<S, T>) -> ApiResult<Value> {
        serde_json::to_value(resource)
            .map_err(|e| ApiError::internal(format!("a stored object could not be rendered: {e}")))
    }

    async fn read(&self, name: &str) -> ApiResult<Resource<S, T>> {
        self.store
            .get(name)
            .await?
            .ok_or_else(|| ApiError::not_found(name))
    }

    /// One attempt at a change: read, merge, and compare-and-swap.
    async fn patch_once(
        &self,
        name: &str,
        patch: &Patch,
        expect: Option<Revision>,
    ) -> ApiResult<Value> {
        let stored = self.read(name).await?;
        if let Some(expected) = expect {
            // Checked here rather than left to the store, because the store
            // would compare the revision of whatever this handler assembled —
            // which is by construction the current one. The client's belief is
            // the only one worth testing.
            if expected != stored.meta.revision {
                return Err(ApiError::conflict(stored.meta.revision));
            }
        }

        let mut document = Self::document(&stored)?;
        // What was there before the merge: it deserialised once, so it is the
        // known-good copy a failure is measured against.
        let before = document["spec"].clone();
        if let Some(spec) = &patch.spec {
            // Again, of the document this is laid over: the object may be a
            // later one than whoever asked first has seen, or was not there yet.
            self.check_shape(&before, spec)?;
            merge(
                document
                    .get_mut("spec")
                    .expect("a resource always has a spec"),
                spec,
            );
        }
        if let Some(labels) = &patch.labels {
            refuse_labels_of_the_cell(&stored.meta.labels, labels)?;
            let meta = document
                .get_mut("meta")
                .expect("a resource always has meta");
            merge(
                meta.get_mut("labels").expect("meta always has labels"),
                labels,
            );
        }

        if let Some(status) = &patch.status {
            merge(
                document
                    .get_mut("status")
                    .expect("a resource always has a status"),
                status,
            );
        }

        if self.kind == "rollouts" && document["spec"]["release"] != before["release"] {
            return Err(ApiError::invalid(
                "a rollout's release is immutable; create a new rollout for another target",
            )
            .at("spec.release"));
        }
        if self.kind == "attachments" {
            for field in ["volume", "instance"] {
                if document["spec"][field] != before[field] {
                    return Err(ApiError::invalid(
                        "detach the existing attachment before creating another holder",
                    )
                    .at(format!("spec.{field}")));
                }
            }
        }
        if self.kind == "nodes"
            && patch.spec.as_ref().is_some_and(|s| {
                s.get("schedulable").is_some()
                    || s.get("evacuate").is_some()
                    || s.get("wanted").is_some()
            })
        {
            if let Some(labels) = document["meta"]["labels"].as_object_mut() {
                labels.remove("velstra.io/rollout-owner");
            }
        }
        let merged = document["spec"].clone();
        let mut next: Resource<S, T> =
            serde_json::from_value(document).map_err(|e| blame::<S>(&merged, &before, e))?;
        next.meta.revision = stored.meta.revision;

        let spec_changed = next.spec != stored.spec;
        if self.kind == "migrations" && spec_changed {
            // Two nodes act on it, and each acts on what the other reports about
            // it. Changed in between, the report is about something else.
            return Err(ApiError::new(
                Code::FailedPrecondition,
                "a migration cannot be changed once it is asked for; delete it and create a new one",
            )
            .at("spec"));
        }
        let labels_changed = next.meta.labels != stored.meta.labels;
        let stamped = next.status != stored.status;
        if !spec_changed && !labels_changed && !stamped {
            // An identical PATCH is a success with nothing behind it. Writing
            // anyway would move the revision and wake every watcher in the cell
            // for a change nobody made.
            return Self::document(&stored);
        }
        if spec_changed {
            next.meta.generation += 1;
        }

        let revision = self
            .store
            .update(&next, &Writer::controller(API_WRITER))
            .await?;
        next.meta.revision = revision;
        Self::document(&next)
    }

    async fn delete_once(&self, name: &str, expect: Option<Revision>) -> ApiResult<Deleted> {
        let mut resource = match self.read(name).await {
            Ok(resource) => resource,
            // An object this build cannot deserialise cannot be read — and the
            // ordinary delete reads first, for the revision and the finalizers.
            // So it could not be taken away either, and it took its whole
            // collection down with it: every list of that kind answered 500,
            // for every caller, until somebody reached past the API into the
            // store. A cell that can be put into a corner it cannot be got out
            // of is the wrong shape.
            //
            // Only for that one failure, and only when the caller named no
            // revision: a delete of last resort respects no finalizer, because
            // it cannot see one.
            Err(e) if e.code == Code::Internal && expect.is_none() => {
                tracing::warn!(
                    %name,
                    error = %e,
                    "deleting an object this build cannot read; no finalizer can be honoured"
                );
                self.store.delete_unreadable(name).await.map_err(|e| {
                    ApiError::internal(format!("{name} could not be taken away either: {e}"))
                })?;
                return Ok(Deleted {
                    operation: None,
                    resource: serde_json::json!({ "meta": { "name": name } }),
                    gone: true,
                });
            }
            Err(e) => return Err(e),
        };
        if let Some(expected) = expect {
            if expected != resource.meta.revision {
                return Err(ApiError::conflict(resource.meta.revision));
            }
        }

        // Asking twice is asking once: the stamp goes on only if it is not
        // already there, so a retried delete does not move the timestamp an
        // operator is reading as "since when has this been going".
        if !resource.meta.is_deleting() {
            resource.meta.deleted_at = Some(Timestamp::now());
            let revision = self
                .store
                .update(&resource, &Writer::controller(API_WRITER))
                .await?;
            resource.meta.revision = revision;
        }

        // Nothing holds it: there is no second phase to wait for, and leaving
        // the object behind for a controller to reap would mean a delete that
        // never completes in a cell whose controllers are down.
        let gone = may_delete(&resource.meta);
        if gone {
            self.store
                .delete(
                    name,
                    resource.meta.revision,
                    &velstra_cloud_model::access::Writer::controller("collection"),
                )
                .await?;
        }
        Ok(Deleted {
            operation: None,
            resource: Self::document(&resource)?,
            gone,
        })
    }
}

#[async_trait]
impl<S, T> Collection for TypedCollection<S, T>
where
    S: Serialize + DeserializeOwned + Default + PartialEq + Assigned + Send + Sync + 'static,
    T: Serialize + DeserializeOwned + Default + PartialEq + Observed + Send + Sync + 'static,
{
    fn kind(&self) -> &'static str {
        self.kind
    }

    async fn get(&self, name: &str) -> ApiResult<Option<Value>> {
        match self.store.get(name).await? {
            Some(r) => Ok(Some(Self::document(&r)?)),
            None => Ok(None),
        }
    }

    async fn list(&self) -> ApiResult<Vec<Value>> {
        self.store
            .list()
            .await?
            .iter()
            .map(Self::document)
            .collect()
    }

    async fn list_strict(&self) -> ApiResult<Vec<Value>> {
        self.store
            .list_strict()
            .await?
            .iter()
            .map(Self::document)
            .collect()
    }

    async fn list_accounted(&self) -> ApiResult<DocumentPage> {
        let found = self.store.list_accounted().await?;
        Ok(DocumentPage {
            documents: Self::documents(&found.objects)?,
            unreadable: found.unreadable,
            last: None,
            more: false,
        })
    }

    async fn list_page(&self, after: Option<&str>, limit: usize) -> ApiResult<DocumentPage> {
        let page = self.store.list_page(after, limit).await?;
        Ok(DocumentPage {
            documents: Self::documents(&page.found.objects)?,
            unreadable: page.found.unreadable,
            last: page.last,
            more: page.more,
        })
    }

    fn empty_spec(&self) -> Value {
        serde_json::to_value(S::default()).expect("a spec always serialises")
    }

    fn spec_fields(&self) -> &'static [&'static str] {
        crate::field_names::of::<S>()
    }

    fn settled(&self, spec: &Value) -> ApiResult<Value> {
        match serde_json::from_value::<S>(spec.clone()) {
            Ok(spec) => Ok(serde_json::to_value(spec).expect("a spec always serialises")),
            Err(e) => Err(blame::<S>(spec, &self.empty_spec(), e)),
        }
    }

    fn check_known(&self, sent: &Value) -> ApiResult<()> {
        let Some(fields) = sent.as_object() else {
            return Ok(());
        };
        // What the type knows, in both directions: the fields a default value
        // renders, plus the fields that survive a round trip of what was sent.
        // The second half matters because a field marked "skip when empty" is
        // absent from the first — and a patch that sets exactly such a field
        // would otherwise be refused for naming a field it does have.
        let mut merged = self.empty_spec();
        overlay(&mut merged, sent);
        // A merged spec that will not parse is not the same thing as a spec
        // naming a field nobody has. It is far more often a **value** somebody
        // spelled wrong — and reported as an unknown field it sends them looking
        // in the wrong place entirely.
        //
        // Live: `{"cpuBaseline": "V1"}` answered "there is no field called
        // cpu_baseline on a nodes". The field exists; `V1` is not how the level
        // is spelled (`x86-64-v1` is). Somebody reading that goes looking for a
        // field, finds it in the model, and concludes the API is broken.
        let parsed = serde_json::from_value::<S>(merged);
        if parsed.is_err() {
            // Which field it was. Serde's message for a bad enum value names the
            // value and its alternatives, not the field it sat in — so the field
            // is found by putting each one on a default spec alone and seeing
            // which will not go.
            //
            // On the error path only, and at most once per field somebody sent.
            for (key, value) in fields {
                if is_nothing(value) {
                    continue;
                }
                let mut alone = self.empty_spec();
                overlay(&mut alone, &json!({ key: value }));
                if let Err(why) = serde_json::from_value::<S>(alone) {
                    return Err(ApiError::invalid(format!(
                        "spec.{key} does not take that value: {why}"
                    ))
                    .at(format!("spec.{key}")));
                }
            }
        }
        let echoed = parsed
            .ok()
            .and_then(|s| serde_json::to_value(s).ok())
            .unwrap_or_else(|| json!({}));
        let known = |key: &str| echoed.get(key).is_some() || self.empty_spec().get(key).is_some();

        for (key, value) in fields {
            if known(key) {
                // Known at the top — but a known field can be an object or a
                // list of them, and until this descended, everything inside one
                // was accepted and dropped. `{"limits":{"readMbps":200}}` on a
                // volume answered 200 and kept the pool's ceiling, because
                // `limits` is a field this type has and `read_mbps` is not a
                // field of `Limits`.
                if let Some(path) = unknown_within(value, echoed.get(key)) {
                    return Err(refuse_unknown(self.kind(), &format!("{key}.{path}")));
                }
                continue;
            }
            // An unknown field carrying nothing is somebody echoing back an
            // object, or clearing something: no intention was lost, so there is
            // nothing to tell them about. What is refused is a field somebody
            // *set*, because that is the one where saying `200` would be
            // agreeing to something that will not happen.
            if is_nothing(value) {
                continue;
            }
            return Err(refuse_unknown(self.kind(), key));
        }
        Ok(())
    }

    fn check_shape(&self, before: &Value, sent: &Value) -> ApiResult<()> {
        shape::an_object(Some(sent), "spec")?;
        let mut whole = before.clone();
        merge(&mut whole, sent);
        let written = match serde_json::from_value::<S>(whole.clone()) {
            Ok(spec) => serde_json::to_value(spec)
                .map_err(|e| ApiError::internal(format!("a spec could not be rendered: {e}")))?,
            Err(e) => {
                // A field nobody has, or a value the field does not take.
                self.check_known(sent)?;
                return Err(blame::<S>(&whole, before, e));
            }
        };
        match shape::misshapen(sent, &written) {
            Some(wrong) => Err(wrong.refused("spec")),
            None => Ok(()),
        }
    }

    async fn create_admitted(
        &self,
        meta: Value,
        spec: Value,
        admission: velstra_cloud_store::Admission,
    ) -> ApiResult<Value> {
        let guarded = Self {
            kind: self.kind,
            store: self.store.clone().with_admission(Some(admission)),
            _marker: PhantomData,
        };
        guarded.create(meta, spec).await
    }

    async fn patch_admitted(
        &self,
        name: &str,
        patch: &Patch,
        expect: Option<Revision>,
        admission: velstra_cloud_store::Admission,
    ) -> ApiResult<Value> {
        let guarded = Self {
            kind: self.kind,
            store: self.store.clone().with_admission(Some(admission)),
            _marker: PhantomData,
        };
        guarded.patch(name, patch, expect).await
    }

    async fn create(&self, meta: Value, spec: Value) -> ApiResult<Value> {
        let document = json!({ "meta": meta, "spec": spec, "status": T::default() });
        let mut resource: Resource<S, T> = serde_json::from_value(document)
            .map_err(|e| blame::<S>(&spec, &self.empty_spec(), e))?;
        let revision = self
            .store
            .create(
                &resource,
                &velstra_cloud_model::access::Writer::controller("collection"),
            )
            .await?;
        resource.meta.revision = revision;
        Self::document(&resource)
    }

    async fn patch(&self, name: &str, patch: &Patch, expect: Option<Revision>) -> ApiResult<Value> {
        let mut last = None;
        for _ in 0..ATTEMPTS {
            match self.patch_once(name, patch, expect).await {
                Err(e) if retryable(&e, expect) => last = Some(e),
                answer => return answer,
            }
        }
        Err(last.expect("a loop that fell through has an error"))
    }

    async fn delete(&self, name: &str, expect: Option<Revision>) -> ApiResult<Deleted> {
        let mut last = None;
        for _ in 0..ATTEMPTS {
            match self.delete_once(name, expect).await {
                Err(e) if retryable(&e, expect) => last = Some(e),
                answer => return answer,
            }
        }
        Err(last.expect("a loop that fell through has an error"))
    }

    async fn delete_without(
        &self,
        name: &str,
        finalizer: &str,
        expect: Revision,
    ) -> ApiResult<Deleted> {
        let mut resource = self.read(name).await?;
        if resource.meta.revision != expect {
            return Err(ApiError::conflict(resource.meta.revision));
        }
        resource.meta.remove_finalizer(finalizer);
        let by = Writer::controller(API_WRITER);
        let revision = self.store.update(&resource, &by).await?;
        resource.meta.revision = revision;
        match self.delete_once(name, Some(revision)).await {
            // Its controller has seen that nothing holds it any more, and was faster.
            Err(e) if e.code == Code::NotFound => Ok(Deleted {
                operation: None,
                resource: Self::document(&resource)?,
                gone: true,
            }),
            deleted => deleted,
        }
    }

    async fn report_status(
        &self,
        name: &str,
        status: &Value,
        expect: Option<Revision>,
        writer: &Writer,
    ) -> ApiResult<Value> {
        let stored = self.read(name).await?;
        if let Some(expected) = expect {
            // The agent's own compare-and-swap: it read the object, acted, and is
            // writing the status it observed against the revision it read. A
            // mismatch means the object moved under it, and the next pass redoes
            // the work against the new one — exactly as a direct-store report does.
            if expected != stored.meta.revision {
                return Err(ApiError::conflict(stored.meta.revision));
            }
        }
        // Overlay only the status onto the stored object. The spec and metadata
        // are kept as stored, so an agent cannot change them here whatever it
        // sends — and `judge` refuses the write outright if the overlaid status
        // is not this agent's to write.
        let mut document = Self::document(&stored)?;
        document["status"] = status.clone();
        let mut next: Resource<S, T> = serde_json::from_value(document).map_err(|e| {
            ApiError::invalid(format!("that is not a valid status: {e}")).at("status")
        })?;
        next.meta.revision = stored.meta.revision;
        if next.status == stored.status {
            // An unchanged report writes nothing, the same quiet a converged
            // agent has against the store directly.
            return Self::document(&stored);
        }
        // **A field this API does not have is dropped, and said so.**
        //
        // Not refused. The agent and the API ship as one package, but a rolling
        // upgrade runs them a version apart for a while, and a newer agent
        // reporting a field an older API has not learned yet must not have its
        // whole report thrown away — that stops a node converging over a
        // cosmetic mismatch.
        //
        // Silence was the wrong other half, though. Serde drops what it does
        // not know, so a misspelled `adress` left the object claiming no
        // address at all, with nothing anywhere saying why. Round-tripped once
        // per *changed* report — a converged agent returns above and pays
        // nothing — and only a field that carried a real value is named: a
        // known field that is empty is skipped on the way out by design.
        if let (Some(sent), Ok(Value::Object(kept))) =
            (status.as_object(), serde_json::to_value(&next.status))
        {
            let dropped: Vec<&str> = sent
                .iter()
                .filter(|(k, v)| !is_nothing(v) && !kept.contains_key(*k))
                .map(|(k, _)| k.as_str())
                .collect();
            if !dropped.is_empty() {
                tracing::warn!(
                    object = name,
                    fields = dropped.join(", "),
                    "status fields this version does not have were dropped; the agent reporting \
                     them is newer than this API, or the name is misspelled"
                );
            }
        }
        let revision = self.store.update(&next, writer).await?;
        next.meta.revision = revision;
        Self::document(&next)
    }

    fn watch(&self, from: Option<Revision>) -> tokio::sync::mpsc::Receiver<Event> {
        self.store.watch(from)
    }

    fn decode(&self, bytes: &[u8], revision: Revision) -> ApiResult<Value> {
        let resource = self.store.decode(bytes, revision)?;
        Self::document(&resource)
    }

    async fn entries_at(&self) -> ApiResult<(Vec<Entry>, Revision)> {
        Ok(self.store.entries_at().await?)
    }

    async fn revision(&self) -> ApiResult<Revision> {
        Ok(self.store.revision().await?)
    }
}

/// Name the field that broke a spec.
///
/// `serde_json` says what went wrong — "invalid type: string, expected u32" —
/// but not where, and "somewhere in your body" is a refusal an operator cannot
/// act on: it lands in a banner instead of on the control that caused it. So
/// each key the caller touched is put back to a value that is known to
/// deserialise, in turn, and the one that fixes it is the one to blame.
///
/// Only on the error path, and only until it finds the culprit. If two fields
/// are wrong at once no single swap fixes it, and the caller gets the plain
/// message — which is exactly what it would have got anyway.
/// Copy `patch` onto `into`, one level at a time, keeping keys neither knows.
///
/// Unknown keys are kept deliberately: they are the whole point of the caller.
pub(crate) fn overlay(into: &mut Value, patch: &Value) {
    let (Some(into), Some(patch)) = (into.as_object_mut(), patch.as_object()) else {
        *into = patch.clone();
        return;
    };
    for (key, value) in patch {
        match into.get_mut(key) {
            Some(existing) if existing.is_object() && value.is_object() => overlay(existing, value),
            _ => {
                into.insert(key.clone(), value.clone());
            }
        }
    }
}

/// The refusal, in one place, so the sentence a nested field gets is the
/// sentence a top-level one gets.
fn refuse_unknown(kind: &str, path: &str) -> ApiError {
    // The wire's own spelling in the sentence, not the model's. `error.field`
    // is camel-cased at the one door every REST error leaves by, and the
    // *message* was not — so a client who sent `memoryOvercommit` was told
    // "there is no field called memory_overcommit", a name they had not typed
    // and could not find in their own request. The two halves of one refusal
    // disagreed about what the field was called.
    let spelled = path
        .split('.')
        .map(velstra_cloud_wire::to_camel)
        .collect::<Vec<_>>()
        .join(".");
    ApiError::invalid(format!(
        "there is no field called {spelled} on a {kind}; nothing would have been done with it"
    ))
    .at(format!("spec.{path}"))
}

/// The path of the first field inside `sent` that did not survive the round
/// trip — or `None` when everything inside it did.
///
/// **The echo is the authority, not a schema.** `echoed` is what the type
/// produced after parsing what was sent, so a key serde dropped is exactly a
/// key the type does not have, at any depth. That is the same test the
/// top-level loop makes; this walks it down through objects and through the
/// elements of lists.
///
/// It fails *open* wherever the two shapes cannot be compared — a field whose
/// serialised form is not its written form, a list the type reordered or
/// collapsed. A guard that guessed there would refuse fields that do exist,
/// which is worse than the gap it closes: a legitimate request answered with a
/// sentence saying the field is imaginary.
fn unknown_within(sent: &Value, echoed: Option<&Value>) -> Option<String> {
    let (Some(sent), Some(echoed)) = (sent.as_object(), echoed?.as_object()) else {
        // Not two objects. If both are arrays, compare element by element; the
        // round trip preserves order and length for a list of records, and
        // anything else is a shape this cannot judge.
        return match (sent.as_array(), echoed?.as_array()) {
            (Some(sent), Some(echoed)) if sent.len() == echoed.len() => sent
                .iter()
                .zip(echoed)
                .enumerate()
                .find_map(|(i, (s, e))| unknown_within(s, Some(e)).map(|p| format!("{i}.{p}"))),
            _ => None,
        };
    };
    for (key, value) in sent {
        match echoed.get(key) {
            Some(echo) => {
                if let Some(deeper) = unknown_within(value, Some(echo)) {
                    return Some(format!("{key}.{deeper}"));
                }
            }
            // Sent and gone. Nothing carrying nothing is somebody echoing an
            // object back, exactly as at the top level.
            None if !is_nothing(value) => return Some(key.clone()),
            None => {}
        }
    }
    None
}

/// Whether a value carries no intention: absent, empty, or zero.
pub(crate) fn is_nothing(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::String(s) => s.is_empty(),
        Value::Array(a) => a.is_empty(),
        Value::Object(o) => o.is_empty(),
        // **`false` is an answer.** It used to count as nothing, alongside the
        // empty string and the zero — and for a *number* or a *string* that
        // reading is right, because a client echoing an object back carries
        // zeroes and blanks it never chose. A boolean is different: there are
        // two values and somebody picked one. So `{"someBogusFlag": false}`
        // was accepted in silence, which is the exact case this guard exists
        // for: a switch that was turned off, on a field nobody has.
        Value::Bool(_) => false,
        Value::Number(n) => n.as_f64() == Some(0.0),
    }
}

fn blame<S: DeserializeOwned>(
    spec: &Value,
    known_good: &Value,
    error: serde_json::Error,
) -> ApiError {
    let plain = ApiError::from(error);
    let (Some(sent), Some(good)) = (spec.as_object(), known_good.as_object()) else {
        return plain;
    };
    for key in sent.keys() {
        let Some(fallback) = good.get(key) else {
            continue;
        };
        let mut probe = spec.clone();
        probe[key] = fallback.clone();
        if serde_json::from_value::<S>(probe).is_ok() {
            return plain.at(format!("spec.{}", crate::json::to_camel(key)));
        }
    }
    plain
}

/// Whether losing a compare-and-swap is this caller's problem.
///
/// A client that sent an `If-Match` asked to be told, and the conflict is the
/// answer. A client that did not asked for last-writer-wins — and it would be a
/// poor sort of last-writer-wins that failed because somebody else wrote in
/// between this handler's read and its write.
fn retryable(error: &ApiError, expect: Option<Revision>) -> bool {
    // Against the same watermark the same write is refused again.
    expect.is_none() && error.code == Code::Aborted && !error.outpaced
}

/// RFC 7386 merge, restricted to what a spec can be.
///
/// `null` removes a key rather than setting it to null, so a client can clear
/// an optional field — `"userData": null` — without a second verb for it. Only
/// objects merge; an array is replaced whole, because a list of ports has an
/// order and merging positionally would silently reorder somebody's NICs.
pub(crate) fn merge(target: &mut Value, patch: &Value) {
    match (target, patch) {
        (Value::Object(target), Value::Object(patch)) => {
            for (key, value) in patch {
                if value.is_null() {
                    target.remove(key);
                    continue;
                }
                match target.get_mut(key) {
                    Some(existing) => merge(existing, value),
                    None => {
                        target.insert(key.clone(), value.clone());
                    }
                }
            }
        }
        (target, patch) => *target = patch.clone(),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_null_clears_a_field_rather_than_setting_it_to_null() {
        // Without this a client would need a separate "unset" verb to take
        // cloud-init data off an instance, and would end up sending an empty
        // string instead — which is a different thing entirely.
        let mut target = json!({ "vcpus": 2, "user_data": "#cloud-config" });
        merge(&mut target, &json!({ "user_data": null }));
        assert_eq!(target, json!({ "vcpus": 2 }));
    }

    #[test]
    fn a_list_is_replaced_whole_because_its_order_is_meaning() {
        let mut target = json!({ "ports": ["a", "b", "c"] });
        merge(&mut target, &json!({ "ports": ["c", "a"] }));
        assert_eq!(target, json!({ "ports": ["c", "a"] }));
    }

    #[test]
    fn an_untouched_field_survives_a_patch() {
        let mut target = json!({ "vcpus": 2, "memory_mib": 4096 });
        merge(&mut target, &json!({ "vcpus": 4 }));
        assert_eq!(target, json!({ "vcpus": 4, "memory_mib": 4096 }));
    }

    #[test]
    fn a_conflict_is_retried_only_for_a_writer_that_asked_for_last_writer_wins() {
        let conflict = ApiError::conflict(Revision(7));
        assert!(retryable(&conflict, None));
        assert!(
            !retryable(&conflict, Some(Revision(6))),
            "an If-Match was quietly ignored"
        );
        assert!(!retryable(&ApiError::invalid("no"), None));
    }
}
