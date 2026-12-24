//! Who is in each security group.
//!
//! Worked out in two places, and by the same rule: centrally, for the machines
//! that enforce a group and see no ports but their own, and by a machine that
//! reads the store itself.

use std::collections::{BTreeMap, BTreeSet};

use crate::{
    meta::ResourceName,
    network::{host_address, parse_mac, self_made},
    unread::{Told, Unread},
};

/// Every group's members, from one walk over the ports.
#[derive(Clone, Debug, Default)]
pub struct Members {
    /// Group name to the addresses of the ports in it.
    addresses: BTreeMap<String, Vec<String>>,
    /// Groups with a port in them whose address nobody can tell.
    in_doubt: BTreeSet<String>,
    /// Projects with a port that may be in any of their groups.
    projects_in_doubt: BTreeSet<String>,
}

/// Whether a port is in the project of a group. A port of another project may
/// name the group, and is not in it for that.
fn is_beside(port: &str, group: &str) -> bool {
    let project = |name| ResourceName::parse(name).ok()?.project().map(String::from);
    project(port).is_some_and(|of| project(group) == Some(of))
}

/// The collection a name is in: everything before its own two segments.
fn parent_of(name: &str) -> &str {
    name.rsplitn(3, '/').nth(2).unwrap_or_default()
}

impl Members {
    /// A port with this address and MAC is in these groups, as far as they are
    /// of its own project.
    ///
    /// On IPv6 the guest may be using the address it makes for itself, so that
    /// one is a member as well. Whether its subnet lets it make one is not asked:
    /// where it does not, nobody sends from that address.
    pub fn add<'a>(
        &mut self,
        port: &str,
        address: &str,
        mac: Option<&str>,
        groups: impl IntoIterator<Item = &'a str>,
    ) {
        let made = host_address(address)
            .zip(mac.and_then(parse_mac))
            .and_then(|(given, mac)| self_made(given, &mac))
            .map(|made| made.to_string())
            .filter(|made| made != address);
        let own = groups.into_iter().filter(|group| is_beside(port, group));
        for group in own.collect::<BTreeSet<_>>() {
            let members = self.addresses.entry(group.to_string()).or_default();
            members.push(address.to_string());
            members.extend(made.clone());
        }
    }

    /// A port nobody can read is in its groups all the same, and mostly it can
    /// still be told which and with what address. Only what cannot be told
    /// leaves a group in doubt: one port of one project is no reason for every
    /// machine in the cell to stop working its rules out.
    pub fn add_unread(&mut self, port: &Unread) {
        let groups = match port.texts("spec/security_groups") {
            Told::Is(groups) => groups.into_iter().filter(|g| port.is_beside(g)),
            Told::Nothing => return,
            Told::Unknown => {
                self.projects_in_doubt
                    .insert(parent_of(&port.name).to_string());
                return;
            }
        };
        match port.text("spec/address") {
            Told::Is(address) => match port.text("spec/mac") {
                Told::Is(mac) => self.add(&port.name, address, Some(mac), groups),
                Told::Unknown if host_address(address).is_some_and(|a| a.is_ipv6()) => {
                    self.in_doubt.extend(groups.map(String::from))
                }
                Told::Nothing | Told::Unknown => self.add(&port.name, address, None, groups),
            },
            Told::Nothing => {}
            Told::Unknown => self.in_doubt.extend(groups.map(String::from)),
        }
    }

    /// The addresses in this group, or `None` when they cannot all be told.
    pub fn of(&self, group: &str) -> Option<&[String]> {
        if self.in_doubt.contains(group) || self.projects_in_doubt.contains(parent_of(group)) {
            return None;
        }
        Some(self.addresses.get(group).map_or(&[], Vec::as_slice))
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const GROUP: &str = "projects/p1/security-groups/web";

    fn with(spec: serde_json::Value) -> Members {
        let mut members = Members::default();
        members.add("projects/p1/ports/w0", "10.0.0.5", None, [GROUP]);
        members.add_unread(&Unread::document(
            "projects/p1/ports/w1",
            json!({ "spec": spec }),
        ));
        members
    }

    /// Neither does one that cannot be read leave the group in doubt.
    #[test]
    fn a_port_of_another_project_is_no_member() {
        let mut members = Members::default();
        members.add("projects/p1/ports/a", "10.0.0.5", None, [GROUP]);
        members.add("projects/p2/ports/a", "10.0.0.6", None, [GROUP]);
        members.add("projects/p10/ports/a", "10.0.0.7", None, [GROUP]);
        for spec in [
            json!({"security_groups": [GROUP], "address": "10.0.0.8"}),
            json!({"security_groups": [GROUP]}),
        ] {
            members.add_unread(&Unread::document(
                "projects/p2/ports/w1",
                json!({ "spec": spec }),
            ));
        }
        assert_eq!(members.of(GROUP).unwrap(), ["10.0.0.5"]);
    }

    #[test]
    fn an_unreadable_port_that_says_enough_is_a_member() {
        let members = with(json!({"security_groups": [GROUP], "address": "10.0.0.6"}));
        assert_eq!(members.of(GROUP).unwrap(), ["10.0.0.5", "10.0.0.6"]);
    }

    /// Nothing tells an IPv6 guest which address the platform gave it, so it
    /// sends from the one it made.
    #[test]
    fn an_ipv6_member_is_known_by_the_address_it_makes_for_itself() {
        let mac = "52:54:00:12:34:56";
        let mut members = Members::default();
        members.add("projects/p1/ports/w0", "fd00:10::5", Some(mac), [GROUP]);
        members.add("projects/p1/ports/w0", "10.0.0.5", Some(mac), [GROUP]);
        let made = "fd00:10::5054:ff:fe12:3456";
        assert_eq!(members.of(GROUP).unwrap(), ["fd00:10::5", made, "10.0.0.5"]);
        let unread = |spec| Unread::document("projects/p1/ports/w1", json!({ "spec": spec }));
        let whose = |mac| json!({"security_groups": [GROUP], "address": "fd00:10::6", "mac": mac});
        members.add_unread(&unread(whose(json!("52:54:00:12:34:57"))));
        assert_eq!(members.of(GROUP).unwrap().len(), 5);
        members.add_unread(&unread(whose(json!(7))));
        assert_eq!(members.of(GROUP), None);
    }

    #[test]
    fn a_member_without_an_address_leaves_its_group_in_doubt_and_no_other() {
        let members = with(json!({"security_groups": [GROUP]}));
        assert_eq!(members.of(GROUP), None);
        assert!(members.of("projects/p1/security-groups/db").is_some());
    }

    #[test]
    fn a_port_that_does_not_say_its_groups_leaves_those_of_its_project_in_doubt() {
        let members = with(json!({"address": "10.0.0.6"}));
        assert_eq!(members.of(GROUP), None);
        assert!(members.of("projects/p2/security-groups/web").is_some());
    }
}
