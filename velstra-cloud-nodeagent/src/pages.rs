//! A whole collection, out of an API that hands it over a page at a time.
//!
//! The API answers a list with at most one page and a `nextPageToken` — a
//! hundred objects unless it is asked for more. A short list looks exactly like
//! a small cell, so a page is never taken for the collection.
//!
//! A list is read to its end or it is not read. An error on any page is an
//! error for the whole: half a collection is not a smaller answer, it is a
//! wrong one, and what an agent does with "this is no longer there" is take it
//! away.
//!
//! ## What "consistent" means here
//!
//! The walk is by name: every page starts strictly after the last name of the
//! one before. An object that is there for the whole of the walk is therefore in
//! it exactly once, whatever is created or deleted meanwhile. One that comes or
//! goes during the walk may or may not be in it — which is what a single answer
//! says about anything that happens while it is on its way, and what the next
//! pass settles.
//!
//! Every page reports the revision the walk *started* at. A page that reports
//! another one, or an object that turns up twice, belongs to a different walk —
//! the two are then not one list, and the read starts again.

use std::{collections::BTreeSet, future::Future, time::Duration};

use serde_json::Value;
use velstra_cloud_model::unread::Unread;

use crate::{
    host::{HostError, Result},
    listed::Listed,
};

/// What an agent asks for at a time: the most the API gives in one answer.
///
/// Nearly every collection an agent reads fits into one of these, and the ones
/// that do not are walked. An API that gives less gives a token as well.
pub const PAGE_SIZE: usize = 1000;

/// The most pages one read follows. A million objects at a full page each, which
/// no node reads; past it the far end is handing out tokens and not a list.
const MOST_PAGES: usize = 1000;

/// How often a walk whose pages do not belong together is started again.
const ATTEMPTS: usize = 3;

/// The longest one read may take, all of its pages together.
///
/// Each request is bounded on its own, and that is not enough: a thousand pages
/// that each take most of their time are an agent that does nothing else, and
/// its loop is serial — see the note on `READ_TIMEOUT` in [`crate::api_cell`].
const WALK_TIMEOUT: Duration = Duration::from_secs(60);

/// One answer, taken apart.
#[derive(Clone, Debug, Default, PartialEq)]
struct Page {
    items: Vec<Value>,
    unreadable: Vec<Unread>,
    revision: Option<String>,
    next: Option<String>,
}

/// An object the API could not read, as it tells of it.
fn unread(told: &Value) -> Option<Unread> {
    let name = told.get("name")?.as_str()?;
    let document = velstra_cloud_wire::from_wire(told.clone());
    Some(Unread::document(name, document))
}

impl Page {
    fn parse(kind: &str, body: &[u8]) -> Result<Self> {
        let document: Value = serde_json::from_slice(body)
            .map_err(|e| HostError::failed(format!("{kind}: unreadable answer: {e}")))?;
        let items = document
            .get("items")
            .and_then(Value::as_array)
            .ok_or_else(|| HostError::failed(format!("{kind}: the answer carried no items")))?
            .clone();
        let next = match document.get("nextPageToken") {
            None | Some(Value::Null) => None,
            // Empty is how some servers spell "that was the last one".
            Some(Value::String(token)) => Some(token.clone()).filter(|t| !t.is_empty()),
            // Something is there and it is not a token. Reading it as "no more"
            // would cut the list short in silence.
            Some(other) => {
                return Err(HostError::failed(format!(
                    "{kind}: the answer continues at something that is not a token: {other}"
                )));
            }
        };
        let unreadable = match document.get("unreadable") {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Array(objects)) => objects
                .iter()
                .map(unread)
                .collect::<Option<Vec<_>>>()
                .ok_or_else(|| {
                HostError::failed(format!("{kind}: the answer left out something unnamed"))
            })?,
            Some(other) => {
                return Err(HostError::failed(format!(
                    "{kind}: what the answer left out is not a list: {other}"
                )));
            }
        };
        Ok(Self {
            items,
            unreadable,
            revision: document.get("revision").map(ToString::to_string),
            next,
        })
    }
}

/// Every object of a collection, by following its pages to the end.
///
/// `fetch` is handed the token to continue from — `None` for the first page —
/// and answers with the body of one page.
pub async fn walk<F, Fut>(kind: &str, fetch: F) -> Result<Listed<Value>>
where
    F: Fn(Option<String>) -> Fut,
    Fut: Future<Output = Result<Vec<u8>>>,
{
    walk_within(WALK_TIMEOUT, kind, fetch).await
}

