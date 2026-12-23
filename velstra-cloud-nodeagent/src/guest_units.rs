//! Whether a guest's VMM has ended.
//!
//! A disk has one VMM at a time, so before a guest is started again, and before
//! its disk goes, the units it may run in have to be over. "Not active" is not
//! that: a unit that is still stopping is not active either, and neither is one
//! that systemd could not be asked about.

use crate::{
    host::{HostError, Result},
    hostfs::{self, Scope},
};

/// Whether nothing runs in `unit`. An error when systemd does not say.
pub async fn is_over(scope: Scope, unit: &str) -> Result<bool> {
    match hostfs::unit_property(scope, unit, "ActiveState").await {
        Some(state) => Ok(is_over_in(&state)),
        None => Err(HostError::failed(format!(
            "systemd does not say whether {unit} is still running"
        ))),
    }
}

/// A unit nobody has heard of is `inactive`.
fn is_over_in(state: &str) -> bool {
    matches!(state, "inactive" | "failed")
}

/// Stop these units, and see that they are over.
pub async fn end(scope: Scope, units: &[String]) -> Result<()> {
    for unit in units {
        hostfs::stop_unit(scope, unit).await;
        if !is_over(scope, unit).await? {
            return Err(HostError::failed(format!("{unit} did not stop")));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_unit_that_has_ended_is_over() {
        for state in ["inactive", "failed"] {
            assert!(is_over_in(state), "{state}");
        }
        for state in ["active", "activating", "deactivating", "reloading", ""] {
            assert!(!is_over_in(state), "{state:?}");
        }
    }
}
