//! What a request has already written when something in it fails.
//!
//! One request may be several writes: a guest brings its ports, a cell's first
//! network its subnet. A store that goes away in the middle fails the write it
//! was asked for, and that write was not carried out. The request was, in part,
//! and "send it again" makes the first half a second time.
//!
//! So the writes of a request are noted as they succeed, or as their answer is
//! lost, and the sentence for a failure is chosen by what is noted.

use std::{
    future::Future,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use async_trait::async_trait;
use tokio::sync::mpsc;
use velstra_cloud_model::{idempotency::IDEMPOTENCY_KIND, meta::Revision};
use velstra_cloud_store::{
    Admission, Entry, Event, Expect, Page, Result, Store, StoreError, parse_key,
};

use crate::core::KEPT_NAMES;

/// How many objects a sentence names before it says that there are more.
const NAMED: usize = 5;

/// The writes of one request.
#[derive(Default)]
struct Written {
    done: Vec<String>,
    /// Sent, and nobody saw the answer.
    unanswered: Vec<String>,
}

tokio::task_local! {
    static WRITTEN: Mutex<Written>;
}

/// Serve one request, and note what it writes.
pub async fn noting<F: Future>(request: F) -> F::Output {
    WRITTEN.scope(Mutex::default(), request).await
}

/// What became of the request so far.
pub(crate) enum SoFar {
    /// Nobody noted, so nobody can say.
    Unknown,
    Nothing,
    /// A sentence for what it wrote, and one for what it may have written.
    Some(String),
}

pub(crate) fn so_far() -> SoFar {
    let sentences = WRITTEN.try_with(|written| {
        let written = written.lock().expect("never poisoned");
        let parts = [
            ("This was written before", &written.done),
            ("This may have been written", &written.unanswered),
        ];
        let named = parts.into_iter().filter(|(_, names)| !names.is_empty());
        let named = named.map(|(what, names)| format!("{what}: {}.", list_of(names)));
        named.collect::<Vec<_>>().join(" ")
    });
    match sentences {
        Err(_) => SoFar::Unknown,
        Ok(nothing) if nothing.is_empty() => SoFar::Nothing,
        Ok(sentences) => SoFar::Some(sentences),
    }
}

fn list_of(names: &[String]) -> String {
    let named = names[..names.len().min(NAMED)].join(", ");
    match names.len().saturating_sub(NAMED) {
        0 => named,
        more => format!("{named} and {more} more"),
    }
}

/// How a caller is told about a write, or nothing when it is only the API's own
/// bookkeeping and no part of what was asked for.
fn told_as(key: &str) -> Option<String> {
    let (_, kind, name) = parse_key(key)?;
    match kind {
        IDEMPOTENCY_KIND | KEPT_NAMES | "audit" => None,
        // Kept under the digest of a secret, which is not for a sentence.
        "credentials" | "sessions" | "node-credentials" | "service-credentials" => {
            Some("a credential".into())
        }
        _ => Some(name.to_string()),
    }
}

/// Note what became of a write. One that was refused is not noted: it was not made.
fn note(key: &str, outcome: &Result<Revision>) {
    let is_done = match outcome {
        Ok(_) => true,
        Err(StoreError::Unavailable { may_be_done, .. }) if *may_be_done => false,
        Err(_) => return,
    };
    let Some(name) = told_as(key) else { return };
    // Outside of a request there is nobody to tell.
    let _ = WRITTEN.try_with(|written| {
        let mut written = written.lock().expect("never poisoned");
        if written.done.contains(&name) {
            return;
        }
        written.unanswered.retain(|n| *n != name);
        match is_done {
            true => written.done.push(name),
            false => written.unanswered.push(name),
        }
    });
}

/// The store, with every write that is or may be made noted for the request it is part of.
pub(crate) struct Noting(pub Arc<dyn Store>);

#[async_trait]
impl Store for Noting {
    async fn get(&self, key: &str) -> Result<Option<Entry>> {
        self.0.get(key).await
    }

    async fn list(&self, prefix: &str) -> Result<Vec<Entry>> {
        self.0.list(prefix).await
    }

    async fn list_at(&self, prefix: &str) -> Result<(Vec<Entry>, Revision)> {
        self.0.list_at(prefix).await
    }

    async fn list_page(&self, prefix: &str, after: Option<&str>, limit: usize) -> Result<Page> {
        self.0.list_page(prefix, after, limit).await
    }

    async fn put(&self, key: &str, value: Vec<u8>, expect: Expect) -> Result<Revision> {
        let outcome = self.0.put(key, value, expect).await;
        note(key, &outcome);
        outcome
    }

    async fn put_admitted(
        &self,
        key: &str,
        value: Vec<u8>,
        expect: Expect,
        admission: &Admission,
    ) -> Result<Revision> {
        let outcome = self.0.put_admitted(key, value, expect, admission).await;
        note(key, &outcome);
        outcome
    }

    async fn delete(&self, key: &str, expect: Expect) -> Result<Revision> {
        let outcome = self.0.delete(key, expect).await;
        note(key, &outcome);
        outcome
    }

    fn watch(&self, prefix: &str, from: Option<Revision>) -> mpsc::Receiver<Event> {
        self.0.watch(prefix, from)
    }

    async fn revision(&self) -> Result<Revision> {
        self.0.revision().await
    }

    async fn compact(&self, keep: Revision) -> Result<()> {
        self.0.compact(keep).await
    }

    async fn snapshot(&self, dir: &Path) -> Result<Option<PathBuf>> {
        self.0.snapshot(dir).await
    }
}
