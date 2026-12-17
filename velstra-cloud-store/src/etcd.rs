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

/// A handle on one etcd cluster. Cheap to clone — the client multiplexes over
/// one connection, so a clone is another user of it rather than another socket.
#[derive(Clone)]
pub struct EtcdStore {
    client: Client,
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

fn options() -> Result<etcd_client::ConnectOptions> {
    // Deliberately **not** `with_timeout`: that applies per request, and a
    // watch is a request that is meant to last for hours. The deadline is
    // applied to the calls that should finish, in `bounded` below.
    let mut options = etcd_client::ConnectOptions::new()
        .with_connect_timeout(CONNECT_DEADLINE)
        // A dead peer that never sends a FIN leaves the connection looking
        // healthy for as long as the kernel is willing to wait. The pings are
        // what turn that into an error the caller can act on.
        .with_keep_alive(std::time::Duration::from_secs(15), CALL_DEADLINE)
        .with_keep_alive_while_idle(true);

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
        Err(_) => Err(StoreError::Backend(format!(
            "the store did not answer a {what} within {}s. Treated as a failure rather than \
             waited on: a call that never returns is how a leader that cannot renew its lease \
             fails to notice, and two leaders is the one state this platform cannot survive.",
            CALL_DEADLINE.as_secs()
        ))),
    }
}

/// Replay reads while the balanced channel removes an unavailable endpoint.
/// The caller's single CALL_DEADLINE bounds the whole retry sequence. Mutations
/// deliberately do not use this: a lost write response may already be committed.
async fn retry_read<T, F, Fut>(mut read: F) -> std::result::Result<T, etcd_client::Error>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = std::result::Result<T, etcd_client::Error>>,
{
    let mut delay = std::time::Duration::from_millis(100);
    loop {
        match read().await {
            Err(error) if transient_read_error(&error) => {
                tracing::warn!(error = %error, "retrying an unavailable etcd read");
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(std::time::Duration::from_secs(1));
            }
            result => return result,
        }
    }
}

fn transient_read_error(error: &etcd_client::Error) -> bool {
    match error {
        // gRPC's stable wire codes: DEADLINE_EXCEEDED = 4, UNAVAILABLE = 14.
        etcd_client::Error::GRpcStatus(status) => matches!(status.code() as i32, 4 | 14),
        etcd_client::Error::TransportError(_) => true,
        etcd_client::Error::IoError(error) => matches!(
            error.kind(),
            std::io::ErrorKind::ConnectionRefused
                | std::io::ErrorKind::ConnectionReset
                | std::io::ErrorKind::ConnectionAborted
                | std::io::ErrorKind::TimedOut
        ),
        _ => false,
    }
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
        let client = Client::connect(endpoints, Some(options()?))
            .await
            .map_err(backend)?;
        let store = Self {
            client,
            newest_seen: Arc::new(AtomicU64::new(0)),
        };
        store.revision().await?;
        Ok(store)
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
        bounded("get", async {
            let response = retry_read(|| {
                let mut kv = self.client.kv_client();
                async move { kv.get(key, None).await }
            })
            .await
            .map_err(backend)?;
            self.observe(response.header());
            response.kvs().first().map(entry).transpose()
        })
        .await
    }

    async fn list(&self, prefix: &str) -> Result<Vec<Entry>> {
        Ok(self.list_at(prefix).await?.0)
    }

    async fn list_at(&self, prefix: &str) -> Result<(Vec<Entry>, Revision)> {
        bounded("list", async {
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
            let kv = self.client.kv_client();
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
                let response = retry_read(|| {
                    let mut client = kv.clone();
                    let start = start.clone();
                    let options = options.clone();
                    async move { client.get(start, Some(options)).await }
                })
                .await
                .map_err(backend)?;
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
        bounded("list", async {
            // One range request, bounded by the caller's limit — the point of the
            // whole exercise. `list` above loops because it must return everything;
            // here the ceiling is the answer, so there is nothing to loop over.
            //
            // No `with_revision`: see the trait's note on what paging promises. A
            // revision held across client round trips is one etcd may compact
            // underneath the caller, and the price of that promise is answering
            // `410 Gone` to somebody whose token merely got old.
            let kv = self.client.kv_client();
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
            let response = retry_read(|| {
                let mut client = kv.clone();
                let start = start.clone();
                let options = options.clone();
                async move { client.get(start, Some(options)).await }
            })
            .await
            .map_err(backend)?;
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
            let mut kv = self.client.kv_client();
            let compare = match expect {
                Expect::Any => {
                    let response = kv.put(key, value, None).await.map_err(backend)?;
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
            let response = kv.txn(txn).await.map_err(backend)?;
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
                .client
                .kv_client()
                .txn(Txn::new().when(checks).and_then(writes).or_else(reads))
                .await
                .map_err(backend)?;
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
            let response = self.client.kv_client().txn(txn).await.map_err(backend)?;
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
        let mut watch = self.client.watch_client();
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
            let Ok(mut stream) = watch.watch(prefix, Some(options)).await else {
                return;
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
        let mut maintenance = self.client.maintenance_client();
        let open = async move {
            maintenance
                .snapshot()
                .await
                .map(EtcdSnapshot)
                .map_err(backend)
        };
        crate::snapshot::write_snapshot(dir, open, crate::snapshot::DEADLINES)
            .await
            .map(Some)
    }

    async fn compact(&self, keep: Revision) -> Result<()> {
        bounded("compaction", async {
            match self.client.kv_client().compact(keep.0 as i64, None).await {
                Ok(_) => Ok(()),
                // Somebody — another API replica, an operator's etcdctl — got
                // there first. The history is gone either way, which is all this
                // asked for.
                Err(e) if e.to_string().contains("has been compacted") => Ok(()),
                Err(e) => Err(backend(e)),
            }
        })
        .await
    }

    async fn revision(&self) -> Result<Revision> {
        bounded("revision read", async {
            // An empty transaction is the cheapest thing that returns a header and
            // nothing else. It compares nothing and writes nothing, so it does not
            // move the revision it reports.
            let response = retry_read(|| {
                let mut kv = self.client.kv_client();
                async move { kv.txn(Txn::new()).await }
            })
            .await
            .map_err(backend)?;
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
mod retry_tests {
    use super::*;

    #[tokio::test]
    async fn read_recovers_after_transport_failure() {
        let mut attempts = 0;
        let result = retry_read(|| {
            attempts += 1;
            std::future::ready(if attempts == 1 {
                Err(etcd_client::Error::IoError(std::io::Error::from(
                    std::io::ErrorKind::ConnectionRefused,
                )))
            } else {
                Ok(42)
            })
        })
        .await
        .unwrap();
        assert_eq!(result, 42);
        assert_eq!(attempts, 2);
    }

    #[tokio::test]
    async fn invalid_read_is_not_retried() {
        let mut attempts = 0;
        let result = retry_read(|| {
            attempts += 1;
            std::future::ready(Err::<(), _>(etcd_client::Error::InvalidArgs(
                "bad range".into(),
            )))
        })
        .await;
        assert!(result.is_err());
        assert_eq!(attempts, 1);
    }

    #[tokio::test]
    async fn outage_respects_the_call_deadline() {
        let result = tokio::time::timeout(
            std::time::Duration::from_millis(150),
            retry_read(|| {
                std::future::ready(Err::<(), _>(etcd_client::Error::IoError(
                    std::io::Error::from(std::io::ErrorKind::ConnectionRefused),
                )))
            }),
        )
        .await;
        assert!(result.is_err());
    }
}
