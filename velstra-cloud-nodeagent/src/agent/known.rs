//! What this agent knows about the cell, and since when.
//!
//! A read answers one of three things: this is what is there, this is what is
//! there except for these objects I could not read, or no answer at all. Only
//! the first says that something is *gone*.
//!
//! So what was last read is kept, and a read that does not answer changes
//! nothing: the pass works with what it knew before, and what is in force stays
//! in force. That has a price, and it is the smaller one — a rule somebody took
//! away while the cell cannot be read stays in force until it can. It is not
//! paid in silence: see [`Reads`].

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Mutex,
    time::{Duration, Instant},
};

use velstra_cloud_model::{
    assignment::concerns,
    meta::{Condition, ConditionStatus},
    resources::Resource,
    unread::Unread,
};

use crate::{host::Result, listed::Listed};

/// How many reads in a row have to fail before it is worth an operator's
/// attention. One is an API being restarted.
const WORTH_SAYING: u32 = 3;

/// How long an object that dropped out of a list is asked for by name.
///
/// The lists of what is assigned to a node are answered from each API server's
/// own copy of the store, and one that has lost its watch answers from an old
/// one for up to half a minute. An agent that asks two servers in turn is then
/// told that an object is there, and is not, and is there. Past this the list is
/// taken at its word.
const DOUBTED_FOR: Duration = Duration::from_secs(60);

/// The condition on the node that says whether it can read the cell.
pub(super) const CELL_READ: &str = "CellRead";

pub(super) trait Named {
    fn name(&self) -> String;

    /// Whether `node` has any business with it.
    fn concerns(&self, node: &str) -> bool;
}

impl<S: serde::Serialize, T: serde::Serialize> Named for Resource<S, T> {
    fn name(&self) -> String {
        self.meta.name.to_string()
    }

    fn concerns(&self, node: &str) -> bool {
        serde_json::to_value(self).is_ok_and(|object| concerns(&object, node))
    }
}

/// Where a [`Reading`] came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Answer {
    /// Read just now.
    Now,
    /// The read failed; this is what the last good one said.
    Before,
    /// The read failed, and there has been no good one since this agent
    /// started. What is in force on this machine was put there by an earlier
    /// agent, and this one cannot tell what it should be.
    Never,
}

/// A collection as this pass is to see it.
#[derive(Clone, Debug)]
pub(crate) struct Reading<T> {
    pub objects: BTreeMap<String, T>,
    pub answer: Answer,
    /// Objects that exist, could not be read, and never were. Something that
    /// depends on one of these cannot be worked out.
    pub unseen: BTreeMap<String, Unread>,
    /// The ones in `objects` that cannot be read any more and are what they
    /// were when they last could be.
    ///
    /// Good enough to leave alone what is there: a wire, a rule. **Not good
    /// enough to act on**: the object may have changed since, and a guest that
    /// was given to another node would be started here from it.
    pub stale: BTreeSet<String>,
}

impl<T> Reading<T> {
    /// Whether there is anything to go by at all.
    pub fn is_known(&self) -> bool {
        self.answer != Answer::Never
    }

    /// Whether what is missing from it is known not to exist.
    pub fn is_whole(&self) -> bool {
        self.answer == Answer::Now && self.unseen.is_empty()
    }

    /// What was read just now, without the copies of what no longer can be.
    pub fn fresh(&self) -> impl Iterator<Item = &T> {
        self.objects
            .iter()
            .filter(|(name, _)| !self.stale.contains(*name))
            .map(|(_, object)| object)
    }

    pub fn get(&self, name: &str) -> Option<&T> {
        self.objects.get(name)
    }

    pub fn values(&self) -> impl Iterator<Item = &T> {
        self.objects.values()
    }
}

/// The last good answer for one collection.
pub(super) struct Kept<T> {
    pub what: &'static str,
    last: Mutex<Option<BTreeMap<String, T>>>,
    /// When each object that dropped out of the list was first missed.
    missed: Mutex<BTreeMap<String, Instant>>,
    /// Objects that were asked for by name and are another node's.
    elsewhere: Mutex<BTreeSet<String>>,
}

impl<T: Clone + Named> Kept<T> {
    pub fn new(what: &'static str) -> Self {
        Self {
            what,
            last: Mutex::new(None),
            missed: Mutex::new(BTreeMap::new()),
            elsewhere: Mutex::new(BTreeSet::new()),
        }
    }