async fn walk_within<F, Fut>(limit: Duration, kind: &str, fetch: F) -> Result<Listed<Value>>
where
    F: Fn(Option<String>) -> Fut,
    Fut: Future<Output = Result<Vec<u8>>>,
{
    let whole = async {
        for _ in 0..ATTEMPTS {
            if let Some(items) = once(kind, &fetch).await? {
                return Ok(items);
            }
            tracing::debug!(kind, "the pages of this list do not belong together; again");
        }
        Err(HostError::failed(format!(
            "{kind}: {ATTEMPTS} walks in a row came back as pages of different lists"
        )))
    };
    tokio::time::timeout(limit, whole).await.map_err(|_| {
        HostError::failed(format!(
            "{kind}: the list was not read to its end within {limit:?}"
        ))
    })?
}

/// One walk, or `None` when its pages turned out not to be one list.
async fn once<F, Fut>(kind: &str, fetch: &F) -> Result<Option<Listed<Value>>>
where
    F: Fn(Option<String>) -> Fut,
    Fut: Future<Output = Result<Vec<u8>>>,
{
    let mut listed = Listed::default();
    let mut names = BTreeSet::new();
    let mut followed = BTreeSet::new();
    let mut started_at = None;
    let mut token = None;
    for _ in 0..MOST_PAGES {
        let page = Page::parse(kind, &fetch(token.clone()).await?)?;
        if token.is_none() {
            started_at = page.revision;
        } else if page.revision != started_at {
            return Ok(None);
        }
        for item in page.items {
            if let Some(name) = name_of(&item)
                && !names.insert(name)
            {
                return Ok(None);
            }
            listed.items.push(item);
        }
        listed.unreadable.extend(page.unreadable);
        let Some(next) = page.next else {
            return Ok(Some(listed));
        };
        if !followed.insert(next.clone()) {
            return Err(HostError::failed(format!(
                "{kind}: the list goes round in circles: a page continues where an earlier one did"
            )));
        }
        token = Some(next);
    }
    Err(HostError::failed(format!(
        "{kind}: the list did not end within {MOST_PAGES} pages"
    )))
}

