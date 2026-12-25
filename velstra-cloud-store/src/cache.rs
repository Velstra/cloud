//! One watch on the store, however many readers.
//!
//! This is the piece that decides how big a cell can get, and it is worth being
//! precise about why.
//!
//! Every node agent needs to know about the objects it holds, and the obvious
//! way to arrange that is for each agent to list and watch the store itself.
//! That works beautifully at ten nodes and stops working somewhere in the
//! hundreds, for two separate reasons:
//!
//! * **Every agent reads the whole cell.** The store cannot filter a range read
//!   by anything but a key prefix, and an object's node is not in its key — it
//!   is in a field that changes when a guest moves. So a node lists everything
//!   and throws most of it away.
//! * **Every write is delivered to every agent.** A thousand nodes means a
//!   thousand watchers on one etcd cluster and a thousand deliveries per write.
//!
//! Putting the API in the middle only moves the second problem unless the API
//! holds **one** watch and fans out from it. That is what this is, and it is what
//! Kubernetes calls the watch cache — the reason its apiserver scales to
//! thousands of nodes on an etcd that would not survive them as direct clients.
//!
//! ## What it costs, honestly
//!
//! A read served from here is **eventually consistent**: it reflects everything
//! up to the last event this has applied, and it can be one event behind.
//! Kubernetes makes the same trade and spells it the same way — a cached read is
//! opt-in, and a caller who needs read-after-write goes to the store.
//!
//! For a node agent it is the right trade and not merely an acceptable one:
//! every decision an agent makes is level-triggered, written with a
//! compare-and-swap, and repeated on a resync. Acting on a world one event old
//! costs a lost write and another pass. For a console showing somebody the
//! object they just changed it is the wrong trade, so that path is not served
//! from here.
//!
//! ## Backpressure
//!
//! A subscriber that stops reading is **dropped**, exactly as the store drops a
//! watcher that falls behind, and for the same reason: unbounded memory in the
//! one process that everything talks to is a worse failure than a client having
//! to list again. Falling behind costs a re-list, which every client can do.
//!
//! ## Where a view starts, and what a subscriber is promised
//!
//! A view is built from one [`Store::list_at`] — the entries *and* the revision
//! they were read at — and kept current by a watch from exactly that revision.
//! It used to read the revision first, open the watch, and only then list, so
//! every write landing between the two was in the list **and** replayed after
//! it: the view went back to an older copy of an object and reported a
//! revision older than the one its own list had been read at.
//!
//! A subscriber may start from a revision. The view keeps the last
//! [`HISTORY`] events and replays the ones after it, so a caller that listed
//! from here and then watches from the revision that list reported misses
//! nothing in between. One that asks for a revision the view no longer holds is
//! refused with [`Refused::TooOld`] rather than silently told only what happens
//! next — which is what this did, and why a write between an agent's list and
//! its watch was lost until its next periodic pass.
//!
//! **A subscription that closes means "list again".** That is the store's own
//! contract for a watch, and it holds here for every reason a subscription
//! ends: a subscriber that fell behind, and every subscriber when the view's own
//! watch ended and it had to list again. The second used to re-list quietly and
//! go on feeding the old subscribers, who never learned that what happened
//! while it was re-listing reached nobody.
//!
//! ## When the store cannot be reached
//!
//! A view whose watch has ended still answers from what it holds, for at most
//! [`STALE_LIMIT`]; after that [`Engine::all`] refuses with
//! [`Refused::Unavailable`] instead of answering from a world that has stopped
//! being current. The first list is bounded the same way. A caller that would
//! rather wait for as long as it takes — a controller that cannot act without
//! the view anyway — has [`Engine::all_waiting`].

use std::{
    collections::{BTreeMap, VecDeque},
    sync::{Arc, RwLock},
    time::{Duration, Instant},
};

use serde::{Serialize, de::DeserializeOwned};
use tokio::sync::{mpsc, watch};
use tracing::{debug, warn};
use velstra_cloud_model::{
    meta::Revision,
    resources::{Observed, Resource},
    unread::Unread,
};

use crate::{Entry, Event, Store, TypedStore, WATCH_QUEUE, parse_key};

/// How long a view whose watch has ended — or that has not listed yet — is
/// still answered from. Long enough to ride out an etcd leader election, short
/// enough that nobody acts for minutes on a cell that has moved on.
pub const STALE_LIMIT: Duration = Duration::from_secs(30);

/// How many recent events a view keeps for a subscriber that starts from a
/// revision. The same as a subscriber's queue, so a replay always fits in it.
pub const HISTORY: usize = WATCH_QUEUE;

/// The pause between two attempts to list a store that did not answer.
const RETRY: Duration = Duration::from_millis(250);

/// Why a view would not answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refused {
    /// It has not been current for longer than [`STALE_LIMIT`], or has not
    /// managed a first list within it.
    Unavailable(String),
    /// A subscription from `from` cannot be honoured: the view no longer holds
    /// what happened after it — or, when `floor` is `None`, has not listed yet
    /// and holds nothing to replay. The answer is to list again and watch from
    /// the revision that list reports.
    TooOld {
        from: Revision,
        floor: Option<Revision>,
    },
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unavailable(why) => f.write_str(why),
            Self::TooOld {
                from,
                floor: Some(floor),
            } => write!(
                f,
                "revision {from} is older than {floor}, the oldest this can replay from; \
                 list again and watch from the revision that list reports"
            ),
            Self::TooOld { from, floor: None } => write!(
                f,
                "nothing has been read yet, so nothing after revision {from} can be replayed; \
                 list again and watch from the revision that list reports"
            ),
        }
    }
}

