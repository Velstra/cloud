//! Whether a node can judge what its guests send and receive, as the node says it.
//!
//! A node that cannot starts no guest that needs it to. So nobody sends one there:
//! this is the one reading of that condition, for placement, for a move and for the
//! room a cell has left.

use std::fmt;

use crate::{
    meta::{ConditionStatus, condition},
    resources::Node,
};

/// The condition on the node.
pub const GUESTS_FILTERED: &str = "GuestsFiltered";

/// Reasons for `GuestsFiltered=False`. After the first two no guest may be started,
/// after the third none with rules. After `PortsShut` only the ports the message names
/// are shut, and after `SegmentsHeld` none is: the segments it names could not be set
/// up again and work as before. With both the node takes guests like any other.
pub const NOT_GUARDED: &str = "NotGuarded";
pub const NOT_WRITTEN: &str = "NotWritten";
pub const MODULE_MISSING: &str = "ModuleMissing";
pub const PORTS_SHUT: &str = "PortsShut";
pub const SEGMENTS_HELD: &str = "SegmentsHeld";

/// Why a node takes no guest, or none with rules. Says nothing of what the node
/// itself wrote: this is read by tenants, and that may name somebody else's port.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CannotFilter {
    NotGuarded,
    NotWritten,
    ModuleMissing,
}

impl CannotFilter {
    pub fn reason(self) -> &'static str {
        match self {
            Self::NotGuarded => NOT_GUARDED,
            Self::NotWritten => NOT_WRITTEN,
            Self::ModuleMissing => MODULE_MISSING,
        }
    }
}

impl fmt::Display for CannotFilter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let what = match self {
            Self::NotGuarded | Self::NotWritten => {
                "it cannot put its firewall in force and starts no guest"
            }
            Self::ModuleMissing => "it cannot apply security-group rules to its guests",
        };
        write!(f, "{what} ({GUESTS_FILTERED}=False, {})", self.reason())
    }
}

/// Why this node would not start a guest, if it says so. `has_rules` is whether one
/// of the guest's ports is in a security group.
pub fn cannot_take(node: &Node, has_rules: bool) -> Option<CannotFilter> {
    let said = condition(&node.status.conditions, GUESTS_FILTERED)
        .filter(|c| c.status == ConditionStatus::False)?;
    match said.reason.as_str() {
        NOT_GUARDED => Some(CannotFilter::NotGuarded),
        NOT_WRITTEN => Some(CannotFilter::NotWritten),
        MODULE_MISSING if has_rules => Some(CannotFilter::ModuleMissing),
        _ => None,
    }
}
