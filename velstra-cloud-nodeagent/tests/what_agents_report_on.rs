//! What an agent writes a status on, the API has to take from it.

use std::collections::BTreeSet;

use velstra_cloud_model::assignment::{Assignee, reports_on};

/// The kinds named right after `before`, in the part of a source that is no test.
fn kinds<'a>(source: &'a str, before: &str) -> BTreeSet<&'a str> {
    let code = source.split("#[cfg(test)]").next().unwrap();
    let named = code.split(before).skip(1);
    named.map(|rest| rest.split('"').next().unwrap()).collect()
}

#[test]
fn an_agent_may_report_on_every_kind_it_writes() {
    let mut of_a_node = kinds(include_str!("../src/agent/mod.rs"), "&cell, \"");
    of_a_node.extend(kinds(include_str!("../src/console.rs"), ".write_status(\""));
    let of_a_pool = kinds(include_str!("../src/pool.rs"), "&cell, \"");
    assert!(of_a_node.contains("console-sessions"), "{of_a_node:?}");
    assert!(of_a_node.len() >= 8, "{of_a_node:?}");
    assert!(of_a_pool.len() >= 5, "{of_a_pool:?}");
    let node = Assignee::Node("one".into());
    let pool = Assignee::Pool("one".into());
    for (agent, other, kinds) in [(&node, &pool, of_a_node), (&pool, &node, of_a_pool)] {
        for kind in kinds {
            assert!(reports_on(agent, kind), "{agent:?} writes {kind}");
            assert!(!reports_on(other, kind), "{other:?} does not write {kind}");
        }
    }
}
