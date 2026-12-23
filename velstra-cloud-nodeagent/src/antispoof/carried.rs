//! The addresses guests have chosen, taken along when the table is written again.
//!
//! The table is replaced whole, and with it would go who has been using which
//! address: until its owner is heard from again, a neighbour could take it. So the
//! new table begins with what the old one knew, each entry with the time it had
//! left. An address first heard of between the reading and the writing is missing
//! until it is used again.

use std::{
    collections::{BTreeMap, BTreeSet},
    net::Ipv6Addr,
};

use serde_json::Value;

use super::TABLE;

/// The set of everybody's, by bridge.
const EVERYBODYS: &str = "chosen";

/// What is to follow `wanted`, so that the table it writes knows what `listing` of
/// the one in force knows. `listing` is what `nft -j list table` says.
///
/// Only for the taps the new table still has a set for, and of the addresses in
/// use on a bridge only those one of these taps has. Whatever is no address, or
/// would not be one word in `nft`'s language, is left out.
pub fn carried_over(listing: &Value, wanted: &str) -> String {
    let own: BTreeMap<&str, Vec<Entry>> = sets(listing)
        .filter(|(name, _)| *name != EVERYBODYS && has_set(wanted, name))
        .map(|(name, set)| (name, entries(set)))
        .collect();
    let still_used: BTreeSet<Ipv6Addr> = own.values().flatten().map(|e| e.address).collect();
    let everybodys = sets(listing)
        .filter(|(name, _)| *name == EVERYBODYS && has_set(wanted, name))
        .map(|(name, set)| {
            let used = entries(set)
                .into_iter()
                .filter(|e| e.bridge.is_some() && still_used.contains(&e.address));
            (name, used.collect())
        });
    everybodys
        .chain(own)
        .filter(|(_, entries)| !entries.is_empty())
        .map(|(name, entries): (&str, Vec<Entry>)| {
            let all: Vec<String> = entries.iter().map(Entry::written).collect();
            format!(
                "add element bridge {TABLE} {name} {{ {} }}\n",
                all.join(", ")
            )
        })
        .collect()
}

fn has_set(wanted: &str, name: &str) -> bool {
    wanted.contains(&format!("\n  set {name} {{\n"))
}

/// The sets of chosen addresses in a listing, by name.
fn sets(listing: &Value) -> impl Iterator<Item = (&str, &Value)> {
    listing["nftables"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.get("set"))
        .filter_map(|set| Some((set["name"].as_str()?, set)))
        .filter(|(name, _)| name.starts_with(EVERYBODYS))
}

struct Entry {
    /// Only in the set of everybody's.
    bridge: Option<String>,
    address: Ipv6Addr,
    /// The seconds it has left.
    expires: u64,
}

impl Entry {
    fn read(element: &Value) -> Option<Self> {
        let element = element.get("elem")?;
        let expires = element["expires"].as_u64().filter(|left| *left > 0)?;
        let value = &element["val"];
        let (bridge, address) = match value["concat"].as_array().map(Vec::as_slice) {
            Some([bridge, address]) => (Some(one_word(bridge.as_str()?)?), address),
            Some(_) => return None,
            None => (None, value),
        };
        Some(Self {
            bridge,
            address: address.as_str()?.parse().ok()?,
            expires,
        })
    }

    fn written(&self) -> String {
        let Self {
            bridge,
            address,
            expires,
        } = self;
        match bridge {
            Some(bridge) => format!("\"{bridge}\" . {address} expires {expires}s"),
            None => format!("{address} expires {expires}s"),
        }
    }
}

fn entries(set: &Value) -> Vec<Entry> {
    let elements = set["elem"].as_array().into_iter().flatten();
    elements.filter_map(Entry::read).collect()
}

/// The name of an interface, if it can stand between quotes.
fn one_word(name: &str) -> Option<String> {
    let plain = |c: char| c.is_ascii_alphanumeric() || "._-@".contains(c);
    (!name.is_empty() && name.chars().all(plain)).then(|| name.to_string())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn holding(address: &str, expires: u64) -> Value {
        json!({"elem": {"val": address, "expires": expires}})
    }

    fn on(bridge: &str, address: &str) -> Value {
        json!({"elem": {"val": {"concat": [bridge, address]}, "expires": 90}})
    }

    fn listing() -> Value {
        json!({"nftables": [
            {"table": {"name": TABLE}},
            {"set": {"name": "taken", "elem": ["fd00::1"]}},
            {"set": {"name": "chosen", "elem": [
                on("vbr1", "fd00::a"), on("vbr1", "fd00::b"), on("v\"; x", "fd00::a")]}},
            {"set": {"name": "chosen-vta", "elem": [
                holding("fd00::a", 90), holding("fd00::c", 0), holding("nonsense", 9)]}},
            {"set": {"name": "chosen-vtb", "elem": [holding("fd00::b", 90)]}},
            {"set": {"name": "chosen-vtc"}},
        ]})
    }

    #[test]
    fn what_a_guest_chose_goes_along_while_its_tap_is_there() {
        let wanted = "x\n  set chosen {\n  }\n  set chosen-vta {\n  }\n  set chosen-vtc {\n  }\n";
        assert_eq!(
            carried_over(&listing(), wanted),
            "add element bridge velstra-antispoof chosen { \"vbr1\" . fd00::a expires 90s }\n\
             add element bridge velstra-antispoof chosen-vta { fd00::a expires 90s }\n"
        );
    }

    #[test]
    fn a_table_without_such_sets_takes_nothing_along() {
        assert_eq!(carried_over(&listing(), "table bridge x {\n}\n"), "");
        assert_eq!(carried_over(&json!({}), "\n  set chosen {\n"), "");
    }
}