impl std::error::Error for Refused {}

/// Where a view's contents come from: one list with the revision it was read
/// at, a watch from that revision, and the one way to read an entry.
///
/// Every view decodes through its source, for the list and for each event
/// alike. The store cache used to decode an event with a bare deserialise, so
/// an object refused by every other read — one stored in this cell that says
/// it lives in another — was served from here, and with whatever revision it
/// had been written with rather than the one it was stored at.
#[async_trait::async_trait]
pub trait Source: Send + Sync + 'static {
    type Value: Send + Sync + 'static;

    /// What this is, for a log line.
    fn describe(&self) -> String;

    /// See [`Store::list_at`].
    async fn list_at(&self) -> Result<(Vec<Entry>, Revision), String>;

    /// Everything after `from`.
    fn watch(&self, from: Revision) -> mpsc::Receiver<Event>;

    fn decode(&self, entry: &Entry) -> Result<Self::Value, String>;

    /// Whether what is stored under this name is this source's to show.
    fn has_place_for(&self, name: &str) -> bool;
}

struct Subscriber {
    tx: mpsc::Sender<Event>,
    /// The revision it has already seen everything up to.
    after: Revision,
}

/// What a view holds, at one moment.
pub struct View<V> {
    pub objects: Vec<Arc<V>>,
    /// The objects the store holds and this could not read. A caller that takes
    /// things away because they are "no longer there" has to know them: they
    /// are there. See [`velstra_cloud_model::unread`].
    pub unreadable: Vec<Unread>,
    /// What it is current as of.
    pub revision: Revision,
    /// Whether the view has lost its watch and not listed again yet: there may be
    /// more than it holds, and for longer than an event takes.
    pub is_behind: bool,
}

struct State<V> {
    /// Resource name to the object.
    objects: BTreeMap<String, Arc<V>>,
    /// By name, what could not be read.
    unreadable: BTreeMap<String, Unread>,
    /// The revision the view is current as of. A list served from here reports
    /// it, so a watch that starts there starts exactly where the list ended —
    /// the same contract the store gives, which is what lets a caller not care
    /// which of the two answered.
    revision: Revision,
    /// The last [`HISTORY`] events, oldest first.
    recent: VecDeque<Event>,
    /// The oldest revision a subscriber may start from: everything after it is
    /// in `recent`.
    floor: Revision,
    subscribers: Vec<Subscriber>,
    ready: bool,
    /// When the view's watch ended, until it has listed again.
    stale_since: Option<Instant>,
}

impl<V> State<V> {
    fn new() -> Self {
        Self {
            objects: BTreeMap::new(),
            unreadable: BTreeMap::new(),
            revision: Revision(0),
            recent: VecDeque::new(),
            floor: Revision(0),
            subscribers: Vec::new(),
            ready: false,
            stale_since: None,
        }
    }

    /// A fresh list, and everything that follows from it being one.
    ///
    /// On every list but the first, every subscriber is let go of. Each was
    /// following a stream with a gap in it — whatever was written while the
    /// view had no watch — and the closed channel is how it learns to list
    /// again. Feeding them on would hand them the next change after a hole they
    /// cannot see. Before the first list there is no gap to speak of: nobody
    /// can have read from a view that every read waits for.
    fn relisted(
        &mut self,
        objects: BTreeMap<String, Arc<V>>,
        unreadable: BTreeMap<String, Unread>,
        at: Revision,
    ) {
        if self.ready {
            self.subscribers.clear();
        }
        self.objects = objects;
        self.unreadable = unreadable;
        self.revision = at;
        self.recent.clear();
        self.floor = at;
        self.ready = true;
        self.stale_since = None;
    }

    /// Keep an event for a subscriber that starts before it.
    fn remember(&mut self, event: &Event) {
        while self.recent.len() >= HISTORY {
            let Some(oldest) = self.recent.pop_front() else {
                break;
            };
            self.floor = oldest.revision();
        }
        self.recent.push_back(event.clone());
    }

    /// Hand an event to everyone listening, and let go of anyone who has stopped.
    ///
    /// `try_send` rather than `send`: awaiting a slow subscriber would stall the
    /// one task that keeps the view current, so one wedged client would freeze
    /// it for every other.
    fn fan_out(&mut self, event: &Event) {
        self.subscribers.retain(|s| {
            // Already seen: it started from a revision past this one.
            if event.revision() <= s.after {
                return true;
            }
            match s.tx.try_send(event.clone()) {
                Ok(()) => true,
                Err(mpsc::error::TrySendError::Full(_)) => {
                    warn!("dropping a subscriber that fell behind; it will have to list again");
                    false
                }
                Err(mpsc::error::TrySendError::Closed(_)) => false,
            }
        });
    }

    /// Whether the view may be answered from.
    fn current(&self) -> Result<(), Refused> {
        match self.stale_since {
            Some(since) if since.elapsed() > STALE_LIMIT => Err(Refused::Unavailable(format!(
                "this copy has not been able to follow the store for {}s, and answering \
                 from it would describe a cell that has moved on",
                since.elapsed().as_secs()
            ))),
            _ => Ok(()),
        }
    }
}

/// One view of one collection, fed by one watch, read by anybody.
pub struct Engine<V> {
    state: Arc<RwLock<State<V>>>,
    /// Whether the first list has landed. Every read waits for it: a caller
    /// handed an empty collection at startup would conclude the cell is empty
    /// and act on it.
    ready: watch::Receiver<bool>,
}