    /// Note whose an object turned out to be that this node's list did not have.
    ///
    /// "It is another node's" and "nobody could tell" are two answers. On
    /// storage every node reaches, each machine sees the guests of all the
    /// others, and to it they are all guests it was told nothing about.
    pub fn answered(&self, object: &T, node: &str) {
        let mut elsewhere = self.elsewhere.lock().expect("the set is never poisoned");
        if object.concerns(node) {
            elsewhere.remove(&object.name());
        } else {
            elsewhere.insert(object.name());
        }
    }

    pub fn stop_doubting(&self) {
        let Some(long_ago) = Instant::now().checked_sub(DOUBTED_FOR) else {
            return;
        };
        let mut missed = self.missed.lock().expect("the map is never poisoned");
        missed.values_mut().for_each(|since| *since = long_ago);
    }

    /// Whether this is known to be another node's.
    pub fn is_elsewhere(&self, name: &str) -> bool {
        self.elsewhere
            .lock()
            .expect("the set is never poisoned")
            .contains(name)
    }

    /// What a read comes to, given what was known before it.
    pub fn settle(&self, read: Result<Listed<T>>) -> Reading<T> {
        let mut last = self.last.lock().expect("the map is never poisoned");
        let Ok(listed) = read else {
            return Reading {
                objects: last.clone().unwrap_or_default(),
                answer: match &*last {
                    Some(_) => Answer::Before,
                    None => Answer::Never,
                },
                unseen: BTreeMap::new(),
                stale: BTreeSet::new(),
            };
        };
        let mut objects: BTreeMap<String, T> =
            listed.items.into_iter().map(|o| (o.name(), o)).collect();
        let mut unseen = BTreeMap::new();
        let mut stale = BTreeSet::new();
        for unread in listed.unreadable {
            if objects.contains_key(&unread.name) {
                continue;
            }
            match last.as_ref().and_then(|before| before.get(&unread.name)) {
                Some(before) => {
                    objects.insert(unread.name.clone(), before.clone());
                    stale.insert(unread.name);
                }
                None => {
                    unseen.insert(unread.name.clone(), unread);
                }
            }
        }
        *last = Some(objects.clone());
        let mut elsewhere = self.elsewhere.lock().expect("the set is never poisoned");
        elsewhere.retain(|name| !unseen.contains_key(name) && !stale.contains(name));
        Reading {
            objects,
            answer: Answer::Now,
            unseen,
            stale,
        }
    }

    /// Objects known before, or `expected`, that this list neither has nor
    /// accounts for, and that are still worth asking for by name.
    pub fn doubtful(&self, listed: &Listed<T>, expected: &BTreeSet<String>) -> Vec<String> {
        let last = self.last.lock().expect("the map is never poisoned");
        let present: BTreeSet<String> = listed.iter().map(Named::name).collect();
        let mut missed = self.missed.lock().expect("the map is never poisoned");
        let gone: BTreeSet<&String> = last
            .iter()
            .flat_map(BTreeMap::keys)
            .chain(expected)
            .filter(|name| !present.contains(*name) && !listed.leaves_out(name))
            .collect();
        missed.retain(|name, _| gone.contains(name));
        gone.into_iter()
            .filter(|name| {
                missed
                    .entry((*name).clone())
                    .or_insert_with(Instant::now)
                    .elapsed()
                    < DOUBTED_FOR
            })
            .cloned()
            .collect()
    }
}

/// Which reads have been failing, and what about it is worth saying where.
#[derive(Default)]
pub(super) struct Reads {
    failing: Mutex<BTreeMap<&'static str, Failing>>,
    left_out: Mutex<BTreeMap<&'static str, BTreeSet<String>>>,
    /// Ports whose rules cannot be worked out, and why.
    held: Mutex<BTreeMap<String, String>>,
}

struct Failing {
    times: u32,
    why: String,
}

