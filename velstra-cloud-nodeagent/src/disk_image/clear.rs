//! Overwriting a part of a block device with zeroes.

use std::path::Path;

use super::{
    confine::{self, Limits, find_program},
    length_of, resolved, written,
};
use crate::{
    file_calls::{on_file, on_file_within},
    host::{HostError, Result},
};

/// The least that is one step, so that a small volume is one or a few.
const STEP_BYTES: u64 = 1 << 30;
const STEPS: u64 = 100;

/// What one call to the kernel covers. It cannot be interrupted, so this is what
/// is still written after somebody has asked for the end.
const CALL_BYTES: u64 = 128 << 20;

/// Where the cleared part may begin: below any sector or page.
const ALIGNED_TO: u64 = 1 << 20;

/// Overwrite `device` with zeroes, from `from` to its end.
///
/// In steps, each in a unit of its own as a conversion has it, so that one that
/// gets no further is noticed. `reached` is told the percentage after each.
/// Whether the device has a fast way to do it is between it and the kernel; what
/// is read afterwards is zeroes either way.
pub(crate) async fn clear(
    blkdiscard: &str,
    device: &Path,
    from: u64,
    reached: impl Fn(u8),
) -> Result<()> {
    confine::stop(device).await?;
    let program = resolved(&find_program(blkdiscard)?)?;
    let (target, end) =
        on_file(device, |device| Ok((resolved(device)?, length_of(device)?))).await?;
    if from >= end {
        return Ok(());
    }
    let limits = Limits::for_clearing(step_of(from, end));
    for (at, length) in parts(from, end) {
        let args = [
            "--zeroout".to_string(),
            "--force".into(),
            format!("--step={CALL_BYTES}"),
            format!("--offset={at}"),
            format!("--length={length}"),
        ];
        let args: Vec<_> = args
            .into_iter()
            .map(Into::into)
            .chain([target.clone().into()])
            .collect();
        let disks = (Path::new("/dev/null"), &*target, device);
        confine::run(&program, &args, disks, &limits)
            .await
            .map_err(|why| {
                HostError::failed(format!(
                    "{} could not be cleared from byte {at} on: {why}",
                    device.display()
                ))
            })?;
        let done = u128::from(at + length - from) * 100 / u128::from(end - from);
        reached(done as u8);
    }
    // Before somebody says that it is empty.
    on_file_within(&target, limits.stall, written).await
}

fn step_of(from: u64, end: u64) -> u64 {
    (end.saturating_sub(from) / STEPS)
        .next_multiple_of(CALL_BYTES)
        .max(STEP_BYTES)
}

/// Where each step begins, and how long it is.
fn parts(from: u64, end: u64) -> impl Iterator<Item = (u64, u64)> {
    let from = from - from % ALIGNED_TO;
    let step = step_of(from, end);
    (from..end)
        .step_by(usize::try_from(step).unwrap_or(usize::MAX))
        .map(move |at| (at, step.min(end - at)))
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: u64 = 1 << 30;

    #[test]
    fn the_steps_cover_everything_once() {
        for (from, end) in [
            (0, GIB),
            (0, 4 << 20),
            (700, 10 * GIB),
            (3 * GIB + 1, 5000 * GIB),
            (5 * GIB, 5 * GIB),
        ] {
            let parts: Vec<_> = parts(from, end).collect();
            assert!(parts.len() as u64 <= STEPS, "{} steps", parts.len());
            let mut at = from - from % ALIGNED_TO;
            for (begins, length) in parts {
                assert_eq!(begins, at);
                assert!(length > 0);
                at += length;
            }
            assert_eq!(at, end.max(from - from % ALIGNED_TO));
        }
    }
}
