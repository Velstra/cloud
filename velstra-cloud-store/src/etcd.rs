//! The same contract, on storage that outlives the process.
//!
//! Nothing here is a translation layer worth the name: the trait in this crate
//! was drawn around what etcd already does, so `Expect` is a transaction
//! compare, a revision is etcd's revision, and a watch from a revision is a
//! watch from a revision. The interesting code is all in the places where the
//! two backends could otherwise disagree — which errors a refused write
//! produces, where a watch starts when the caller says "now", and what happens
//! to a watcher that stops reading. Those are the parts a caller can feel, and
//! a caller must never be able to tell which backend it has.
//!
//! What is deliberately absent: leases. Nothing in this platform expires by
//! itself. A node that stops reporting is not a node whose objects should
//! vanish — a controller decides that, from a heartbeat it can see, and writes
//! the decision down. Keys that delete themselves would make that judgement
//! invisible.

use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

use async_trait::async_trait;
use etcd_client::{
    Certificate, Client, Compare, CompareOp, EventType, GetOptions, Identity, KeyValue,
    ResponseHeader, TlsOptions, Txn, TxnOp, TxnOpResponse, TxnResponse, WatchOptions,
};
use tokio::sync::mpsc;
use velstra_cloud_model::meta::Revision;

use crate::{Entry, Event, Expect, Page, Result, Store, StoreError, WATCH_QUEUE};

mod members;
use members::Members;

/// A handle on one etcd cluster. Cheap to clone — the client multiplexes over
/// one connection per member, so a clone is another user of those rather than
/// another socket.
#[derive(Clone)]
pub struct EtcdStore {
    members: Members,
    /// The newest revision this handle has been told about by any response.
    ///
    /// It exists for one reason: [`Store::watch`] is synchronous but etcd's is
    /// not, so between `watch()` returning and the server accepting the stream
    /// there is a window in which writes would be missed. A watch that says
    /// "from now" therefore starts from the newest revision this handle has
    /// actually seen, which closes the window. The cost is that another
    /// process's writes in that gap are replayed rather than skipped — and
    /// replaying is free here, because every reader in this platform is
    /// level-triggered and idempotent, while missing a write is not.
    newest_seen: Arc<AtomicU64>,
}

/// How long any one call to the store may take before it is a failure.
///
/// Generous for a healthy cluster — a write that has to reach a quorum on
/// spinning disks is milliseconds, not seconds — and it is not there for the
/// slow case. It is there for the case that has no answer at all: a
/// blackholed partition, where the packets leave and nothing ever comes back.
/// Without a deadline such a call hangs for ever, and the caller with it.
///
/// That is not an abstract worry here. The leader's whole safety argument is
/// that a leader which cannot renew its lease within one lease period stands
/// down, so the challenger can take over without two of them running at once.
/// Standing down requires *noticing*, and a renewal that hangs is never
/// refused — so the old leader kept believing it led while the new one
/// started. Two controllers reconciling one cell is the single state this
/// platform's whole design cannot survive.
const CALL_DEADLINE: std::time::Duration = std::time::Duration::from_secs(10);

/// And how long the first connection may take. Shorter than a call: a process
/// that cannot reach the store at startup should say so and be restarted, not
/// sit silently in a connect.
const CONNECT_DEADLINE: std::time::Duration = std::time::Duration::from_secs(5);

/// How long an open connection may be quiet before it is asked for a sign of
/// life, and how long the answer may take.
///
/// What notices a member behind a pulled cable for the calls that are meant to
/// stay open, the watches: nine seconds at most, inside the fifteen of a
/// controller's lease. Calls that should finish find out sooner, see
/// [`members`]. Not shorter, because etcd closes the connection of a client that
/// asks more often than every five seconds (`--grpc-keepalive-min-time`); one
/// second on top keeps a delayed packet from looking like that. The answer comes
/// from etcd's transport and waits for neither its disk nor its quorum, so three
/// seconds is a long time for a member that is only busy.
const QUIET_FOR: std::time::Duration = std::time::Duration::from_secs(6);
const SIGN_OF_LIFE: std::time::Duration = std::time::Duration::from_secs(3);

