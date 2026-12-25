//! An object that is there and cannot be read.
//!
//! It happens to a cell that is being upgraded, to one that was restored, and
//! to one somebody wrote to by hand: an object in a shape this build does not
//! understand. It exists, so what it holds — a wire, an address, a disk's pool
//! — is not free. And it is one object of one project, so the work of every
//! other goes on.
//!
//! So there is one rule, and everything that reads a list keeps to it:
//!
//! > **An unreadable object counts as present for whatever would take away or
//! > give out what it may hold. It blocks only what depends on it.**
//!
//! What depends on it is a narrower question than it looks, because a document
//! this build cannot read as a whole is nearly always one it can read most of:
//! a field was renamed, or one value has a spelling that is new. The node, the
//! address and the subnet are still in there. [`Unread`] keeps the document and
//! answers for one field at a time — with *I cannot tell* as an answer of its
//! own, so that a caller cannot take it for "nothing".

use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};

/// What one field of an unreadable object says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Told<T> {
    Is(T),
    /// The field is there and holds nothing.
    Nothing,
    /// The field is missing, or is not what it should be. It may hold anything.
    Unknown,
}

impl<T> Told<T> {
    pub fn is_unknown(&self) -> bool {
        matches!(self, Self::Unknown)
    }
}

/// The fields that say what an object holds, and where. All an agent is told
/// about an object nobody could read: a spec can hold a tenant's user-data, and
/// an error is no reason to hand it out.
const TEXTS: &[&str] = &[
    "spec/node",
    "spec/to_node",
    "spec/from_node",
    "spec/instance",
    "spec/image",
    "spec/boot_volume",
    "spec/port",
    "spec/network",
    "spec/subnet",
    "spec/address",
    "spec/mac",
    "spec/vip",
    "spec/delivery",
    "spec/volume",
    "spec/pool",
    "status/node",
    "status/pool",
];
const LISTS: &[&str] = &["spec/ports", "spec/security_groups", "status/devices"];
const NUMBERS: &[&str] = &[
    "spec/vcpus",
    "spec/memory_mib",
    "spec/root_disk_gib",
    "spec/vni",
];

/// A stored object this build cannot read: its name, and what can be made out.
#[derive(Clone, PartialEq, Eq)]
pub struct Unread {
    pub name: String,
    seen: Value,
}

/// The name only. What is in the document is what must not be in a log.
impl std::fmt::Debug for Unread {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Unread").field(&self.name).finish()
    }
}

impl std::fmt::Display for Unread {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.name)
    }
}

impl Unread {
    /// From what the store holds under this name, whatever that is.
    pub fn stored(name: impl Into<String>, bytes: &[u8]) -> Self {
        Self::document(name, serde_json::from_slice(bytes).unwrap_or(Value::Null))
    }

    /// From a document in the model's spelling.
    pub fn document(name: impl Into<String>, seen: Value) -> Self {
        Self {
            name: name.into(),
            seen,
        }
    }

    /// One of which nothing but the name is known.
    pub fn named(name: impl Into<String>) -> Self {
        Self::document(name, Value::Null)
    }

    /// The project it is in, by its name.
    pub fn project(&self) -> Option<&str> {
        let end = self.name.match_indices('/').nth(1)?.0;
        self.name
            .starts_with("projects/")
            .then(|| &self.name[..end])
    }

    /// Whether its name puts it under `parent`.
    pub fn is_under(&self, parent: &str) -> bool {
        self.name
            .strip_prefix(parent)
            .is_some_and(|rest| rest.starts_with('/'))
    }

    fn at(&self, path: &str) -> Option<&Value> {
        path.split('/')
            .try_fold(&self.seen, |value, field| value.get(field))
    }

    /// What there is of its spec.
    pub(crate) fn spec(&self) -> Option<&Value> {
        self.at("spec")
    }

