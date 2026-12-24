//! Who is in each security group, for the machines that enforce it.
//!
//! The one computed answer an agent gets. The others are presentation, and are
//! kept from machines because an agent writes back what it read; no agent
//! writes a security group. And this one is not presentation: a rule that
//! admits a group is enforced by address, and a node sees no ports but its own.

use serde_json::{Value, json};
use velstra_cloud_model::{members::Members, unread::Unread};

use crate::json::joined;

/// The kind this is an answer about.
pub(crate) const GROUPS: &str = "security-groups";

#[derive(Debug, Default)]
pub(crate) struct Membership(Members);

impl Membership {
    /// From every port in the cell, and those that could not be read.
    pub fn of<'a>(ports: impl IntoIterator<Item = &'a Value>, unreadable: &[Unread]) -> Self {
        let mut found = Members::default();
        for port in ports {
            let spec = &port["spec"];
            let (Some(name), Some(address)) =
                (joined(&port["meta"]["name"]), spec["address"].as_str())
            else {
                continue;
            };
            let groups = spec["security_groups"].as_array().into_iter().flatten();
            found.add(
                &name,
                address,
                spec["mac"].as_str(),
                groups.filter_map(Value::as_str),
            );
        }
        for port in unreadable {
            found.add_unread(port);
        }
        Self(found)
    }

    /// The group with its members in it, or its name when they cannot all be
    /// told.
    pub fn tell(&self, mut group: Value) -> Result<Value, String> {
        let Some(name) = joined(&group["meta"]["name"]) else {
            return Ok(group);
        };
        let Some(members) = self.0.of(&name) else {
            return Err(name);
        };
        group["status"]["members"] = json!(members);
        Ok(group)
    }
}