/// The address a member's certificate has to name, where the URL alone does not
/// say it: IPv6 is in brackets there, and the TLS library takes those as a part
/// of the name.
fn certificate_name(endpoint: &str) -> Option<&str> {
    let host = endpoint
        .split_once("://")
        .map_or(endpoint, |(_, rest)| rest);
    let (address, _) = host.strip_prefix('[')?.split_once(']')?;
    Some(address)
}

/// How to connect to the member at `endpoint`.
fn options(endpoint: &str) -> Result<etcd_client::ConnectOptions> {
    // Deliberately **not** `with_timeout`: that applies per request, and a
    // watch is a request that is meant to last for hours. The deadline is
    // applied to the calls that should finish, in `bounded` below.
    let mut options = etcd_client::ConnectOptions::new()
        .with_connect_timeout(CONNECT_DEADLINE)
        // A dead peer that never sends a FIN leaves the connection looking
        // healthy for as long as the kernel is willing to wait. The pings are
        // what turn that into an error the caller can act on.
        .with_keep_alive(QUIET_FOR, SIGN_OF_LIFE)
        // Not while nothing is asked of it: etcd counts that against a client
        // too, and a connection nobody waits on can stay broken until somebody
        // does.
        .with_keep_alive_while_idle(false)
        // A member that is cut off from the others refuses at once and ends its
        // watches. Without this it takes a write it can never commit, and its
        // watches go quiet, which looks like a cell where nothing happens.
        .with_require_leader(true);

    let ca = std::env::var_os("VELSTRA_STORE_CA");
    let cert = std::env::var_os("VELSTRA_STORE_CERT");
    let key = std::env::var_os("VELSTRA_STORE_KEY");
    if cert.is_some() != key.is_some() {
        return Err(StoreError::Backend(
            "VELSTRA_STORE_CERT and VELSTRA_STORE_KEY must be set together".into(),
        ));
    }
    if let Some(path) = ca {
        let pem = std::fs::read(&path).map_err(|e| {
            StoreError::Backend(format!(
                "the store CA {} could not be read: {e}",
                std::path::Path::new(&path).display()
            ))
        })?;
        let mut tls = TlsOptions::new().ca_certificate(Certificate::from_pem(pem));
        if let Some(name) = certificate_name(endpoint) {
            tls = tls.domain_name(name);
        }
        if let (Some(cert), Some(key)) = (cert, key) {
            let cert_pem = std::fs::read(&cert).map_err(|e| {
                StoreError::Backend(format!(
                    "the store client certificate {} could not be read: {e}",
                    std::path::Path::new(&cert).display()
                ))
            })?;
            let key_pem = std::fs::read(&key).map_err(|e| {
                StoreError::Backend(format!(
                    "the store client key {} could not be read: {e}",
                    std::path::Path::new(&key).display()
                ))
            })?;
            tls = tls.identity(Identity::from_pem(cert_pem, key_pem));
        }
        options = options.with_tls(tls);
    } else if cert.is_some() {
        return Err(StoreError::Backend(
            "VELSTRA_STORE_CERT and VELSTRA_STORE_KEY require VELSTRA_STORE_CA".into(),
        ));
    }
    Ok(options)
}

/// Run one store call under [`CALL_DEADLINE`].
///
/// Wrapped per call rather than set on the connection, because a watch is a
/// call too and it is meant to last for hours; a connection-wide deadline
/// would sever every watch in the cell every ten seconds.
async fn bounded<T>(what: &str, call: impl std::future::Future<Output = Result<T>>) -> Result<T> {
    match tokio::time::timeout(CALL_DEADLINE, call).await {
        Ok(answer) => answer,
        // Treated as a failure rather than waited on: a call that never returns
        // is how a leader that cannot renew its lease fails to notice.
        Err(_) => Err(StoreError::Unavailable {
            may_be_done: true,
            why: format!(
                "the store did not answer a {what} within {}s",
                CALL_DEADLINE.as_secs()
            ),
        }),
    }
}

