//! The first administrator of a cell whose store goes away in the middle.

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};

use async_trait::async_trait;
use tokio::sync::{Notify, mpsc};
use velstra_cloud_api::sessions::IdentityStore;
use velstra_cloud_model::meta::Revision;
use velstra_cloud_store::{
    Admission, Entry, Event, Expect, MemoryStore, Page, Result, Store, StoreError,
};

/// A store that is gone after the first write, until it is back.
#[derive(Default)]
struct OneWrite {
    inner: MemoryStore,
    has_written: AtomicBool,
    is_back: AtomicBool,
}

impl OneWrite {
    fn write(&self) -> Result<()> {
        let is_first = !self.has_written.swap(true, Ordering::SeqCst);
        if is_first || self.is_back.load(Ordering::SeqCst) {
            return Ok(());
        }
        Err(StoreError::Unavailable {
            may_be_done: false,
            why: "refused".into(),
        })
    }
}

#[async_trait]
impl Store for OneWrite {
    async fn get(&self, key: &str) -> Result<Option<Entry>> {
        self.inner.get(key).await
    }
    async fn list(&self, prefix: &str) -> Result<Vec<Entry>> {
        self.inner.list(prefix).await
    }
    async fn list_at(&self, prefix: &str) -> Result<(Vec<Entry>, Revision)> {
        self.inner.list_at(prefix).await
    }
    async fn list_page(&self, prefix: &str, after: Option<&str>, limit: usize) -> Result<Page> {
        self.inner.list_page(prefix, after, limit).await
    }
    async fn put(&self, key: &str, value: Vec<u8>, expect: Expect) -> Result<Revision> {
        self.write()?;
        self.inner.put(key, value, expect).await
    }
    async fn put_admitted(
        &self,
        key: &str,
        value: Vec<u8>,
        expect: Expect,
        admission: &Admission,
    ) -> Result<Revision> {
        self.write()?;
        self.inner.put_admitted(key, value, expect, admission).await
    }
    async fn delete(&self, key: &str, expect: Expect) -> Result<Revision> {
        self.write()?;
        self.inner.delete(key, expect).await
    }
    fn watch(&self, prefix: &str, from: Option<Revision>) -> mpsc::Receiver<Event> {
        self.inner.watch(prefix, from)
    }
    async fn revision(&self) -> Result<Revision> {
        self.inner.revision().await
    }
}

/// A start that was cut off between the two writes is finished by the next one, with the
/// password that one was given.
#[tokio::test]
async fn a_bootstrap_that_was_cut_off_is_finished_by_the_next_start() {
    let store = Arc::new(OneWrite::default());
    let identity = IdentityStore::new(store.clone(), "r1", "cell-1");
    let first = "correct horse battery staple";
    assert!(identity.bootstrap_admin("root", first).await.is_err());
    assert!(identity.sign_in("root", first).await.is_err());

    store.is_back.store(true, Ordering::SeqCst);
    let second = "another passphrase altogether";
    assert!(identity.bootstrap_admin("root", second).await.unwrap());
    assert!(identity.sign_in("root", second).await.unwrap().cell_admin);
    assert!(identity.sign_in("root", first).await.is_err());
    assert!(!identity.bootstrap_admin("root", first).await.unwrap());
}

/// Which of two processes is served next, and which of them have ended.
struct Turns {
    order: Mutex<Vec<usize>>,
    has_ended: [AtomicBool; 2],
    moved_on: Notify,
}

impl Turns {
    async fn wait_for(&self, me: usize) {
        loop {
            let moved_on = self.moved_on.notified();
            {
                let mut order = self.order.lock().unwrap();
                order.retain(|who| !self.has_ended[*who].load(Ordering::SeqCst));
                if order.first().is_none_or(|who| *who == me) {
                    if !order.is_empty() {
                        order.remove(0);
                    }
                    self.moved_on.notify_waiters();
                    return;
                }
            }
            moved_on.await;
        }
    }
}

/// The store as one of the two processes has it.
struct InTurn {
    me: usize,
    turns: Arc<Turns>,
    inner: Arc<MemoryStore>,
}

#[async_trait]
impl Store for InTurn {
    async fn get(&self, key: &str) -> Result<Option<Entry>> {
        self.turns.wait_for(self.me).await;
        self.inner.get(key).await
    }
    async fn list(&self, prefix: &str) -> Result<Vec<Entry>> {
        self.turns.wait_for(self.me).await;
        self.inner.list(prefix).await
    }
    async fn list_at(&self, prefix: &str) -> Result<(Vec<Entry>, Revision)> {
        self.inner.list_at(prefix).await
    }
    async fn list_page(&self, prefix: &str, after: Option<&str>, limit: usize) -> Result<Page> {
        self.inner.list_page(prefix, after, limit).await
    }
    async fn put(&self, key: &str, value: Vec<u8>, expect: Expect) -> Result<Revision> {
        self.turns.wait_for(self.me).await;
        self.inner.put(key, value, expect).await
    }
    async fn put_admitted(
        &self,
        key: &str,
        value: Vec<u8>,
        expect: Expect,
        admission: &Admission,
    ) -> Result<Revision> {
        self.turns.wait_for(self.me).await;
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

const PASSWORD: &str = "correct horse battery staple";

async fn start(me: usize, turns: Arc<Turns>, inner: Arc<MemoryStore>) -> bool {
    let store = InTurn { me, turns, inner };
    let turns = store.turns.clone();
    let identity = IdentityStore::new(Arc::new(store), "r1", "cell-1");
    let made = identity.bootstrap_admin("root", PASSWORD).await;
    turns.has_ended[me].store(true, Ordering::SeqCst);
    turns.moved_on.notify_waiters();
    made.unwrap()
}

/// Of two processes that start at once, one makes the administrator. The password is that
/// administrator's, in whatever order the two look for one, store it and make the user.
#[tokio::test]
async fn two_starts_at_once_leave_an_administrator_who_can_sign_in() {
    const STEPS: u32 = 3;
    let orders = (0u32..1 << (2 * STEPS)).filter(|bits| bits.count_ones() == STEPS);
    for bits in orders {
        // Both have seen a cell without a user.
        let steps = (0..2 * STEPS).map(|step| (bits >> step & 1) as usize);
        let turns = Arc::new(Turns {
            order: Mutex::new([0, 1].into_iter().chain(steps).collect()),
            has_ended: Default::default(),
            moved_on: Notify::new(),
        });
        let order = turns.order.lock().unwrap().clone();
        let inner = Arc::new(MemoryStore::default());
        let (a, b) = tokio::join!(
            start(0, turns.clone(), inner.clone()),
            start(1, turns.clone(), inner.clone())
        );
        assert!(
            a != b,
            "{order:?}: made by the first {a}, by the second {b}"
        );
        let identity = IdentityStore::new(inner, "r1", "cell-1");
        let admin = identity.sign_in("root", PASSWORD).await;
        assert!(admin.is_ok_and(|a| a.cell_admin), "{order:?}");
    }
}