impl<V> Clone for Engine<V> {
    fn clone(&self) -> Self {
        Self {
            state: self.state.clone(),
            ready: self.ready.clone(),
        }
    }
}

impl<V: Send + Sync + 'static> Engine<V> {
    /// Start following `source`, and return immediately.
    pub fn start<Src: Source<Value = V>>(source: Src) -> Self {
        let (ready_tx, ready) = watch::channel(false);
        let me = Self {
            state: Arc::new(RwLock::new(State::new())),
            ready,
        };
        let feeding = me.clone();
        tokio::spawn(async move { feeding.feed(source, ready_tx).await });
        me
    }

    /// Everything it holds, and as of when — or a refusal when
    /// there is no current answer to give. See the module's note on
    /// [`STALE_LIMIT`].
    pub async fn all(&self) -> Result<View<V>, Refused> {
        if tokio::time::timeout(STALE_LIMIT, self.wait())
            .await
            .is_err()
        {
            return Err(Refused::Unavailable(format!(
                "the store has not answered a list in {}s",
                STALE_LIMIT.as_secs()
            )));
        }
        let state = self.state.read().unwrap();
        state.current()?;
        Ok(View {
            objects: state.objects.values().cloned().collect(),
            unreadable: state.unreadable.values().cloned().collect(),
            revision: state.revision,
            is_behind: state.stale_since.is_some(),
        })
    }

    /// Everything, waiting for the first list however long it takes, and
    /// answering from the last one however old it is.
    pub async fn all_waiting(&self) -> (Vec<Arc<V>>, Revision) {
        self.wait().await;
        let state = self.state.read().unwrap();
        (state.objects.values().cloned().collect(), state.revision)
    }

    /// What could not be read, on the terms of
    /// [`Self::all_waiting`].
    pub async fn unreadable_waiting(&self) -> Vec<Unread> {
        self.wait().await;
        let state = self.state.read().unwrap();
        state.unreadable.values().cloned().collect()
    }

    /// One object, or `None`, on the terms of [`Self::all_waiting`].
    pub async fn get_waiting(&self, name: &str) -> Option<Arc<V>> {
        self.wait().await;
        self.state.read().unwrap().objects.get(name).cloned()
    }

    /// Changes after `from`, or — with no revision — from here on.
    ///
    /// The events after `from` that the view still holds are queued first, and
    /// the subscription goes on from there; nothing in between is lost or
    /// delivered twice, because both happen under the lock every event is
    /// applied under. A revision older than the view's history is refused, not
    /// quietly treated as "from now".
    pub fn subscribe_from(&self, from: Option<Revision>) -> Result<mpsc::Receiver<Event>, Refused> {
        let (tx, rx) = mpsc::channel(WATCH_QUEUE);
        let mut state = self.state.write().unwrap();
        state.current()?;
        let after = match from {
            None => Revision(0),
            Some(from) => {
                if !state.ready {
                    return Err(Refused::TooOld { from, floor: None });
                }
                if from < state.floor {
                    return Err(Refused::TooOld {
                        from,
                        floor: Some(state.floor),
                    });
                }
                for event in state.recent.iter().filter(|e| e.revision() > from) {
                    // Cannot be full: the queue and the history are one size.
                    let _ = tx.try_send(event.clone());
                }
                from
            }
        };
        state.subscribers.push(Subscriber { tx, after });
        Ok(rx)
    }

    /// How many subscribers are attached. For a metric, and for a test that
    /// wants to prove a dropped one is actually let go of.
    pub fn subscribers(&self) -> usize {
        self.state.read().unwrap().subscribers.len()
    }

    async fn wait(&self) {
        let mut ready = self.ready.clone();
        while !*ready.borrow() {
            if ready.changed().await.is_err() {
                return;
            }
        }
    }

    #[cfg(test)]
    fn fan_out(&self, event: &Event) {
        self.state.write().unwrap().fan_out(event);
    }

    /// List, then watch from exactly where the list was read, and apply.
    async fn feed<Src: Source<Value = V>>(self, source: Src, ready: watch::Sender<bool>) {
        let what = source.describe();
        loop {
            let (entries, at) = match source.list_at().await {
                Ok(listed) => listed,
                Err(error) => {
                    warn!(%error, what, "cache cannot list; retrying");
                    tokio::time::sleep(RETRY).await;
                    continue;
                }
            };
            let mut objects = BTreeMap::new();
            let mut unreadable = BTreeMap::new();
            for entry in &entries {
                let Some((_, _, name)) = parse_key(&entry.key) else {
                    continue;
                };
                if !source.has_place_for(name) {
                    continue;
                }
                match source.decode(entry) {
                    Ok(value) => {
                        objects.insert(name.to_string(), Arc::new(value));
                    }
                    Err(error) => {
                        warn!(%error, name, what, "cache left out an object it cannot read");
                        unreadable.insert(name.to_string(), Unread::stored(name, &entry.value));
                    }
                }
            }
            let held = objects.len();
            let mut events = source.watch(at);
            self.state
                .write()
                .unwrap()
                .relisted(objects, unreadable, at);
            let _ = ready.send(true);
            debug!(what, held, %at, "cached");

            while let Some(event) = events.recv().await {
                self.apply(&source, event);
            }
            warn!(what, "the cache's watch ended; re-listing");
            {
                let mut state = self.state.write().unwrap();
                if state.stale_since.is_none() {
                    state.stale_since = Some(Instant::now());
                }
            }
        }
    }

    fn apply<Src: Source<Value = V>>(&self, source: &Src, event: Event) {
        let Some((_, _, name)) = parse_key(event.key()) else {
            return;
        };
        if !source.has_place_for(name) {
            return;
        }
        // Decoded before the lock, so readers are not held up behind it.
        let decoded = match &event {
            Event::Put(entry) => Some(source.decode(entry).map_err(|e| (e, entry))),
            Event::Delete { .. } => None,
        };
        let mut state = self.state.write().unwrap();
        // Older than the view: already in the list it was built from. A watch
        // from the list's revision never sends one, and this keeps a store that
        // did from rolling the view back to it. Strictly older — one
        // transaction writes several keys at one revision.
        if event.revision() < state.revision {
            return;
        }
        match decoded {
            Some(Ok(value)) => {
                state.unreadable.remove(name);
                state.objects.insert(name.to_string(), Arc::new(value));
            }
            // Something is there and this cannot read it. Leaving the old copy
            // would have the view answer with a version that no longer exists.
            Some(Err((error, entry))) => {
                warn!(%error, name, "cache could not decode an object");
                state
                    .unreadable
                    .insert(name.to_string(), Unread::stored(name, &entry.value));
                state.objects.remove(name);
            }
            None => {
                state.unreadable.remove(name);
                state.objects.remove(name);
            }
        }
        state.revision = event.revision();
        state.remember(&event);
        // After the view is current, never before: a subscriber woken by an
        // event it can then not see in a read would be told to look at a world
        // that has not arrived yet.
        state.fan_out(&event);
    }
}