/// The same for a call that changes nothing. Whether it was made is then nobody's
/// question, and "the change may have been made" would send its caller looking.
async fn unchanging<T>(
    what: &str,
    call: impl std::future::Future<Output = Result<T>>,
) -> Result<T> {
    bounded(what, call).await.map_err(|error| match error {
        StoreError::Unavailable { why, .. } => StoreError::Unavailable {
            may_be_done: false,
            why,
        },
        other => other,
    })
}

impl EtcdStore {
    /// Connect and learn where the store currently is.
    ///
    /// The revision read is not a health check dressed up as a read: it seeds
    /// the watermark above, so a handle that watches before it has done
    /// anything else still starts from a defensible point rather than from
    /// zero — which would replay the entire history — or from "now", which
    /// would race.
    pub async fn connect<E: AsRef<str>, S: AsRef<[E]>>(endpoints: S) -> Result<Self> {
        let mut clients = Vec::new();
        for endpoint in endpoints.as_ref() {
            // Opens nothing yet; the first call to a member does.
            let endpoint = endpoint.as_ref();
            let client = Client::connect([endpoint], Some(options(endpoint)?))
                .await
                .map_err(backend)?;
            clients.push(client);
        }
        if clients.is_empty() {
            return Err(StoreError::Backend("no store endpoint was given".into()));
        }
        let store = Self {
            members: Members::new(clients),
            newest_seen: Arc::new(AtomicU64::new(0)),
        };
        store.revision().await?;
        Ok(store)
    }

    /// Commit one transaction, at most once.
    ///
    /// Not repeated when its answer was lost, although every one of them has a
    /// compare that would stop a second commit. It would stop it by failing, and
    /// the caller would be told that somebody else wrote what it wrote itself.
    async fn write(&self, txn: Txn) -> Result<TxnResponse> {
        let response = self
            .members
            .once(|client| {
                let txn = txn.clone();
                async move { client.kv_client().txn(txn).await }
            })
            .await?;
        Ok(response)
    }

    /// Record a revision seen in a response and hand it back as a `Revision`.
    fn observe(&self, header: Option<&ResponseHeader>) -> Revision {
        let revision = header.map(|h| h.revision()).unwrap_or_default().max(0) as u64;
        self.newest_seen.fetch_max(revision, Ordering::Relaxed);
        Revision(revision)
    }
}

#[async_trait]
impl Store for EtcdStore {
    async fn get(&self, key: &str) -> Result<Option<Entry>> {
        unchanging("get", async {
            let response = self
                .members
                .repeatable(|client| async move { client.kv_client().get(key, None).await })
                .await?;
            self.observe(response.header());
            response.kvs().first().map(entry).transpose()
        })
        .await
    }

    async fn list(&self, prefix: &str) -> Result<Vec<Entry>> {
        Ok(self.list_at(prefix).await?.0)
    }

    async fn list_at(&self, prefix: &str) -> Result<(Vec<Entry>, Revision)> {
        unchanging("list", async {
            // etcd answers a range in one message and a message has a size ceiling,
            // so a collection large enough to reach it has to be read in pages.
            // Every page after the first is pinned to the revision the first was
            // read at: without that, a write landing between two pages would show
            // one object twice or hide another, and a controller that lists in
            // order to reconcile would be acting on a collection that never
            // existed.
            //
            // Key order is what makes this work at all, and it is the same order on
            // both backends: etcd compares keys as bytes, which is how Rust orders
            // the `String` keys the memory store holds.
            let end = range_end(prefix);
            let mut start = prefix.as_bytes().to_vec();
            let mut pinned: Option<i64> = None;
            let mut entries = Vec::new();
            loop {
                let mut options = GetOptions::new()
                    .with_range(end.clone())
                    .with_limit(LIST_PAGE);
                if let Some(revision) = pinned {
                    options = options.with_revision(revision);
                }
                let response = self
                    .members
                    .repeatable(|client| {
                        let (start, options) = (start.clone(), options.clone());
                        async move { client.kv_client().get(start, Some(options)).await }
                    })
                    .await?;
                let revision = self.observe(response.header());
                // The first page's revision is the one the whole read is
                // pinned to, so it is the revision the list was taken at.
                let at = *pinned.get_or_insert(revision.0 as i64);
                for kv in response.kvs() {
                    entries.push(entry(kv)?);
                }
                if !response.more() {
                    return Ok((entries, Revision(at.max(0) as u64)));
                }
                let Some(last) = entries.last() else {
                    return Err(StoreError::Backend(
                        "etcd reported more of a range after returning none of it".to_string(),
                    ));
                };
                // The next page starts at the key just past the last one seen.
                start = last.key.as_bytes().to_vec();
                start.push(0);
            }
        })
        .await
    }

