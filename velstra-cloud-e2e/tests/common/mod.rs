//! What the tests that run several nodes against one store have in common.

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};

use velstra_cloud_model::meta::Revision;
use velstra_cloud_store::{Entry, Event, Expect, Page, Store, StoreError};

/// One node's connection to the cell.
pub struct Line {
    pub inner: Arc<dyn Store>,
    pub cut: AtomicBool,
    /// The cell answers and takes nothing.
    pub refuses: AtomicBool,
    /// The cell hears the node, and answers no list.
    pub lists_nothing: AtomicBool,
    /// How many answers a list of the guests is behind. The API answers lists
    /// from a copy that may be old, and single objects never.
    pub behind: AtomicUsize,
    answered: Mutex<Vec<Vec<Entry>>>,
}

impl Line {
    pub fn to(store: &Arc<dyn Store>) -> Self {
        Self {
            inner: store.clone(),
            cut: AtomicBool::new(false),
            refuses: AtomicBool::new(false),
            lists_nothing: AtomicBool::new(false),
            behind: AtomicUsize::new(0),
            answered: Mutex::default(),
        }
    }

    /// Forget earlier answers: the next one is true.
    pub fn catch_up(&self) {
        self.answered.lock().unwrap().clear();
    }

    fn takes(&self) -> Result<(), StoreError> {
        self.up()?;
        if self.refuses.load(Ordering::SeqCst) {
            return Err(StoreError::Backend("not now".into()));
        }
        Ok(())
    }

    fn up(&self) -> Result<(), StoreError> {
        if self.cut.load(Ordering::SeqCst) {
            return Err(StoreError::Backend("no route to the cell".into()));
        }
        Ok(())
    }

    fn lists(&self) -> Result<(), StoreError> {
        self.up()?;
        if self.lists_nothing.load(Ordering::SeqCst) {
            return Err(StoreError::Backend("too busy for a list".into()));
        }
        Ok(())
    }

    async fn guests_as_they_were(&self, prefix: &str) -> Result<Option<Vec<Entry>>, StoreError> {
        if !prefix.contains("/instances/") {
            return Ok(None);
        }
        let behind = self.behind.load(Ordering::SeqCst);
        if behind == 0 {
            self.catch_up();
            return Ok(None);
        }
        let now = self.inner.list(prefix).await?;
        let mut answered = self.answered.lock().unwrap();
        answered.push(now);
        let from = answered.len().saturating_sub(1 + behind);
        Ok(Some(answered[from].clone()))
    }
}

#[async_trait::async_trait]
impl Store for Line {
    async fn get(&self, key: &str) -> Result<Option<Entry>, StoreError> {
        self.up()?;
        self.inner.get(key).await
    }
    async fn list(&self, prefix: &str) -> Result<Vec<Entry>, StoreError> {
        self.lists()?;
        if let Some(old) = self.guests_as_they_were(prefix).await? {
            return Ok(old);
        }
        self.inner.list(prefix).await
    }
    async fn list_at(&self, prefix: &str) -> Result<(Vec<Entry>, Revision), StoreError> {
        self.lists()?;
        if let Some(old) = self.guests_as_they_were(prefix).await? {
            return Ok((old, self.inner.revision().await?));
        }
        self.inner.list_at(prefix).await
    }
    async fn list_page(
        &self,
        prefix: &str,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Page, StoreError> {
        self.lists()?;
        self.inner.list_page(prefix, after, limit).await
    }
    async fn put(&self, key: &str, value: Vec<u8>, expect: Expect) -> Result<Revision, StoreError> {
        self.takes()?;
        self.inner.put(key, value, expect).await
    }
    async fn delete(&self, key: &str, expect: Expect) -> Result<Revision, StoreError> {
        self.takes()?;
        self.inner.delete(key, expect).await
    }
    fn watch(&self, prefix: &str, from: Option<Revision>) -> tokio::sync::mpsc::Receiver<Event> {
        self.inner.watch(prefix, from)
    }
    async fn revision(&self) -> Result<Revision, StoreError> {
        self.up()?;
        self.inner.revision().await
    }
}
