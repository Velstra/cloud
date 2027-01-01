//! Stores for tests that need an interleaving the memory store will not give
//! them on its own.

use std::sync::{Arc, Mutex};

use tokio::sync::{mpsc, oneshot};
use velstra_cloud_model::{
    access::Writer,
    meta::{Meta, Placement, ResourceName, Revision},
    resources::{Port, PortSpec, PortStatus, Resource},
};
use velstra_cloud_store::{
    Admission, Entry, Event, Expect, Page, Result, Store, StoreError, TypedStore,
};

use crate::{address::AddressController, runner::Reconciler, status::StatusWriter};

/// Parks the first reader of one prefix until the test lets it go.
///
/// Two allocators run with `join!` never race: the memory store does not
/// yield, so the first finishes before the second starts. This holds the first
/// one *after* it has counted what is taken — its last read before it writes —
/// while the test runs a second one to completion, which is the interleaving
/// two controller replicas, or a controller and the API, produce in a real cell.
pub(crate) struct Held {
    inner: Arc<dyn Store>,
    prefix: String,
    reached: Mutex<Option<oneshot::Sender<()>>>,
    release: Mutex<Option<oneshot::Receiver<()>>>,
}

impl Held {
    /// The store, the signal that the first reader of `prefix` is parked, and
    /// the switch that lets it continue. Dropped instead, that read fails. Only the
    /// first reader is held.
    pub(crate) fn over(
        inner: Arc<dyn Store>,
        prefix: String,
    ) -> (Arc<Self>, oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (reached_tx, reached_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();
        let held = Arc::new(Self {
            inner,
            prefix,
            reached: Mutex::new(Some(reached_tx)),
            release: Mutex::new(Some(release_rx)),
        });
        (held, reached_rx, release_tx)
    }
}

#[async_trait::async_trait]
impl Store for Held {
    async fn get(&self, key: &str) -> Result<Option<Entry>> {
        self.inner.get(key).await
    }

    async fn list(&self, prefix: &str) -> Result<Vec<Entry>> {
        if prefix == self.prefix {
            let reached = self.reached.lock().unwrap().take();
            if let Some(reached) = reached {
                let release = self.release.lock().unwrap().take();
                let _ = reached.send(());
                if let Some(release) = release
                    && release.await.is_err()
                {
                    let (may_be_done, why) = (false, "no answer".into());
                    return Err(StoreError::Unavailable { may_be_done, why });
                }
            }
        }
        self.inner.list(prefix).await
    }

    async fn list_at(&self, prefix: &str) -> Result<(Vec<Entry>, Revision)> {
        self.inner.list_at(prefix).await
    }

    async fn list_page(&self, prefix: &str, after: Option<&str>, limit: usize) -> Result<Page> {
        self.inner.list_page(prefix, after, limit).await
    }

    async fn put(&self, key: &str, value: Vec<u8>, expect: Expect) -> Result<Revision> {
        self.inner.put(key, value, expect).await
    }

    async fn put_admitted(
        &self,
        key: &str,
        value: Vec<u8>,
        expect: Expect,
        admission: &Admission,
    ) -> Result<Revision> {
        self.inner.put_admitted(key, value, expect, admission).await
    }

    async fn delete(&self, key: &str, expect: Expect) -> Result<Revision> {
        self.inner.delete(key, expect).await
    }

    fn watch(&self, prefix: &str, from: Option<Revision>) -> mpsc::Receiver<Event> {
        self.inner.watch(prefix, from)
    }

    async fn revision(&self) -> Result<Revision> {
        self.inner.revision().await
    }
}

/// Lets a test decide who of several goes next: before every read of an object and every
/// write of one, whoever asked for it waits to be polled once more.
pub(crate) struct Stepwise(pub(crate) Arc<dyn Store>);

#[async_trait::async_trait]
impl Store for Stepwise {
    async fn get(&self, key: &str) -> Result<Option<Entry>> {
        tokio::task::yield_now().await;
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
        tokio::task::yield_now().await;
        self.0.put(key, value, expect).await
    }

    async fn delete(&self, key: &str, expect: Expect) -> Result<Revision> {
        tokio::task::yield_now().await;
        self.0.delete(key, expect).await
    }

    fn watch(&self, prefix: &str, from: Option<Revision>) -> mpsc::Receiver<Event> {
        self.0.watch(prefix, from)
    }

    async fn revision(&self) -> Result<Revision> {
        self.0.revision().await
    }
}

/// A new port with no address on `subnet`, given one by the address controller
/// — the other allocator over the same range, for a test of one that is not.
/// Returns the port as it is stored afterwards.
pub(crate) async fn addressed_port(
    raw: Arc<dyn Store>,
    cell: &str,
    subnet: &str,
    name: &str,
) -> Port {
    let ports = TypedStore::new(raw.clone(), cell, "ports");
    let port = Resource::new(
        Meta::new(
            ResourceName::parse(name).unwrap(),
            Placement::new("eu-central", cell),
        ),
        PortSpec {
            network: "projects/p1/networks/n1".into(),
            subnet: subnet.into(),
            ..Default::default()
        },
        PortStatus::default(),
    );
    ports
        .create(&port, &Writer::controller("address"))
        .await
        .unwrap();
    let port = ports.get(name).await.unwrap().unwrap();
    AddressController::new(
        ports.clone(),
        TypedStore::new(raw.clone(), cell, "subnets"),
        TypedStore::new(raw.clone(), cell, "floatingips"),
        TypedStore::new(raw.clone(), cell, "load-balancers"),
        StatusWriter::new(raw, cell, "ports", "address"),
        cell,
    )
    .reconcile(name, Some(&port))
    .await
    .unwrap();
    ports.get(name).await.unwrap().unwrap()
}
