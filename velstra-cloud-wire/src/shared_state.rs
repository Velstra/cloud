//! Whether a node shares the directory its guests are in.
//!
//! One answer, asked by the node agent when it starts and by `velstra-cloud-node setup`
//! before it writes a seed.

/// The line of the seed that says it.
pub const SHARED_STATE_KEY: &str = "VELSTRA_SHARED_STATE";

/// What that line says. Only what is clear is taken: a node that wrongly says yes is one
/// a guest is moved to without its disk. The error is a sentence for an operator.
pub fn is_shared(said: &str) -> Result<bool, String> {
    match said {
        "1" | "true" => Ok(true),
        "" | "0" | "false" => Ok(false),
        _ => Err(
            "say 1 or true if other nodes have the directory of the guests mounted as well, \
             and 0 or false if not"
                .to_string(),
        ),
    }
}