    async fn list_page(&self, prefix: &str, after: Option<&str>, limit: usize) -> Result<Page> {
        unchanging("list", async {
            // One range request, bounded by the caller's limit — the point of the
            // whole exercise. `list` above loops because it must return everything;
            // here the ceiling is the answer, so there is nothing to loop over.
            //
            // No `with_revision`: see the trait's note on what paging promises. A
            // revision held across client round trips is one etcd may compact
            // underneath the caller, and the price of that promise is answering
            // `410 Gone` to somebody whose token merely got old.
            let start = match after {
                // Strictly after: the resume key is the last one already delivered,
                // and etcd ranges are inclusive at the start. Appending the zero byte
                // is the successor of a key under byte-wise comparison, which is the
                // ordering etcd uses.
                Some(after) => {
                    let mut start = after.as_bytes().to_vec();
                    start.push(0);
                    start
                }
                None => prefix.as_bytes().to_vec(),
            };
            let options = GetOptions::new()
                .with_range(range_end(prefix))
                .with_limit(limit as i64);
            let response = self
                .members
                .repeatable(|client| {
                    let (start, options) = (start.clone(), options.clone());
                    async move { client.kv_client().get(start, Some(options)).await }
                })
                .await?;
            self.observe(response.header());
            let entries = response
                .kvs()
                .iter()
                .map(entry)
                .collect::<Result<Vec<_>>>()?;
            Ok(Page {
                entries,
                more: response.more(),
            })
        })
        .await
    }

    async fn put(&self, key: &str, value: Vec<u8>, expect: Expect) -> Result<Revision> {
        bounded("write", async {
            let compare = match expect {
                Expect::Any => {
                    let response = self
                        .members
                        .once(|client| {
                            let value = value.clone();
                            async move { client.kv_client().put(key, value, None).await }
                        })
                        .await?;
                    return Ok(self.observe(response.header()));
                }
                // A key that has never existed has a create revision of zero. That
                // is etcd's way of spelling "absent", and it is why a create needs
                // no read of its own.
                Expect::Absent => Compare::create_revision(key, CompareOp::Equal, 0),
                Expect::Revision(want) => {
                    Compare::mod_revision(key, CompareOp::Equal, want.0 as i64)
                }
            };
            // The `or_else` read is what makes a refusal informative, and it has to
            // be in the same transaction: a follow-up read would report whatever
            // the key looks like by then, not the state the compare actually lost
            // to.
            let txn = Txn::new()
                .when([compare])
                .and_then([TxnOp::put(key, value, None)])
                .or_else([TxnOp::get(key, None)]);
            let response = self.write(txn).await?;
            let revision = self.observe(response.header());
            if response.succeeded() {
                return Ok(revision);
            }
            Err(match (expect, found(&response)) {
                // The create compare only fails one way, and this is it.
                (Expect::Absent, _) => StoreError::Exists {
                    key: key.to_string(),
                },
                // A key that is gone reads as revision zero rather than as a
                // separate error, because to a writer holding a stale copy the
                // situation is the same one: what you have is not what is there.
                (Expect::Revision(expected), actual) => StoreError::Conflict {
                    key: key.to_string(),
                    expected,
                    actual: actual.unwrap_or(Revision(0)),
                },
                (Expect::Any, _) => StoreError::Backend(format!(
                    "an unconditional put of {key} was refused by a compare it never made"
                )),
            })
        })
        .await
    }

