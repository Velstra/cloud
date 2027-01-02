//! When the record of a deleted object may go although its node has not let go of it.
//!
//! A node says `Released` once it has deleted what it had of the object. Until then the
//! object stays and says why. If the node or its storage is gone for good, nobody will ever
//! say so, and an operator of the cell ends the wait with a forced delete. What is left on
//! the machine then has no name in the cell any more, so it is never done by itself.

use crate::{
    ha::{NodeView, what_a_confirmation_says},
    meta::{Condition, condition},
};

/// The reason of `Released` while the node could not delete the files of a guest of which
/// nothing else is left there: no process, and no port.
pub const DISK_NOT_DELETED: &str = "DiskNotDeleted";

/// The reason of `Released` while something else of it is left and cannot be taken down.
pub const NOT_TAKEN_DOWN: &str = "NotTakenDown";

/// Whether an operator may take away the record of an object that is being deleted, and if
/// not, what has to be done first. `holder` is the node that has it, `view` what is known of
/// that node: nothing if it is not in the cell.
///
/// Never on silence. A guest that runs without a record is found by nobody.
pub fn may_be_forced(
    conditions: &[Condition],
    holder: &str,
    view: Option<&NodeView>,
) -> Result<(), String> {
    let said = condition(conditions, "Released").map(|c| c.reason.as_str());
    let is_off = view.is_none_or(NodeView::is_confirmed_off);
    if said == Some(DISK_NOT_DELETED) || is_off {
        return Ok(());
    }
    Err(format!(
        "{holder} has not said that only files of it are left there, and is not confirmed to be \
         switched off. Wait for the node, or switch it off for good. {}",
        what_a_confirmation_says(holder)
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::meta::{ConditionStatus, Timestamp};

    fn node(confirmed: Option<u64>) -> NodeView {
        NodeView {
            name: "nodes/node-a".into(),
            last_heartbeat: Timestamp(7),
            fence_after_s: 0,
            ready: false,
            fenced_heartbeat: confirmed.map(Timestamp),
        }
    }

    fn says(reason: &str) -> Vec<Condition> {
        let unknown = ConditionStatus::Unknown;
        vec![Condition::new("Released", unknown, reason, "", 1)]
    }

    #[test]
    fn only_a_positive_statement_lets_a_record_go() {
        let silent = node(None);
        for said in [vec![], says("TearingDown"), says(NOT_TAKEN_DOWN)] {
            let refused = may_be_forced(&said, "node-a", Some(&silent)).unwrap_err();
            assert!(refused.contains("switched off"), "{refused}");
            // An old confirmation is none.
            assert!(may_be_forced(&said, "node-a", Some(&node(Some(6)))).is_err());
            assert!(may_be_forced(&said, "node-a", Some(&node(Some(7)))).is_ok());
            assert!(may_be_forced(&said, "node-a", None).is_ok());
        }
        assert!(may_be_forced(&says(DISK_NOT_DELETED), "node-a", Some(&silent)).is_ok());
    }
}