/// A collection of typed resources, as the store holds them.
struct Typed<S, St> {
    store: TypedStore<S, St>,
    raw: Arc<dyn Store>,
    prefix: String,
}

#[async_trait::async_trait]
impl<S, St> Source for Typed<S, St>
where
    S: Serialize + DeserializeOwned + PartialEq + Send + Sync + 'static,
    St: Serialize + DeserializeOwned + PartialEq + Observed + Send + Sync + 'static,
{
    type Value = Resource<S, St>;

    fn describe(&self) -> String {
        self.prefix.clone()
    }

    async fn list_at(&self) -> Result<(Vec<Entry>, Revision), String> {
        self.raw
            .list_at(&self.prefix)
            .await
            .map_err(|e| e.to_string())
    }

    fn watch(&self, from: Revision) -> mpsc::Receiver<Event> {
        self.raw.watch(&self.prefix, Some(from))
    }

    fn decode(&self, entry: &Entry) -> Result<Resource<S, St>, String> {
        self.store
            .decode(&entry.value, entry.revision)
            .map_err(|e| e.to_string())
    }

    fn has_place_for(&self, name: &str) -> bool {
        self.store.has_place_for(name)
    }
}

/// One collection of typed resources, held in memory and kept current.
pub struct Cached<S, St> {
    engine: Engine<Resource<S, St>>,
}

impl<S, St> Clone for Cached<S, St> {
    fn clone(&self) -> Self {
        Self {
            engine: self.engine.clone(),
        }
    }
}

impl<S, St> Cached<S, St>
where
    S: Serialize + DeserializeOwned + PartialEq + Send + Sync + 'static,
    St: Serialize + DeserializeOwned + PartialEq + Observed + Send + Sync + 'static,
{
    /// Start caching, and return immediately.
    pub fn start(store: TypedStore<S, St>, raw: Arc<dyn Store>, prefix: String) -> Self {
        Self {
            engine: Engine::start(Typed { store, raw, prefix }),
        }
    }

    /// Everything in the collection, and the revision it is current as of.
    ///
    /// Waits for the first list however long it takes, and answers from the
    /// last one however old: every caller is a controller that can do nothing
    /// useful without the view, and acts with a compare-and-swap that refuses
    /// a decision taken on a stale copy anyway.
    pub async fn all(&self) -> (Vec<Arc<Resource<S, St>>>, Revision) {
        self.engine.all_waiting().await
    }

    /// What the store holds and this could not read. For a caller about to
    /// take something away because no object asks for it any more: one of these
    /// may.
    pub async fn unreadable(&self) -> Vec<Unread> {
        self.engine.unreadable_waiting().await
    }

    /// One object, or `None`.
    pub async fn get(&self, name: &str) -> Option<Arc<Resource<S, St>>> {
        self.engine.get_waiting(name).await
    }

    /// Changes after `from`. See [`Engine::subscribe_from`].
    pub fn subscribe_from(&self, from: Option<Revision>) -> Result<mpsc::Receiver<Event>, Refused> {
        self.engine.subscribe_from(from)
    }

    /// Changes from here on, in the store's own event shape.
    ///
    /// A view that is refusing answers hands back a subscription that is
    /// already closed, which says what a refusal would: list again.
    pub fn subscribe(&self) -> mpsc::Receiver<Event> {
        self.engine
            .subscribe_from(None)
            .unwrap_or_else(|_| mpsc::channel(1).1)
    }

    /// How many subscribers are attached.
    pub fn subscribers(&self) -> usize {
        self.engine.subscribers()
    }

    #[cfg(test)]
    fn fan_out(&self, event: &Event) {
        self.engine.fan_out(event);
    }
}

#[cfg(test)]
mod tests {
    use velstra_cloud_model::{
        meta::{Meta, Placement, ResourceName},
        resources::{InstanceSpec, InstanceStatus},
        unread::names,
    };

    use super::*;
    use crate::{Expect, MemoryStore};