    /// A text field, by its path: `spec/subnet`. An empty text is nothing.
    pub fn text(&self, path: &str) -> Told<&str> {
        match self.at(path) {
            Some(Value::Null) => Told::Nothing,
            Some(Value::String(text)) if text.is_empty() => Told::Nothing,
            Some(Value::String(text)) => Told::Is(text),
            _ => Told::Unknown,
        }
    }

    /// A number.
    pub fn number(&self, path: &str) -> Told<u64> {
        match self.at(path) {
            Some(Value::Null) => Told::Nothing,
            Some(value) => value.as_u64().map_or(Told::Unknown, Told::Is),
            None => Told::Unknown,
        }
    }

    /// A part of the document that is a type of its own.
    pub fn part<T: DeserializeOwned>(&self, path: &str) -> Told<T> {
        match self.at(path) {
            Some(Value::Null) => Told::Nothing,
            Some(value) => T::deserialize(value).map_or(Told::Unknown, Told::Is),
            None => Told::Unknown,
        }
    }

    /// Whether both are in one project. True as well when this one does not say
    /// which it is in.
    pub fn is_beside(&self, name: &str) -> bool {
        self.project().is_none_or(|project| {
            name.strip_prefix(project)
                .is_some_and(|rest| rest.starts_with('/'))
        })
    }

    /// A list of texts. One entry that is not a text spoils it: the one that
    /// matters may be that one.
    pub fn texts(&self, path: &str) -> Told<Vec<&str>> {
        match self.at(path) {
            Some(Value::Null) => Told::Nothing,
            Some(Value::Array(items)) if items.is_empty() => Told::Nothing,
            Some(Value::Array(items)) => items
                .iter()
                .map(Value::as_str)
                .collect::<Option<Vec<_>>>()
                .map_or(Told::Unknown, Told::Is),
            _ => Told::Unknown,
        }
    }

    /// Whether this field is written down at all, whatever it holds.
    pub fn has(&self, path: &str) -> bool {
        self.at(path).is_some()
    }

    /// A label of the object, if it can be made out.
    pub fn label(&self, key: &str) -> Option<&str> {
        self.at("meta/labels")?.get(key)?.as_str()
    }

    /// Whether this field may say `value`: it does, or it cannot be told.
    pub fn may_be(&self, path: &str, value: &str) -> bool {
        match self.text(path) {
            Told::Is(text) => text == value,
            Told::Nothing => false,
            Told::Unknown => true,
        }
    }

    /// Whether this list may have `value` in it.
    pub fn may_name(&self, path: &str, value: &str) -> bool {
        match self.texts(path) {
            Told::Is(texts) => texts.contains(&value),
            Told::Nothing => false,
            Told::Unknown => true,
        }
    }

    /// Whether it may be on `node`, or on its way there.
    ///
    /// A migration names its two nodes in fields of their own and everything
    /// else in `node`, so the object is taken by whichever pair it has.
    pub fn may_concern_node(&self, node: &str) -> bool {
        self.may_concern(
            [
                ["spec/node", "status/node"],
                ["spec/to_node", "spec/from_node"],
            ],
            node,
        )
    }

    /// The same for a storage pool.
    pub fn may_concern_pool(&self, pool: &str) -> bool {
        self.may_concern([["spec/pool", "status/pool"]], pool)
    }

    fn may_concern<const N: usize>(&self, pairs: [[&str; 2]; N], who: &str) -> bool {
        let told = pairs.map(|pair| pair.map(|path| self.text(path)));
        if told.iter().flatten().any(|field| *field == Told::Is(who)) {
            return true;
        }
        !told
            .iter()
            .any(|pair| pair.iter().all(|field| !field.is_unknown()))
    }

    /// What may be said about it to whoever reads the collection: its name, and
    /// the fields that say what it holds, as far as they are what they should
    /// be. One that is not is left out, which says the same: it cannot be told.
    pub fn told(&self) -> Value {
        let texts = TEXTS.iter().filter(|path| !self.text(path).is_unknown());
        let lists = LISTS.iter().filter(|path| !self.texts(path).is_unknown());
        let numbers = NUMBERS
            .iter()
            .filter(|path| !self.number(path).is_unknown());
        let mut out = Map::from_iter([("name".to_string(), json!(self.name))]);
        for path in texts.chain(lists).chain(numbers) {
            if let (Some(value), Some((half, field))) = (self.at(path), path.split_once('/')) {
                out.entry(half).or_insert_with(|| json!({}))[field] = value.clone();
            }
        }
        Value::Object(out)
    }
}