    async fn put_admitted(
        &self,
        key: &str,
        value: Vec<u8>,
        expect: Expect,
        admission: &crate::Admission,
    ) -> Result<Revision> {
        bounded("admission", async {
            let markers = admission.markers();
            // Every watermark compared and every one advanced, with the write,
            // in one transaction: a commit answerable to two inventories that
            // checked only one of them would be admitted against the other's
            // stale copy.
            let mut checks: Vec<Compare> = markers
                .iter()
                .map(|m| {
                    Compare::mod_revision(m.key.clone(), CompareOp::Equal, m.revision.0 as i64)
                })
                .collect();
            match expect {
                Expect::Any => {}
                Expect::Absent => checks.push(Compare::create_revision(key, CompareOp::Equal, 0)),
                Expect::Revision(rev) => {
                    checks.push(Compare::mod_revision(key, CompareOp::Equal, rev.0 as i64))
                }
            }
            let mut writes = vec![TxnOp::put(key, value, None)];
            writes.extend(
                markers
                    .iter()
                    .map(|m| TxnOp::put(m.key.clone(), Vec::<u8>::new(), None)),
            );
            let mut reads = vec![TxnOp::get(key, None)];
            reads.extend(markers.iter().map(|m| TxnOp::get(m.key.clone(), None)));
            let response = self
                .write(Txn::new().when(checks).and_then(writes).or_else(reads))
                .await?;
            let revision = self.observe(response.header());
            if response.succeeded() {
                return Ok(revision);
            }
            let ops = response.op_responses();
            let read_revision = |i: usize| match ops.get(i) {
                Some(TxnOpResponse::Get(get)) => get
                    .kvs()
                    .first()
                    .map(|kv| Revision(kv.mod_revision() as u64))
                    .unwrap_or(Revision(0)),
                _ => Revision(0),
            };
            for (i, marker) in markers.iter().enumerate() {
                let actual = read_revision(i + 1);
                if actual != marker.revision {
                    return Err(StoreError::Conflict {
                        key: marker.key.clone(),
                        expected: marker.revision,
                        actual,
                    });
                }
            }
            match expect {
                Expect::Absent => Err(StoreError::Exists { key: key.into() }),
                Expect::Revision(expected) => Err(StoreError::Conflict {
                    key: key.into(),
                    expected,
                    actual: read_revision(0),
                }),
                Expect::Any => Err(StoreError::Backend(
                    "an admitted write was refused with every watermark where it was read".into(),
                )),
            }
        })
        .await
    }

    async fn delete(&self, key: &str, expect: Expect) -> Result<Revision> {
        bounded("delete", async {
            let compare = match expect {
                Expect::Revision(want) => {
                    Compare::mod_revision(key, CompareOp::Equal, want.0 as i64)
                }
                // Existence is a condition even for an unconditional delete: a key
                // that is not there is `Missing`, not a quiet no-op that reports a
                // revision as if something happened. `Expect::Absent` lands here
                // too, and means the same as `Any` — it is not a sentence anyone
                // can finish about a delete, and the memory store ignores it in the
                // same place.
                _ => Compare::create_revision(key, CompareOp::Greater, 0),
            };
            let txn = Txn::new()
                .when([compare])
                .and_then([TxnOp::delete(key, None)])
                .or_else([TxnOp::get(key, None)]);
            let response = self.write(txn).await?;
            let revision = self.observe(response.header());
            if response.succeeded() {
                return Ok(revision);
            }
            Err(match (expect, found(&response)) {
                // Gone beats stale, and the order matters: a caller that deleted
                // the same object twice should be told it is gone, not handed a
                // revision complaint it cannot act on. The memory store checks
                // existence first for the same reason.
                (_, None) => StoreError::Missing {
                    key: key.to_string(),
                },
                (Expect::Revision(expected), Some(actual)) => StoreError::Conflict {
                    key: key.to_string(),
                    expected,
                    actual,
                },
                (_, Some(_)) => StoreError::Backend(format!(
                    "an unconditional delete of {key} was refused while the key was present"
                )),
            })
        })
        .await
    }