    fn instance(id: &str) -> Resource<InstanceSpec, InstanceStatus> {
        Resource::new(
            Meta::new(
                ResourceName::parse(&format!("projects/p1/instances/{id}")).unwrap(),
                Placement::new("eu", "cell-1"),
            ),
            InstanceSpec::default(),
            InstanceStatus::default(),
        )
    }

    fn cell() -> (
        Arc<dyn Store>,
        TypedStore<InstanceSpec, InstanceStatus>,
        Arc<MemoryStore>,
    ) {
        let inner = Arc::new(MemoryStore::new());
        let raw: Arc<dyn Store> = inner.clone();
        let typed = TypedStore::new(raw.clone(), "cell-1", "instances");
        (raw, typed, inner)
    }

    async fn settle<F: Fn() -> bool>(done: F) {
        for _ in 0..200 {
            if done() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    }

    /// An object that turns into one nobody can read is still there, and the
    /// view says so until it can be read again or is gone.
    #[tokio::test]
    async fn an_object_the_view_cannot_read_is_named_and_not_forgotten() {
        let (raw, typed, _) = cell();
        let writer = velstra_cloud_model::access::Writer::controller("cache");
        typed.create(&instance("i1"), &writer).await.unwrap();
        let name = "projects/p1/instances/i1";
        let key = crate::key_for("cell-1", "instances", name);
        let good = raw.get(&key).await.unwrap().unwrap();
        let cache = Engine::start(Typed {
            store: typed.clone(),
            raw: raw.clone(),
            prefix: crate::prefix_for("cell-1", "instances"),
        });
        let unreadable = |want: usize| {
            let cache = cache.clone();
            async move {
                for _ in 0..200 {
                    let view = cache.all().await.unwrap();
                    if view.unreadable.len() == want {
                        return view;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                panic!("never {want} unreadable");
            }
        };
        assert_eq!(unreadable(0).await.objects.len(), 1);

        let bad = raw
            .put(&key, b"{}".to_vec(), Expect::Revision(good.revision))
            .await
            .unwrap();
        let view = unreadable(1).await;
        assert!(view.objects.is_empty());
        assert_eq!(names(&view.unreadable), name);

        raw.put(&key, good.value, Expect::Revision(bad))
            .await
            .unwrap();
        assert_eq!(unreadable(0).await.objects.len(), 1);
    }

    #[tokio::test]
    async fn one_watch_serves_every_subscriber() {
        // The whole point. Without it, a thousand node agents are a thousand
        // watchers on one etcd cluster and every write is delivered a thousand
        // times.
        let (raw, typed, inner) = cell();
        let cache = Cached::start(
            typed.clone(),
            raw.clone(),
            crate::prefix_for("cell-1", "instances"),
        );
        cache.all().await;
        assert_eq!(
            inner.watchers(),
            1,
            "the cache did not settle on a single upstream watch"
        );

        let mut a = cache.subscribe();
        let mut b = cache.subscribe();
        let mut c = cache.subscribe();
        assert_eq!(
            inner.watchers(),
            1,
            "subscribing opened another watch on the store"
        );

        typed
            .create(
                &instance("i1"),
                &velstra_cloud_model::access::Writer::controller("cache"),
            )
            .await
            .unwrap();
        for (who, rx) in [("a", &mut a), ("b", &mut b), ("c", &mut c)] {
            let event = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
                .await
                .unwrap_or_else(|_| panic!("subscriber {who} was never told"));
            assert!(matches!(event, Some(Event::Put(_))));
        }
    }

    #[tokio::test]
    async fn a_read_is_current_by_the_time_a_subscriber_is_woken() {
        // The ordering that makes a cached read usable at all: an agent woken by
        // an event immediately reads, and reading a view that does not yet hold
        // what it was woken about would have it decide nothing has changed.
        let (raw, typed, _) = cell();
        let cache = Cached::start(
            typed.clone(),
            raw.clone(),
            crate::prefix_for("cell-1", "instances"),
        );
        cache.all().await;
        let mut events = cache.subscribe();

        typed
            .create(
                &instance("i1"),
                &velstra_cloud_model::access::Writer::controller("cache"),
            )
            .await
            .unwrap();
        events.recv().await.expect("no event");
        let (held, revision) = cache.all().await;
        assert_eq!(held.len(), 1, "woken about an object the read cannot see");
        assert!(revision.0 > 0, "the cache reported no revision");
    }

    #[tokio::test]
    async fn a_subscriber_that_went_away_is_let_go_of() {
        let (raw, typed, _) = cell();
        let cache = Cached::start(
            typed.clone(),
            raw.clone(),
            crate::prefix_for("cell-1", "instances"),
        );
        cache.all().await;
        let listening = cache.subscribe();
        assert_eq!(cache.subscribers(), 1);
        drop(listening);

        typed
            .create(
                &instance("i1"),
                &velstra_cloud_model::access::Writer::controller("cache"),
            )
            .await
            .unwrap();
        settle(|| cache.subscribers() == 0).await;
        assert_eq!(
            cache.subscribers(),
            0,
            "a receiver that is gone is still held"
        );
    }

    #[tokio::test]
    async fn a_subscriber_that_stops_reading_is_dropped_rather_than_queued_for() {
        // Asserted against `fan_out` directly rather than by flooding the store,
        // because what is being claimed is a property of this code and not of
        // how fast a test runtime happens to schedule two tasks. Unbounded
        // memory in the one process everything talks to is a worse failure than
        // a client having to list again.
        let (raw, typed, _) = cell();
        let cache = Cached::start(
            typed.clone(),
            raw.clone(),
            crate::prefix_for("cell-1", "instances"),
        );
        cache.all().await;
        let _sleeping = cache.subscribe();
        assert_eq!(cache.subscribers(), 1);

        let event = Event::Delete {
            key: "/cell-1/instances/projects/p1/instances/i1".into(),
            revision: Revision(1),
        };
        for _ in 0..WATCH_QUEUE {
            cache.fan_out(&event);
        }
        assert_eq!(
            cache.subscribers(),
            1,
            "let go of before the queue was full"
        );
        cache.fan_out(&event);
        assert_eq!(
            cache.subscribers(),
            0,
            "a subscriber that never read is still being queued for"
        );
    }

    #[tokio::test]
    async fn a_delete_is_applied_and_passed_on() {
        let (raw, typed, _) = cell();
        let cache = Cached::start(
            typed.clone(),
            raw.clone(),
            crate::prefix_for("cell-1", "instances"),
        );
        typed
            .create(
                &instance("i1"),
                &velstra_cloud_model::access::Writer::controller("cache"),
            )
            .await
            .unwrap();
        settle(|| true).await;
        cache.all().await;
        let mut events = cache.subscribe();

        let held = typed
            .get("projects/p1/instances/i1")
            .await
            .unwrap()
            .unwrap();
        typed
            .delete(
                "projects/p1/instances/i1",
                held.meta.revision,
                &velstra_cloud_model::access::Writer::controller("cache"),
            )
            .await
            .unwrap();
        let event = tokio::time::timeout(std::time::Duration::from_secs(2), events.recv())
            .await
            .expect("nothing arrived");
        assert!(matches!(event, Some(Event::Delete { .. })));
        assert!(cache.get("projects/p1/instances/i1").await.is_none());
    }

    // ---- what the view holds, and from where -------------------------------

    const ARRIVES: Duration = Duration::from_secs(2);

    fn writer() -> velstra_cloud_model::access::Writer {
        velstra_cloud_model::access::Writer::controller("cache")
    }

    async fn next(events: &mut mpsc::Receiver<Event>) -> Event {
        tokio::time::timeout(ARRIVES, events.recv())
            .await
            .expect("nothing arrived")
            .expect("the subscription closed")
    }

    fn key(id: &str) -> String {
        crate::key_for(
            "cell-1",
            "instances",
            &format!("projects/p1/instances/{id}"),
        )
    }

    /// A store whose first list can be held until the test lets it go, and
    /// whose watches can be cut — the two moments a view has to get right and
    /// that a test cannot otherwise arrange to happen.
    struct Rigged {
        inner: Arc<MemoryStore>,
        hold_first_list: std::sync::atomic::AtomicBool,
        listing: tokio::sync::Notify,
        release: tokio::sync::Notify,
        cuts: std::sync::Mutex<Vec<tokio::sync::oneshot::Sender<()>>>,
    }

    impl Rigged {
        fn new(hold_first_list: bool) -> Arc<Self> {
            Arc::new(Self {
                inner: Arc::new(MemoryStore::new()),
                hold_first_list: std::sync::atomic::AtomicBool::new(hold_first_list),
                listing: tokio::sync::Notify::new(),
                release: tokio::sync::Notify::new(),
                cuts: std::sync::Mutex::new(Vec::new()),
            })
        }

        async fn held(&self) {
            if self
                .hold_first_list
                .swap(false, std::sync::atomic::Ordering::SeqCst)
            {
                self.listing.notify_one();
                self.release.notified().await;
            }
        }

        /// End every watch opened so far, as a store does when it drops a
        /// watcher or loses its connection.
        fn cut(&self) {
            self.cuts.lock().unwrap().clear();
        }
    }

    #[async_trait::async_trait]
    impl Store for Rigged {
        async fn get(&self, key: &str) -> crate::Result<Option<Entry>> {
            self.inner.get(key).await
        }

        async fn list(&self, prefix: &str) -> crate::Result<Vec<Entry>> {
            self.held().await;
            self.inner.list(prefix).await
        }

        async fn list_at(&self, prefix: &str) -> crate::Result<(Vec<Entry>, Revision)> {
            self.held().await;
            self.inner.list_at(prefix).await
        }

        async fn list_page(
            &self,
            prefix: &str,
            after: Option<&str>,
            limit: usize,
        ) -> crate::Result<crate::Page> {
            self.inner.list_page(prefix, after, limit).await
        }

        async fn put(
            &self,
            key: &str,
            value: Vec<u8>,
            expect: crate::Expect,
        ) -> crate::Result<Revision> {
            self.inner.put(key, value, expect).await
        }

        async fn delete(&self, key: &str, expect: crate::Expect) -> crate::Result<Revision> {
            self.inner.delete(key, expect).await
        }

        fn watch(&self, prefix: &str, from: Option<Revision>) -> mpsc::Receiver<Event> {
            let mut upstream = self.inner.watch(prefix, from);
            let (tx, rx) = mpsc::channel(WATCH_QUEUE);
            let (cut, mut severed) = tokio::sync::oneshot::channel::<()>();
            self.cuts.lock().unwrap().push(cut);
            tokio::spawn(async move {
                loop {
                    tokio::select! {
                        _ = &mut severed => break,
                        event = upstream.recv() => match event {
                            Some(event) => {
                                if tx.send(event).await.is_err() {
                                    break;
                                }
                            }
                            None => break,
                        },
                    }
                }
            });
            rx
        }

        async fn revision(&self) -> crate::Result<Revision> {
            self.inner.revision().await
        }
    }

    fn rigged_cell(
        hold_first_list: bool,
    ) -> (
        Arc<Rigged>,
        TypedStore<InstanceSpec, InstanceStatus>,
        Cached<InstanceSpec, InstanceStatus>,
    ) {
        let rigged = Rigged::new(hold_first_list);
        let raw: Arc<dyn Store> = rigged.clone();
        let typed = TypedStore::new(raw.clone(), "cell-1", "instances");
        let cache = Cached::start(typed.clone(), raw, crate::prefix_for("cell-1", "instances"));
        (rigged, typed, cache)
    }

    /// #93. An object that reached the view by its watch carried whatever
    /// revision was inside its bytes — the one its writer had read, not the one
    /// it was stored at — so a writer holding the cached copy was refused as
    /// stale for as long as nothing else changed it.
    #[tokio::test]
    async fn an_object_arriving_by_watch_carries_the_revision_it_was_stored_at() {
        let (raw, typed, _) = cell();
        let cache = Cached::start(
            typed.clone(),
            raw.clone(),
            crate::prefix_for("cell-1", "instances"),
        );
        cache.all().await;
        let mut events = cache.subscribe();

        typed.create(&instance("i1"), &writer()).await.unwrap();
        let mut edited = typed
            .get("projects/p1/instances/i1")
            .await
            .unwrap()
            .unwrap();
        edited.spec.vcpus = 4;
        edited.meta.generation += 1;
        let stored = typed.update(&edited, &writer()).await.unwrap();
        next(&mut events).await;
        next(&mut events).await;

        let cached = cache
            .get("projects/p1/instances/i1")
            .await
            .expect("the view does not hold what it was told about");
        assert_eq!(
            cached.meta.revision, stored,
            "the view holds an object with a revision it was not stored at"
        );
        let mut again = (*cached).clone();
        again.spec.vcpus = 8;
        again.meta.generation += 1;
        typed
            .update(&again, &writer())
            .await
            .expect("a write from the cached copy was refused as stale");
    }

    /// A name its kind cannot have, by every way there is to read: not there, and
    /// not among what could not be read either, which holds up a delete.
    #[tokio::test]
    async fn an_object_out_of_its_place_is_not_served() {
        let (raw, typed, _) = cell();
        let planted = |name: &str| {
            let mut object = instance("i1");
            object.meta.name = ResourceName::parse(name).unwrap();
            let bytes = serde_json::to_vec(&object).unwrap();
            (crate::key_for("cell-1", "instances", name), bytes)
        };
        let before = "folders/f/instances/i1";
        let (key, bytes) = planted(before);
        raw.put(&key, bytes, crate::Expect::Absent).await.unwrap();

        let prefix = crate::prefix_for("cell-1", "instances");
        let cache = Cached::start(typed.clone(), raw.clone(), prefix);
        assert!(cache.all().await.0.is_empty());
        let mut events = cache.subscribe();
        let later = "instances/i1";
        let (key, bytes) = planted(later);
        raw.put(&key, bytes, crate::Expect::Absent).await.unwrap();
        // One that has its place, so that the others were seen by now.
        typed.create(&instance("i2"), &writer()).await.unwrap();
        next(&mut events).await;

        assert_eq!(cache.all().await.0.len(), 1);
        assert!(cache.unreadable().await.is_empty());
        for name in [before, later] {
            assert!(cache.get(name).await.is_none(), "{name}");
            assert!(typed.get(name).await.unwrap().is_none(), "{name}");
            // Not served, and not gone either.
            assert!(typed.exists(name).await.unwrap(), "{name}");
        }
        let found = typed.list_accounted().await.unwrap();
        assert_eq!((found.objects.len(), found.unreadable.len()), (1, 0));
        assert_eq!(typed.list_strict().await.unwrap().len(), 1);
        let page = typed.list_page(None, 10).await.unwrap();
        assert_eq!(page.found.objects.len(), 1);

        let mut misplaced = instance("i1");
        misplaced.meta.name = ResourceName::parse("instances/i3").unwrap();
        let refused = typed.create(&misplaced, &writer()).await.unwrap_err();
        assert!(matches!(refused, crate::typed::TypedError::OutOfPlace(_)));
    }

    /// #93. Every other read refuses an object stored in this cell that says
    /// it lives in another; the view decoded events with a bare deserialise
    /// and served it.
    #[tokio::test]
    async fn an_object_that_says_it_lives_in_another_cell_is_not_served() {
        let (raw, typed, _) = cell();
        let cache = Cached::start(
            typed.clone(),
            raw.clone(),
            crate::prefix_for("cell-1", "instances"),
        );
        cache.all().await;
        let mut events = cache.subscribe();

        let mut theirs = instance("i9");
        theirs.meta.placement = Placement::new("eu", "cell-2");
        raw.put(
            &key("i9"),
            serde_json::to_vec(&theirs).unwrap(),
            crate::Expect::Absent,
        )
        .await
        .unwrap();
        next(&mut events).await;

        assert!(
            typed.get("projects/p1/instances/i9").await.is_err(),
            "the store itself serves a misplaced object, so this test proves nothing"
        );
        assert!(
            cache.get("projects/p1/instances/i9").await.is_none(),
            "the view serves an object every other read refuses"
        );
    }

    /// #94. The view read the revision, opened its watch from it and only then
    /// listed, so a write landing in between was in the list and then replayed
    /// after it — the view went back to an older copy and its subscribers were
    /// told about changes the list already held.
    #[tokio::test]
    async fn a_write_before_the_list_is_not_replayed_after_it() {
        let (rigged, typed, cache) = rigged_cell(true);
        let mut events = cache.subscribe();
        tokio::time::timeout(ARRIVES, rigged.listing.notified())
            .await
            .expect("the view never listed");

        typed.create(&instance("i1"), &writer()).await.unwrap();
        let mut edited = typed
            .get("projects/p1/instances/i1")
            .await
            .unwrap()
            .unwrap();
        edited.spec.vcpus = 4;
        edited.meta.generation += 1;
        typed.update(&edited, &writer()).await.unwrap();
        rigged.release.notify_one();

        let (held, listed) = cache.all().await;
        assert_eq!(held.len(), 1);
        assert_eq!(held[0].spec.vcpus, 4, "the list missed the update");

        typed.create(&instance("i2"), &writer()).await.unwrap();
        let first = next(&mut events).await;
        assert_eq!(
            first.key(),
            key("i2"),
            "a subscriber was told about a write the list already held"
        );
        assert!(first.revision() > listed);
        let i1 = cache.get("projects/p1/instances/i1").await.unwrap();
        assert_eq!(i1.spec.vcpus, 4, "the view went back to an older copy");
    }

    /// #95. A subscriber's `from` was ignored: it was told only what happened
    /// next, so a write between an agent's list and its watch was lost until
    /// the agent's next periodic pass.
    #[tokio::test]
    async fn a_subscriber_from_a_revision_is_handed_what_it_missed() {
        let (raw, typed, _) = cell();
        let cache = Cached::start(
            typed.clone(),
            raw.clone(),
            crate::prefix_for("cell-1", "instances"),
        );
        let (_, listed) = cache.all().await;
        let mut following = cache.subscribe();
        typed.create(&instance("i1"), &writer()).await.unwrap();
        typed.create(&instance("i2"), &writer()).await.unwrap();
        next(&mut following).await;
        next(&mut following).await;

        let mut late = cache
            .subscribe_from(Some(listed))
            .expect("a revision the view holds was refused");
        assert_eq!(next(&mut late).await.key(), key("i1"));
        assert_eq!(next(&mut late).await.key(), key("i2"));
        typed.create(&instance("i3"), &writer()).await.unwrap();
        assert_eq!(
            next(&mut late).await.key(),
            key("i3"),
            "the replay did not go on into the live stream"
        );
    }

    /// #95. A revision older than anything the view can replay is refused,
    /// not quietly treated as "from now".
    #[tokio::test]
    async fn a_revision_older_than_the_view_is_refused_rather_than_ignored() {
        let (raw, typed, _) = cell();
        typed.create(&instance("i1"), &writer()).await.unwrap();
        typed.create(&instance("i2"), &writer()).await.unwrap();
        let cache = Cached::start(
            typed.clone(),
            raw.clone(),
            crate::prefix_for("cell-1", "instances"),
        );
        let (_, listed) = cache.all().await;
        let first = typed
            .get("projects/p1/instances/i1")
            .await
            .unwrap()
            .unwrap()
            .meta
            .revision;
        assert!(first < listed);
        assert_eq!(
            cache.subscribe_from(Some(first)).err(),
            Some(Refused::TooOld {
                from: first,
                floor: Some(listed),
            })
        );
    }

    #[test]
    fn history_is_bounded_and_the_floor_follows_it() {
        let mut state: State<()> = State::new();
        state.relisted(BTreeMap::new(), BTreeMap::new(), Revision(10));
        for r in 11..(11 + HISTORY as u64 + 5) {
            state.remember(&Event::Delete {
                key: key("i1"),
                revision: Revision(r),
            });
        }
        assert_eq!(state.recent.len(), HISTORY);
        assert_eq!(state.floor, Revision(15));
        assert_eq!(state.recent.front().unwrap().revision(), Revision(16));
    }

    /// #96. When the view's own watch ended it listed again and went on
    /// feeding the same subscribers, so whatever was written while it had no
    /// watch reached none of them and none of them knew.
    #[tokio::test]
    async fn a_view_that_lists_again_lets_its_subscribers_go() {
        let (rigged, typed, cache) = rigged_cell(false);
        cache.all().await;
        let mut events = cache.subscribe();

        rigged.cut();
        let closed = tokio::time::timeout(ARRIVES, events.recv())
            .await
            .expect("a subscriber was never told the view had a gap");
        assert!(closed.is_none(), "{closed:?}");

        // And the view itself carries on, from a fresh list.
        typed.create(&instance("i1"), &writer()).await.unwrap();
        let deadline = Instant::now() + ARRIVES;
        while cache.get("projects/p1/instances/i1").await.is_none() {
            assert!(
                Instant::now() < deadline,
                "the view stopped following the store"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[test]
    fn a_view_that_cannot_follow_the_store_for_too_long_stops_answering() {
        let mut state: State<()> = State::new();
        state.relisted(BTreeMap::new(), BTreeMap::new(), Revision(1));
        assert_eq!(state.current(), Ok(()));
        state.stale_since = Some(Instant::now());
        assert_eq!(state.current(), Ok(()), "refused at the first hiccup");
        state.stale_since = Some(
            Instant::now()
                .checked_sub(STALE_LIMIT + Duration::from_secs(1))
                .expect("a clock older than the limit"),
        );
        assert!(matches!(state.current(), Err(Refused::Unavailable(_))));
    }
}