impl Reads {
    pub fn failed(&self, what: &'static str, why: &str) {
        let mut failing = self.failing.lock().expect("the map is never poisoned");
        let entry = failing.entry(what).or_insert_with(|| Failing {
            times: 0,
            why: String::new(),
        });
        entry.times = entry.times.saturating_add(1);
        entry.why = why.to_string();
        if entry.times < WORTH_SAYING {
            tracing::warn!(
                error = %why,
                "could not read {what}; what is in force on this node stays as it is"
            );
        } else {
            tracing::error!(
                error = %why,
                in_a_row = entry.times,
                "still cannot read {what}; what is in force on this node stays as it is, \
                 including anything that has been taken away since"
            );
        }
    }

    pub fn answered(&self, what: &'static str, left_out: BTreeSet<String>) {
        let before = self
            .failing
            .lock()
            .expect("the map is never poisoned")
            .remove(what);
        if let Some(before) = before.filter(|f| f.times >= WORTH_SAYING) {
            tracing::info!(failed = before.times, "{what} can be read again");
        }
        let mut all = self.left_out.lock().expect("the map is never poisoned");
        if left_out.is_empty() {
            all.remove(what);
            return;
        }
        if all.get(what) != Some(&left_out) {
            tracing::error!(
                objects = %listing(&left_out),
                "some {what} exist and cannot be read; they are treated as they were last known"
            );
        }
        all.insert(what, left_out);
    }

    /// The ports that keep what they had, or stay closed, because what they
    /// should have cannot be worked out.
    pub fn held(&self, ports: BTreeMap<String, String>) {
        let mut held = self.held.lock().expect("the map is never poisoned");
        for (port, why) in &ports {
            if held.get(port) != Some(why) {
                tracing::error!(%port, "its rules cannot be worked out: {why}");
            }
        }
        *held = ports;
    }

    /// What to say on the node, or `None` when every read answers in full.
    pub fn trouble(&self, generation: u64) -> Option<Condition> {
        let failures = self.failing.lock().expect("the map is never poisoned");
        let failing: Vec<String> = failures
            .iter()
            .filter(|(_, f)| f.times >= WORTH_SAYING)
            .map(|(what, f)| format!("{what} ({})", f.why))
            .collect();
        let left_out: Vec<String> = self
            .left_out
            .lock()
            .expect("the map is never poisoned")
            .iter()
            .map(|(what, names)| format!("{what}: {}", listing(names)))
            .collect();
        let held: BTreeSet<String> = self
            .held
            .lock()
            .expect("the map is never poisoned")
            .iter()
            .map(|(port, why)| format!("{port} ({why})"))
            .collect();
        let (reason, mut message) = match (failing.is_empty(), left_out.is_empty()) {
            // One that has only just begun to fail is not worth saying, and neither
            // is what follows from it.
            (true, true) if held.is_empty() || !failures.is_empty() => return None,
            (true, true) => (
                "PortsHeld",
                "this node can read all it asks for, and still not tell what every port is \
                 allowed"
                    .to_string(),
            ),
            (false, _) => (
                "ReadsFailing",
                format!(
                    "this node cannot read {}. What it last knew stays in force, so a change \
                     made since then — a security-group rule that was removed, for one — has \
                     not reached its guests",
                    failing.join(", ")
                ),
            ),
            (true, false) => (
                "ObjectsUnreadable",
                format!(
                    "these exist and this node cannot read them, so it goes by what it last \
                     knew of them: {}",
                    left_out.join("; ")
                ),
            ),
        };
        if !held.is_empty() {
            message.push_str(&format!(
                ". These ports cannot be judged; each keeps the rules it had, or stays closed \
                 if it had none: {}",
                listing(&held)
            ));
        }
        Some(Condition::new(
            CELL_READ,
            ConditionStatus::False,
            reason,
            &message,
            generation,
        ))
    }
}

