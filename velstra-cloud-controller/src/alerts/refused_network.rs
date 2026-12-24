//! Guests whose network their node does not set up, because the range is its own or
//! somebody else's.
//!
//! Nothing moves such a guest by itself. The alert says what the node said and how to
//! move the guest by hand.

use velstra_cloud_model::{
    meta::{ConditionStatus, condition},
    network::{RANGE_IN_USE, RANGE_ON_NODE, RANGE_RESERVED},
    resources::{Instance, Port},
};

use super::Alert;

pub(super) const RULE: &str = "guest-network-refused";

/// One alert for each guest, whatever number of its ports it is about.
pub fn for_refused_networks(instances: &[Instance], ports: &[Port]) -> Vec<Alert> {
    let refused = |instance: &Instance| {
        let node = instance.status.node.as_deref()?;
        let (port, said) = ports
            .iter()
            .filter(|p| instance.spec.ports.contains(&p.meta.name.to_string()))
            .filter(|p| p.status.node.as_deref() == Some(node))
            .find_map(|p| Some((p, what_it_says(p)?)))?;
        let way_on = match said.reason.as_str() {
            // No node sets that one up.
            RANGE_RESERVED => String::new(),
            _ => how_to_move(instance)?,
        };
        let (guest, port) = (&instance.meta.name, &port.meta.name);
        Some(Alert {
            rule: RULE,
            subject: guest.to_string(),
            message: format!("{guest} on {node}, {port}: {}{way_on}", said.message),
        })
    };
    instances.iter().filter_map(refused).collect()
}

fn what_it_says(port: &Port) -> Option<&velstra_cloud_model::meta::Condition> {
    condition(&port.status.conditions, "Ready")
        .filter(|c| c.status == ConditionStatus::False)
        .filter(|c| [RANGE_ON_NODE, RANGE_IN_USE, RANGE_RESERVED].contains(&c.reason.as_str()))
}

fn how_to_move(instance: &Instance) -> Option<String> {
    let name = instance.meta.name.to_string();
    let project = name.split('/').nth(1)?;
    let id = instance.meta.name.id();
    let velstra = format!("velstra --project {project}");
    Some(format!(
        " The nodes that take it: `{velstra} explain instances {id} migration --mode Reboot`. To \
         move it, with a restart: `{velstra} create migrations {id}-away --set instance={name} \
         --set toNode=NODE --set mode=Reboot`"
    ))
}

#[cfg(test)]
mod tests {
    use velstra_cloud_model::{
        meta::{Condition, Meta, Placement, ResourceName},
        resources::{InstanceSpec, InstanceStatus, PortSpec, PortStatus, Resource},
    };

    use super::*;

    fn meta(name: &str) -> Meta {
        let name = ResourceName::parse(name).unwrap();
        Meta::new(name, Placement::new("eu", "cell-1"))
    }

    fn guest(id: &str, node: Option<&str>) -> Instance {
        let ports = ["a", "b"].map(|n| format!("projects/p1/ports/{id}-{n}"));
        let spec = InstanceSpec {
            ports: ports.to_vec(),
            ..Default::default()
        };
        let status = InstanceStatus {
            node: node.map(str::to_string),
            ..Default::default()
        };
        let name = format!("projects/p1/instances/{id}");
        Resource::new(meta(&name), spec, status)
    }

    fn port(id: &str, node: &str, status: ConditionStatus, reason: &str) -> Port {
        let said = "10.0.0.0/24 overlaps 10.0.0.0/8.";
        let status = PortStatus {
            node: Some(node.into()),
            conditions: vec![Condition::new("Ready", status, reason, said, 1)],
            ..Default::default()
        };
        let name = format!("projects/p1/ports/{id}");
        Resource::new(meta(&name), PortSpec::default(), status)
    }

    #[test]
    fn the_operator_reads_the_reason_and_the_command() {
        let no = ConditionStatus::False;
        for reason in [RANGE_ON_NODE, RANGE_IN_USE] {
            let ports = [
                port("web-a", "hv1", no, reason),
                port("web-b", "hv1", no, reason),
            ];
            let guests = [guest("web", Some("hv1")), guest("other", Some("hv1"))];
            let alerts = for_refused_networks(&guests, &ports);
            assert_eq!(alerts.len(), 1, "{alerts:?}");
            assert_eq!(alerts[0].rule, RULE);
            assert_eq!(alerts[0].subject, "projects/p1/instances/web");
            for part in [
                "web on hv1, projects/p1/ports/web-a: 10.0.0.0/24 overlaps 10.0.0.0/8.",
                "`velstra --project p1 explain instances web migration --mode Reboot`",
                "`velstra --project p1 create migrations web-away \
                 --set instance=projects/p1/instances/web --set toNode=NODE --set mode=Reboot`",
            ] {
                assert!(alerts[0].message.contains(part), "{}", alerts[0].message);
            }
        }
    }

    /// Moving a guest away from a range that no node sets up does not help it.
    #[test]
    fn no_move_is_proposed_for_a_reserved_range() {
        let ports = [port("web-a", "hv1", ConditionStatus::False, RANGE_RESERVED)];
        let alerts = for_refused_networks(&[guest("web", Some("hv1"))], &ports);
        assert_eq!(alerts.len(), 1);
        assert!(!alerts[0].message.contains("migration"), "{alerts:?}");
    }

    #[test]
    fn what_another_node_said_and_other_reasons_are_no_alert() {
        let (yes, no) = (ConditionStatus::True, ConditionStatus::False);
        for (on, port) in [
            // It has moved, and its new node has not looked at the port yet.
            (Some("hv2"), port("web-a", "hv1", no, RANGE_ON_NODE)),
            (None, port("web-a", "hv1", no, RANGE_ON_NODE)),
            (Some("hv1"), port("web-a", "hv1", yes, "Programmed")),
            (Some("hv1"), port("web-a", "hv1", no, "NotProgrammed")),
        ] {
            let alerts = for_refused_networks(&[guest("web", on)], &[port]);
            assert_eq!(alerts, []);
        }
    }
}
