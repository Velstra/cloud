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
    meta::{Condition, ConditionStatus},
    resources::Resource,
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
}

impl<S, T> Named for Resource<S, T> {
    fn name(&self) -> String {
        self.meta.name.to_string()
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
    /// refers to one of these cannot be worked out.
    pub unseen: BTreeSet<String>,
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
}

impl<T: Clone + Named> Kept<T> {
    pub fn new(what: &'static str) -> Self {
        Self {
            what,
            last: Mutex::new(None),
            missed: Mutex::new(BTreeMap::new()),
        }
    }

    /// What a read comes to, given what was known before it.
    pub fn settle(&self, read: Result<Listed<T>>) -> Reading<T> {
        let mut last = self.last.lock().expect("the map is never poisoned");
        let Ok(listed) = read else {
            return match &*last {
                Some(objects) => Reading {
                    objects: objects.clone(),
                    answer: Answer::Before,
                    unseen: BTreeSet::new(),
                },
                None => Reading {
                    objects: BTreeMap::new(),
                    answer: Answer::Never,
                    unseen: BTreeSet::new(),
                },
            };
        };
        let mut objects: BTreeMap<String, T> =
            listed.items.into_iter().map(|o| (o.name(), o)).collect();
        let mut unseen = BTreeSet::new();
        for name in listed.unreadable {
            if objects.contains_key(&name) {
                continue;
            }
            match last.as_ref().and_then(|before| before.get(&name)) {
                Some(before) => {
                    objects.insert(name, before.clone());
                }
                None => {
                    unseen.insert(name);
                }
            }
        }
        *last = Some(objects.clone());
        Reading {
            objects,
            answer: Answer::Now,
            unseen,
        }
    }

    /// Whether an object of this name was known before.
    pub fn has(&self, name: &str) -> bool {
        self.last
            .lock()
            .expect("the map is never poisoned")
            .as_ref()
            .is_some_and(|objects| objects.contains_key(name))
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
            .filter(|name| !present.contains(*name) && !listed.unreadable.contains(name))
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

    /// What to say on the node, or `None` when every read answers in full.
    pub fn trouble(&self, generation: u64) -> Option<Condition> {
        let failing: Vec<String> = self
            .failing
            .lock()
            .expect("the map is never poisoned")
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
        let (reason, message) = match (failing.is_empty(), left_out.is_empty()) {
            (true, true) => return None,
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
fn listing(names: &BTreeSet<String>) -> String {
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
            unreadable.iter().map(ToString::to_string).collect(),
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
            assert_eq!(reading.unseen, BTreeSet::from(["c".to_string()]));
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
        let next = Listed::new(vec![Thing("c", 1)], vec!["b".to_string()]);
        let expected = BTreeSet::from(["c".to_string(), "d".to_string()]);
        assert_eq!(kept.doubtful(&next, &expected), ["a", "d"]);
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