/// The first few names, and how many more there are.
pub(super) fn listing(names: &BTreeSet<String>) -> String {
    const SHOWN: usize = 5;
    let shown: Vec<&str> = names.iter().take(SHOWN).map(String::as_str).collect();
    match names.len().saturating_sub(SHOWN) {
        0 => shown.join(", "),
        more => format!("{} and {more} more", shown.join(", ")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::HostError;

    #[derive(Clone, Debug, PartialEq)]
    struct Thing(&'static str, u32);

    impl Named for Thing {
        fn name(&self) -> String {
            self.0.to_string()
        }

        fn concerns(&self, _node: &str) -> bool {
            self.1 > 0
        }
    }

    fn kept() -> Kept<Thing> {
        Kept::new("things")
    }

    fn failure() -> Result<Listed<Thing>> {
        Err(HostError::failed("no answer"))
    }

    fn listed(items: Vec<Thing>, unreadable: &[&str]) -> Result<Listed<Thing>> {
        Ok(Listed::new(
            items,
            unreadable.iter().copied().map(Unread::named).collect(),
        ))
    }

    #[test]
    fn a_failed_read_is_what_was_known_before_and_never_an_empty_answer() {
        let kept = kept();
        kept.settle(listed(vec![Thing("a", 1)], &[]));
        for _ in 0..5 {
            let reading = kept.settle(failure());
            assert_eq!(reading.answer, Answer::Before);
            assert_eq!(reading.get("a"), Some(&Thing("a", 1)));
            assert!(!reading.is_whole());
        }
    }

    #[test]
    fn a_read_that_never_worked_says_so_instead_of_nothing_is_there() {
        let reading = kept().settle(failure());
        assert_eq!(reading.answer, Answer::Never);
        assert!(!reading.is_known() && !reading.is_whole());
    }

    #[test]
    fn an_empty_answer_is_an_answer() {
        let kept = kept();
        kept.settle(listed(vec![Thing("a", 1)], &[]));
        let reading = kept.settle(listed(vec![], &[]));
        assert!(reading.is_whole() && reading.objects.is_empty());
        assert!(kept.settle(failure()).objects.is_empty());
    }

    #[test]
    fn an_object_that_cannot_be_read_any_more_is_what_it_was() {
        let kept = kept();
        kept.settle(listed(vec![Thing("a", 1), Thing("b", 1)], &[]));
        for _ in 0..3 {
            let reading = kept.settle(listed(vec![Thing("b", 2)], &["a", "c"]));
            assert_eq!(reading.get("a"), Some(&Thing("a", 1)));
            assert_eq!(reading.get("b"), Some(&Thing("b", 2)));
            assert!(reading.unseen.keys().eq(["c"]));
            assert!(reading.stale.iter().eq(["a"]));
            assert!(reading.fresh().eq([&Thing("b", 2)]));
        }
        // And gone once a list says so.
        let reading = kept.settle(listed(vec![Thing("b", 2)], &[]));
        assert_eq!(reading.get("a"), None);
    }

    #[test]
    fn what_drops_out_of_a_list_is_doubted_and_what_it_accounts_for_is_not() {
        let kept = kept();
        kept.settle(listed(
            vec![Thing("a", 1), Thing("b", 1), Thing("c", 1)],
            &[],
        ));
        let next = Listed::new(vec![Thing("c", 1)], vec![Unread::named("b")]);
        let expected = BTreeSet::from(["c".to_string(), "d".to_string()]);
        assert_eq!(kept.doubtful(&next, &expected), ["a", "d"]);
    }

    #[test]
    fn another_nodes_is_an_answer_until_it_cannot_be_read() {
        let kept = kept();
        assert!(!kept.is_elsewhere("a"));
        kept.answered(&Thing("a", 0), "node-a");
        kept.answered(&Thing("b", 1), "node-a");
        assert!(kept.is_elsewhere("a") && !kept.is_elsewhere("b"));
        kept.settle(listed(vec![], &["a"]));
        assert!(!kept.is_elsewhere("a"));
    }

    #[test]
    fn one_failure_is_not_worth_an_operators_attention_and_several_are() {
        let reads = Reads::default();
        reads.failed("things", "no answer");
        assert!(reads.trouble(1).is_none());
        reads.failed("things", "no answer");
        reads.failed("things", "no answer");
        let said = reads.trouble(1).expect("three in a row are said");
        assert_eq!(said.reason, "ReadsFailing");
        assert!(said.message.contains("things (no answer)"), "{said:?}");
        reads.answered("things", BTreeSet::new());
        assert!(reads.trouble(1).is_none());
    }

    #[test]
    fn an_object_nobody_can_read_is_named() {
        let reads = Reads::default();
        reads.answered("things", BTreeSet::from(["a".to_string()]));
        let said = reads.trouble(1).expect("it is said at once");
        assert_eq!(said.reason, "ObjectsUnreadable");
        assert!(said.message.contains("things: a"), "{said:?}");
    }
}
