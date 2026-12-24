//! One watch on the store per collection, however many node agents.
//!
//! The API is the only process that has to hold the whole cell anyway. Whether
//! it holds it *once* or a thousand agents each hold a copy is the difference
//! between a cell bounded by the store and a cell bounded by the agents around
//! it.
//!
//! Without this, every node agent lists and watches the store directly, so:
//!
//! * a thousand nodes are a thousand watchers on one etcd cluster, and every
//!   write is delivered a thousand times; and
//! * each of them lists the whole cell on every pass, because the store cannot
//!   filter a range read by anything but a key prefix — and which node holds an
//!   object is a field, not part of its key, and it changes when a guest moves.
//!
//! Putting the API in front only moves the first problem unless it holds one
//! watch and fans out. That is what this is: what Kubernetes calls the watch
//! cache, and the reason its apiserver serves thousands of nodes from an etcd
//! that would not survive them as direct clients.
//!
//! ## Documents, not typed resources
//!
//! It caches what the API already deals in. That is not laziness: the filter
//! ([`velstra_cloud_model::assignment::concerns`]) reads two fields out of a
//! document, so caching typed objects would mean serialising every one of them
//! on every read *before* discovering that the caller wanted a tenth of them.
//! Ten thousand serialisations per node per pass is exactly the cost this exists
//! to remove.
//!
//! ## What it costs
//!
//! A read served from here is **eventually consistent** — everything up to the
//! last event applied, and possibly one behind. That is why it is reached only
//! through a filtered read, which in this platform means a node agent: every
//! decision an agent makes is level-triggered, written with a compare-and-swap
//! and repeated on a resync, so acting on a world one event old costs a lost
//! write and another pass. An operator reading back the object they just changed
//! goes to the store, and this is never in that path.

//!
//! ## One engine
//!
//! The view itself — how it is built, kept current, replayed from a revision
//! and given up on — is [`velstra_cloud_store::Engine`], the same one behind
//! the controllers' [`velstra_cloud_store::Cached`]. There were two copies of
//! it, and the same three bugs had to be found in each.

use std::sync::Arc;

use serde_json::Value;
use tokio::sync::mpsc;
use velstra_cloud_model::meta::Revision;
use velstra_cloud_store::{Engine, Entry, Event, Refused, Source, View};

use crate::{
    collection::Collection,
    error::{ApiError, ApiResult, Code},
};

/// A collection's documents, as a view reads them.
struct Documents(Arc<dyn Collection>);

#[async_trait::async_trait]
impl Source for Documents {
    type Value = Value;

    fn describe(&self) -> String {
        self.0.kind().to_string()
    }

    async fn list_at(&self) -> Result<(Vec<Entry>, Revision), String> {
        self.0.entries_at().await.map_err(|e| e.to_string())
    }

    fn watch(&self, from: Revision) -> mpsc::Receiver<Event> {
        self.0.watch(Some(from))
    }

    fn decode(&self, entry: &Entry) -> Result<Value, String> {
        self.0
            .decode(&entry.value, entry.revision)
            .map_err(|e| e.to_string())
    }

    fn has_place_for(&self, name: &str) -> bool {
        velstra_cloud_model::place::check(self.0.kind(), name).is_ok()
    }
}

#[derive(Clone)]
pub struct Served {
    engine: Engine<Value>,
}

impl Served {
    pub fn start(collection: Arc<dyn Collection>) -> Self {
        Self {
            engine: Engine::start(Documents(collection)),
        }
    }

    /// Every document, and as of when — or
    /// `UNAVAILABLE` when this copy has not been able to follow the store for
    /// long enough that answering from it would be answering about the past.
    pub async fn all(&self) -> ApiResult<View<Value>> {
        self.engine.all().await.map_err(refused)
    }

    /// Changes after `from`, or from here on. A revision this copy can no
    /// longer replay from is [`Refused::TooOld`], which a watch answers by
    /// telling its client to list again.
    pub fn subscribe_from(&self, from: Option<Revision>) -> Result<mpsc::Receiver<Event>, Refused> {
        self.engine.subscribe_from(from)
    }

    pub fn subscribers(&self) -> usize {
        self.engine.subscribers()
    }
}

/// A refusal, as the API says it.
pub(crate) fn refused(refusal: Refused) -> ApiError {
    match refusal {
        Refused::Unavailable(why) => ApiError::new(Code::Unavailable, why),
        // Not reached by a read; a watch turns it into an event instead.
        too_old @ Refused::TooOld { .. } => {
            ApiError::new(Code::FailedPrecondition, too_old.to_string())
        }
    }
}