    fn watch(&self, prefix: &str, from: Option<Revision>) -> mpsc::Receiver<Event> {
        let (tx, rx) = mpsc::channel(WATCH_QUEUE);
        // etcd's start revision includes the revision named; the trait's `from`
        // excludes it, because the caller listed *at* `from` and wants what
        // happened after. One `+ 1` here, and none anywhere a caller can reach.
        let start = from
            .map(|r| r.0)
            .unwrap_or_else(|| self.newest_seen.load(Ordering::Relaxed))
            .saturating_add(1);
        let members = self.members.clone();
        let prefix = prefix.to_string();
        let newest_seen = self.newest_seen.clone();
        tokio::spawn(async move {
            let options = WatchOptions::new()
                .with_prefix()
                .with_start_revision(start as i64);
            // Every early return below drops `tx`, which closes the channel.
            // That is the only signal this shape of API has: a receiver that
            // yields `None` means "you are on your own now, re-list" — which is
            // what a controller does on its resync anyway.
            //
            // Opened wherever a member takes it. One that ends because its member
            // went away is not opened again here: the caller's next watch is, and
            // by then another member is in use.
            let opened = members
                .repeatable(|client| {
                    let (prefix, options) = (prefix.clone(), options.clone());
                    async move { client.watch_client().watch(prefix, Some(options)).await }
                })
                .await;
            let mut stream = match opened {
                Ok(stream) => stream,
                Err(error) => {
                    tracing::warn!(%error, %prefix, "cannot watch the store");
                    return;
                }
            };
            while let Ok(Some(response)) = stream.message().await {
                if let Some(header) = response.header() {
                    newest_seen.fetch_max(header.revision().max(0) as u64, Ordering::Relaxed);
                }
                // A cancelled watch is usually a compacted one: the events this
                // watcher wanted are gone and no amount of waiting brings them
                // back. `StoreError::Compacted` cannot travel down a plain
                // receiver, so the channel closes instead and the caller
                // re-lists — the same recovery, arrived at without an error
                // type the signature has no room for.
                if response.canceled() {
                    return;
                }
                for event in response.events() {
                    let Some(kv) = event.kv() else { continue };
                    let Ok(key) = key_string(kv.key()) else {
                        // Not a key this crate wrote, and not one it can name.
                        continue;
                    };
                    let revision = Revision(kv.mod_revision().max(0) as u64);
                    let mapped = match event.event_type() {
                        EventType::Put => Event::Put(Entry {
                            key,
                            value: kv.value().to_vec(),
                            revision,
                        }),
                        EventType::Delete => Event::Delete { key, revision },
                    };
                    // Full or gone, the answer is the same and it is the memory
                    // store's answer: drop the watcher. Unbounded memory in the
                    // process that holds all the state is worse than a
                    // controller that has to re-list.
                    if tx.try_send(mapped).is_err() {
                        return;
                    }
                }
            }
        });
        rx
    }

    async fn snapshot(&self, dir: &std::path::Path) -> Result<Option<std::path::PathBuf>> {
        // Not under `bounded`: a snapshot is the whole keyspace and legitimately
        // takes longer than one call may. Its own deadlines bound the wait for
        // every chunk and the whole write, and dropping the stream on either
        // cancels the call on the server.
        let open = async move {
            let stream = self
                .members
                .repeatable(|client| async move { client.maintenance_client().snapshot().await })
                .await?;
            Ok(EtcdSnapshot(stream))
        };
        crate::snapshot::write_snapshot(dir, open, crate::snapshot::DEADLINES)
            .await
            .map(Some)
    }

    async fn compact(&self, keep: Revision) -> Result<()> {
        unchanging("compaction", async {
            let compacted = self
                .members
                .repeatable(|client| async move {
                    client.kv_client().compact(keep.0 as i64, None).await
                })
                .await;
            match compacted {
                Ok(_) => Ok(()),
                // Somebody — another API replica, an operator's etcdctl, or this
                // very call before its answer was lost — got there first. The
                // history is gone either way, which is all this asked for.
                Err(e) if e.to_string().contains("has been compacted") => Ok(()),
                Err(e) => Err(e.into()),
            }
        })
        .await
    }

