//! Every name that reaches the API is asked whether its kind lives there.
//!
//! [`velstra_cloud_model::place`] says where. This is where it is asked, before
//! anybody's permission and before anything is looked up or done: the answer is
//! the same whether the object is there or not, and whoever asks.

use velstra_cloud_model::{
    ResourceName,
    place::{self, CellName, Maker},
};

use super::RECORDS_ARE_NOT_WRITTEN_HERE;
use crate::error::{ApiError, ApiResult};

/// Refuse a name its own kind does not have.
pub(super) fn in_place(name: &ResourceName) -> ApiResult<()> {
    Ok(place::check(name.collection(), &name.to_string())?)
}

/// Refuse a name that is not one of `kind`, for a method only that kind has.
pub(super) fn one_of(kind: &str, name: &ResourceName) -> ApiResult<()> {
    in_place(name)?;
    if name.collection() != kind {
        return Err(ApiError::invalid(format!(
            "this is asked of one of the {kind}, and {name} is one of the {}",
            name.collection()
        )));
    }
    Ok(())
}

/// The name of something of the cell's, or the refusal that says why not.
pub(super) fn of_the_cell(kind: &str, name: &ResourceName) -> ApiResult<CellName> {
    one_of(kind, name)?;
    CellName::of(kind, name)
        .ok_or_else(|| ApiError::invalid(format!("{name} is not a name in the cell")))
}

/// Refuse a new object where its kind does not live.
pub(super) fn has_a_place_under(parent: &str, kind: &str) -> ApiResult<()> {
    Ok(place::check_new(kind, parent)?)
}

/// Refuse to look for a kind where none of it can be.
pub(super) fn can_be_under(parent: &str, kind: &str) -> ApiResult<()> {
    Ok(place::check_under(kind, parent)?)
}

/// Refuse to take away what the platform writes itself, bar one: a record of the
/// audit is kept until an operator, having read it, removes it.
pub(super) fn cleared_by_clients(kind: &str) -> ApiResult<()> {
    match kind {
        "audit" => Ok(()),
        _ => made_by_clients(kind),
    }
}

/// Refuse to make or change what the platform writes itself.
///
/// For everybody, an operator of the cell included: these say what happened.
pub(super) fn made_by_clients(kind: &str) -> ApiResult<()> {
    match place::of(kind).map(|k| k.maker) {
        None | Some(Maker::Clients) => Ok(()),
        Some(Maker::Platform) if kind == "usage" => {
            Err(ApiError::invalid(RECORDS_ARE_NOT_WRITTEN_HERE).at("spec"))
        }
        Some(Maker::Platform) if kind == "operations" => Err(ApiError::invalid(
            "operations are minted by the API when it accepts a change, never created directly",
        )),
        Some(Maker::Platform) => Err(ApiError::invalid(format!(
            "{kind} are written by the platform when something happens, and by nobody else"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use velstra_cloud_model::place::KINDS;

    use crate::core::COLLECTIONS;

    #[test]
    fn every_collection_that_is_served_has_a_place() {
        let mut served = COLLECTIONS.to_vec();
        served.sort_unstable();
        let placed: Vec<&str> = KINDS.iter().map(|k| k.name).collect();
        assert_eq!(served, placed);
    }

    /// What asks of a name, by asking whose it is or by asking outright.
    const ASKS: [&str; 6] = [
        "places::",
        "self.authorize(who, ",
        "self.authorize_for(who, ",
        // Which ask, each on its first line.
        "self.patch_once(",
        "self.delete_unless_held(",
        "self.get(name, who)",
    ];

    /// For callers in here. One writes the audit line of what was already done,
    /// and the others read by name from a store that has nothing out of place.
    const AFTERWARDS: [&str; 4] = [
        "record_change",
        "typed",
        "console_endpoint_for",
        "console_is_private",
    ];

    /// A method that takes a name and does not ask is a door that was forgotten.
    #[test]
    fn every_method_that_takes_a_name_asks_first() {
        let source = [
            include_str!("../core.rs"),
            include_str!("consoles.rs"),
            include_str!("half_done.rs"),
            include_str!("maintenance.rs"),
        ]
        .concat();
        let mut seen = 0;
        for method in source.split("\n    pub async fn ").skip(1) {
            let name = method.split(['(', '<']).next().unwrap();
            let body = method.split("\n    }\n").next().unwrap();
            let (takes, does) = body.split_once("{\n").unwrap();
            if !takes.contains(": &ResourceName") || AFTERWARDS.contains(&name) {
                continue;
            }
            seen += 1;
            assert!(ASKS.iter().any(|a| does.contains(a)), "{name} does not ask");
        }
        assert!(seen >= 17, "only {seen} methods were found");
    }
}