/// Their names, for a sentence.
pub fn names<'a>(unread: impl IntoIterator<Item = &'a Unread>) -> String {
    let names: Vec<&str> = unread.into_iter().map(|u| u.name.as_str()).collect();
    names.join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn port(document: Value) -> Unread {
        Unread::document("projects/p1/ports/w1", document)
    }

    #[test]
    fn what_can_still_be_made_out_is_told_field_by_field() {
        let port = port(json!({
            "spec": {"subnet": "projects/p1/subnets/s1", "address": null, "mtu": "large"},
            "status": {"node": "node-a"},
        }));
        assert_eq!(port.text("spec/subnet"), Told::Is("projects/p1/subnets/s1"));
        assert_eq!(port.text("spec/address"), Told::Nothing);
        assert_eq!(port.text("spec/network"), Told::Unknown);
        assert_eq!(port.number("spec/mtu"), Told::Unknown);
        assert_eq!(port.project(), Some("projects/p1"));
    }

    #[test]
    fn what_cannot_be_told_may_be_anything() {
        for nothing in [b"".as_slice(), b"not json", b"[]", b"{}", b"{\"spec\":7}"] {
            let port = Unread::stored("projects/p1/ports/w1", nothing);
            assert!(port.may_be("spec/subnet", "projects/p1/subnets/s1"));
            assert!(port.may_name("spec/security_groups", "projects/p1/security-groups/g"));
            assert!(port.may_concern_node("node-a"));
            assert!(port.may_concern_pool("pool-a"));
        }
    }

    #[test]
    fn a_list_with_one_unreadable_entry_may_name_anything() {
        let port = port(json!({"spec": {"security_groups": ["g1", {"name": "g2"}]}}));
        assert!(port.may_name("spec/security_groups", "g3"));
        let port = Unread::document("p", json!({"spec": {"security_groups": ["g1"]}}));
        assert!(port.may_name("spec/security_groups", "g1"));
        assert!(!port.may_name("spec/security_groups", "g3"));
    }

    #[test]
    fn a_node_is_concerned_unless_the_object_says_it_is_elsewhere() {
        let elsewhere = port(json!({"spec": {"node": "node-b"}, "status": {"node": null}}));
        assert!(!elsewhere.may_concern_node("node-a"));
        assert!(elsewhere.may_concern_node("node-b"));
        // Assigned elsewhere, and nobody can tell who holds it.
        let held_by_whom = port(json!({"spec": {"node": "node-b"}, "status": "?"}));
        assert!(held_by_whom.may_concern_node("node-a"));
        let moving = port(json!({"spec": {"to_node": "node-b", "from_node": "node-c"}}));
        assert!(!moving.may_concern_node("node-a"));
        assert!(moving.may_concern_node("node-c"));
    }

    #[test]
    fn nothing_is_told_but_what_it_holds() {
        let guest = Unread::document(
            "projects/p1/instances/i1",
            json!({
                "spec": {"node": "node-a", "user_data": "secret", "ports": ["w1"]},
                "status": {"node": null},
            }),
        );
        let told = guest.told();
        assert_eq!(
            told,
            json!({
                "name": "projects/p1/instances/i1",
                "spec": {"node": "node-a", "ports": ["w1"]},
                "status": {"node": null},
            })
        );
        let heard = Unread::document("i1", told);
        assert_eq!(heard.text("spec/node"), Told::Is("node-a"));
        assert_eq!(heard.text("status/node"), Told::Nothing);
        assert!(!format!("{guest:?}").contains("secret"));
        // One of which nothing is known stays that.
        assert!(Unread::document("x", Unread::named("x").told()).may_concern_node("node-a"));
    }
}