/// An object's name, as the wire spells it.
pub fn name_of(item: &Value) -> Option<String> {
    item.get("meta")?.get("name")?.as_str().map(str::to_string)
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use serde_json::json;

    use super::*;

    fn object(n: usize) -> Value {
        json!({ "meta": { "name": format!("projects/p1/ports/p{n:05}") } })
    }

    fn body(of: std::ops::Range<usize>, revision: u64, next: Option<&str>) -> Vec<u8> {
        let mut answer = json!({
            "items": of.map(object).collect::<Vec<_>>(),
            "revision": revision.to_string(),
        });
        if let Some(next) = next {
            answer["nextPageToken"] = json!(next);
        }
        serde_json::to_vec(&answer).unwrap()
    }

    /// An API that gives these answers, one per request, and notes the tokens it
    /// was asked with.
    struct Script {
        answers: Mutex<std::collections::VecDeque<Result<Vec<u8>>>>,
        asked: Mutex<Vec<Option<String>>>,
    }

    impl Script {
        fn new(answers: Vec<Result<Vec<u8>>>) -> Arc<Self> {
            Arc::new(Self {
                answers: Mutex::new(answers.into()),
                asked: Mutex::new(Vec::new()),
            })
        }

        async fn walk(self: &Arc<Self>) -> Result<Listed<Value>> {
            walk("ports", |token| {
                let me = self.clone();
                async move {
                    me.asked.lock().unwrap().push(token);
                    me.answers
                        .lock()
                        .unwrap()
                        .pop_front()
                        .expect("a request nobody expected")
                }
            })
            .await
        }

        fn asked(&self) -> Vec<Option<String>> {
            self.asked.lock().unwrap().clone()
        }
    }

    #[tokio::test]
    async fn a_list_is_followed_to_its_last_page() {
        let api = Script::new(vec![
            Ok(body(0..3, 7, Some("a"))),
            Ok(body(3..6, 7, Some("b"))),
            Ok(body(6..7, 7, None)),
        ]);
        assert_eq!(api.walk().await.unwrap().len(), 7);
        assert_eq!(
            api.asked(),
            [None, Some("a".to_string()), Some("b".to_string())]
        );
    }

    /// Half a collection is not a smaller answer. It is a wrong one.
    #[tokio::test]
    async fn an_error_on_any_page_fails_the_whole_read() {
        let api = Script::new(vec![
            Ok(body(0..3, 7, Some("a"))),
            Err(HostError::failed("the API answered 503")),
        ]);
        let why = api.walk().await.unwrap_err().to_string();
        assert!(why.contains("503"), "{why}");
    }

    #[tokio::test]
    async fn pages_of_two_different_lists_are_read_again_from_the_start() {
        let api = Script::new(vec![
            Ok(body(0..3, 7, Some("a"))),
            Ok(body(3..6, 9, None)),
            Ok(body(0..3, 9, Some("a"))),
            Ok(body(3..7, 9, None)),
        ]);
        assert_eq!(api.walk().await.unwrap().len(), 7);
        assert_eq!(api.asked().len(), 4);
    }

    #[tokio::test]
    async fn an_object_that_turns_up_twice_starts_the_read_again() {
        let api = Script::new(vec![
            Ok(body(0..3, 7, Some("a"))),
            Ok(body(2..5, 7, None)),
            Ok(body(0..5, 7, None)),
        ]);
        assert_eq!(api.walk().await.unwrap().len(), 5);
    }

    #[tokio::test]
    async fn a_list_that_never_settles_is_an_error_and_not_the_last_attempt() {
        let torn = |n: u64| [Ok(body(0..3, n, Some("a"))), Ok(body(3..6, n + 1, None))];
        let api = Script::new([torn(1), torn(3), torn(5)].into_iter().flatten().collect());
        assert!(api.walk().await.is_err());
    }

    /// A token that leads back to itself is a list with no end, and an agent
    /// that follows it is an agent that has stopped.
    #[tokio::test]
    async fn a_token_that_comes_round_again_ends_the_read() {
        let api = Script::new(vec![
            Ok(body(0..1, 7, Some("a"))),
            Ok(body(1..2, 7, Some("b"))),
            Ok(body(2..3, 7, Some("a"))),
        ]);
        let why = api.walk().await.unwrap_err().to_string();
        assert!(why.contains("circles"), "{why}");
    }

    #[tokio::test]
    async fn a_list_that_only_ever_continues_ends_too() {
        let pages = std::sync::atomic::AtomicUsize::new(0);
        let why = walk("ports", |_| {
            let n = pages.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            async move { Ok(body(n..n + 1, 7, Some(&format!("t{n}")))) }
        })
        .await
        .unwrap_err()
        .to_string();
        assert!(why.contains("did not end"), "{why}");
        assert_eq!(pages.into_inner(), MOST_PAGES);
    }

    #[tokio::test]
    async fn a_walk_whose_pages_are_all_slow_is_given_up_as_a_whole() {
        let pages = std::sync::atomic::AtomicUsize::new(0);
        let read = walk_within(Duration::from_millis(200), "ports", |_| {
            let n = pages.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            async move {
                tokio::time::sleep(Duration::from_millis(20)).await;
                Ok(body(n..n + 1, 7, Some(&format!("t{n}"))))
            }
        })
        .await;
        let why = read.unwrap_err().to_string();
        assert!(why.contains("to its end within"), "{why}");
        assert!(pages.into_inner() > 1);
    }

    #[tokio::test]
    async fn an_answer_that_is_not_a_list_is_an_error() {
        for wrong in [
            json!({}),
            json!({ "items": null }),
            json!({ "items": [], "nextPageToken": 7 }),
        ] {
            let api = Script::new(vec![Ok(serde_json::to_vec(&wrong).unwrap())]);
            assert!(api.walk().await.is_err(), "{wrong} was read as a list");
        }
        let api = Script::new(vec![Ok(b"<html>bad gateway</html>".to_vec())]);
        assert!(api.walk().await.is_err());
    }

    #[tokio::test]
    async fn an_empty_token_is_the_end() {
        let api = Script::new(vec![Ok(body(0..2, 7, Some("")))]);
        assert_eq!(api.walk().await.unwrap().len(), 2);
    }
}
