//! Who is in each security group, for the machines that enforce it.
//!
//! The one computed answer an agent gets. The others are presentation, and are
//! kept from machines because an agent writes back what it read; no agent
//! writes a security group. And this one is not presentation: a rule that
//! admits a group is enforced by address, and a node sees no ports but its own.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Value, json};

use crate::json::joined;

/// The kind this is an answer about.
pub(crate) const GROUPS: &str = "security-groups";

#[derive(Debug, Default)]
pub(crate) struct Membership {
    /// Group name to the addresses of the ports in it.
    addresses: BTreeMap<String, Vec<String>>,
    /// Projects with a port nobody can read, which may be in any of their
    /// groups.
    in_doubt: BTreeSet<String>,
}

/// The collection a name is in: everything before its own two segments.
fn parent_of(name: &str) -> String {
    let mut segments: Vec<&str> = name.split('/').collect();
    segments.truncate(segments.len().saturating_sub(2));
    segments.join("/")
}

impl Membership {
    /// From every port in the cell, and the names of those that could not be
    /// read.
    pub fn of<'a>(ports: impl IntoIterator<Item = &'a Value>, unreadable: &[String]) -> Self {
        let mut addresses: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for port in ports {
            let spec = &port["spec"];
            let Some(address) = spec["address"].as_str() else {
                continue;
            };
            let groups: BTreeSet<&str> = spec["security_groups"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect();
            for group in groups {
                let members = addresses.entry(group.to_string()).or_default();
                members.push(address.to_string());
            }
        }
        Self {
            addresses,
            in_doubt: unreadable.iter().map(|name| parent_of(name)).collect(),
        }
    }

    /// The group with its members in it, or its name when they cannot all be
    /// told.
    pub fn tell(&self, mut group: Value) -> Result<Value, String> {
        let Some(name) = joined(&group["meta"]["name"]) else {
            return Ok(group);
        };
        if self.in_doubt.contains(&parent_of(&name)) {
            return Err(name);
        }
        group["status"]["members"] = json!(self.addresses.get(&name).cloned().unwrap_or_default());
        Ok(group)
    }
}