    async fn revision(&self) -> Result<Revision> {
        unchanging("revision read", async {
            // An empty transaction is the cheapest thing that returns a header and
            // nothing else. It compares nothing and writes nothing, so it does not
            // move the revision it reports.
            let response = self
                .members
                .repeatable(|client| async move { client.kv_client().txn(Txn::new()).await })
                .await?;
            Ok(self.observe(response.header()))
        })
        .await
    }
}

/// etcd's snapshot stream, as the chunks [`crate::snapshot::write_snapshot`]
/// writes.
struct EtcdSnapshot(etcd_client::SnapshotStreaming);

#[async_trait]
impl crate::snapshot::Chunks for EtcdSnapshot {
    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>> {
        Ok(self
            .0
            .message()
            .await
            .map_err(backend)?
            .map(|chunk| chunk.blob().to_vec()))
    }
}

/// How many objects a `list` asks for at a time. Small enough that a page of
/// ordinary resources is nowhere near etcd's message ceiling, large enough that
/// a collection anyone has today is one round trip.
const LIST_PAGE: i64 = 1024;

/// Where a prefix scan stops: the prefix with its last byte stepped up by one,
/// which is the first key that is no longer under it. An all-`0xff` prefix has
/// no successor, and neither does an empty one — both mean "to the end", which
/// etcd spells as the zero byte.
fn range_end(prefix: &str) -> Vec<u8> {
    let mut end = prefix.as_bytes().to_vec();
    while let Some(last) = end.pop() {
        if last < 0xff {
            end.push(last + 1);
            return end;
        }
    }
    vec![0]
}

/// The revision of the key as the failed transaction saw it, or `None` if it
/// was not there.
fn found(response: &TxnResponse) -> Option<Revision> {
    response.op_responses().into_iter().find_map(|op| match op {
        TxnOpResponse::Get(get) => get
            .kvs()
            .first()
            .map(|kv| Revision(kv.mod_revision().max(0) as u64)),
        _ => None,
    })
}

fn entry(kv: &KeyValue) -> Result<Entry> {
    Ok(Entry {
        key: key_string(kv.key())?,
        value: kv.value().to_vec(),
        // The revision of an object is when it last changed, not when the
        // cluster last did anything: `mod_revision`, never the header.
        revision: Revision(kv.mod_revision().max(0) as u64),
    })
}

/// Keys are `String` in this crate and bytes in etcd. Everything written
/// through `key_for` is UTF-8, so anything else came from another writer
/// sharing the cluster — better named in an error than quietly mangled into a
/// key no caller can act on.
fn key_string(bytes: &[u8]) -> Result<String> {
    String::from_utf8(bytes.to_vec())
        .map_err(|e| StoreError::Backend(format!("etcd holds a key that is not utf-8: {e}")))
}

fn backend(e: etcd_client::Error) -> StoreError {
    StoreError::Backend(e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_ipv6_member_is_verified_by_its_address() {
        for (endpoint, name) in [
            ("https://[fd00::11]:2379", Some("fd00::11")),
            ("[fd00::11]:2379", Some("fd00::11")),
            ("https://10.0.0.11:2379", None),
            ("https://cp1.example.net:2379", None),
            ("127.0.0.1:2379", None),
        ] {
            assert_eq!(certificate_name(endpoint), name, "{endpoint}");
        }
    }

    #[tokio::test]
    async fn only_a_change_can_have_been_made() {
        let lost = || async {
            Err::<(), _>(StoreError::Unavailable {
                may_be_done: true,
                why: "the member stopped answering".into(),
            })
        };
        let of_a_write = bounded("write", lost()).await.unwrap_err();
        assert!(of_a_write.to_string().contains("may have been made"));
        let of_a_read = unchanging("get", lost()).await.unwrap_err();
        assert!(!of_a_read.to_string().contains("may have been made"));
        assert!(of_a_read.to_string().contains("stopped answering"));
    }
}
