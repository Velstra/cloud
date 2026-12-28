//! Why a guest's VMM failed, and how long it is left alone after that.
//!
//! systemd keeps a unit that has failed, with its result, until it is told to
//! forget it. That is what there is to go by when a VMM ends before anybody
//! could speak to it: it leaves no monitor and nothing on the console.
//!
//! It is forgotten before the unit is started again, because systemd starts no
//! second one of the same name, and when the guest is stopped or deleted.

use std::{
    collections::BTreeMap,
    fmt,
    sync::Mutex,
    time::{Duration, Instant},
};

use crate::{
    ceph_access::without_keys,
    host::{HostError, Result},
    hostfs::{self, Scope},
};

/// Why a VMM ended, in words for whoever owns the guest. What it said itself
/// names paths, pools and users of this node, and is for the node's log.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Cause {
    CpuModel,
    Disk,
    Memory,
    Device,
    Other,
}

impl fmt::Display for Cause {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::CpuModel => "the hypervisor of this node does not know the guest's CPU model",
            Self::Disk => "a disk of the guest could not be opened on this node",
            Self::Memory => "this node does not have enough memory for the guest",
            Self::Device => "a device the guest needs is not available on this node",
            Self::Other => "the hypervisor ended; the operator sees the details",
        })
    }
}

impl Cause {
    fn of(result: &str, said: Option<&str>) -> Self {
        let said = said.unwrap_or_default().to_ascii_lowercase();
        let is_about = |words: &[&str]| words.iter().any(|word| said.contains(word));
        if result == "oom-kill"
            || is_about(&["cannot allocate memory", "cannot set up guest memory"])
        {
            Self::Memory
        } else if result != "exit-code" {
            // Ended from outside. What it said before may be about something else.
            Self::Other
        } else if is_about(&["unable to find cpu model"]) {
            Self::CpuModel
        } else if is_about(&["vfio", "vhost", "/dev/kvm", "/dev/net/tun", "tap"]) {
            Self::Device
        } else if is_about(&["-drive ", "-blockdev ", "could not open '", "disk"]) {
            Self::Disk
        } else {
            Self::Other
        }
    }
}

/// How a unit failed.
struct Failure {
    /// Which run of the unit it was, as systemd names it.
    run: String,
    lasted: Duration,
    cause: Cause,
    /// For the operator.
    details: String,
}

async fn failure_of(scope: Scope, unit: &str) -> Option<Failure> {
    let of = hostfs::unit_properties(
        scope,
        unit,
        &[
            "ActiveState",
            "Result",
            "ExecMainStatus",
            "InvocationID",
            "ExecMainStartTimestamp",
            "ExecMainStartTimestampMonotonic",
            "ExecMainExitTimestampMonotonic",
        ],
    )
    .await?;
    if of.get("ActiveState")? != "failed" {
        return None;
    }
    // In microseconds since this machine started.
    let at = |property| of.get(property)?.parse::<u64>().ok();
    let started = at("ExecMainStartTimestampMonotonic").unwrap_or(0);
    let ended = at("ExecMainExitTimestampMonotonic").unwrap_or(0);
    let run = of.get("InvocationID")?.clone();
    let said = what_it_said(scope, unit, of.get("ExecMainStartTimestamp")?).await;
    Some(Failure {
        run,
        lasted: Duration::from_micros(ended.saturating_sub(started)),
        cause: Cause::of(of.get("Result")?, last_words(&said).as_deref()),
        details: details(of.get("Result")?, of.get("ExecMainStatus")?, &said),
    })
}

/// The journal is a little behind the end of a process.
async fn what_it_said(scope: Scope, unit: &str, start: &str) -> String {
    for _ in 0..3 {
        let said = hostfs::unit_output(scope, unit, start).await;
        if !said.trim().is_empty() {
            return said;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    String::new()
}

/// A VMM that gave up said why. One that was ended from outside did not, and
/// what it said before may be about something else.
fn details(result: &str, status: &str, said: &str) -> String {
    match last_words(said).map(|words| without_keys(&words)) {
        Some(words) if result == "exit-code" => words,
        Some(words) => {
            format!("the hypervisor ended ({result}, status {status}) and last said: {words}")
        }
        None => format!("the hypervisor ended ({result}, status {status}) without saying why"),
    }
}

/// The line of a VMM's output that says most about its end: its chain of causes,
/// or else its own last line, or else the last one that begins with "error", or
/// else the last one.
fn last_words(output: &str) -> Option<String> {
    let lines: Vec<&str> = output
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    let last = |is: fn(&str) -> bool| lines.iter().rev().find(|line| is(line));
    let words = chain_of_causes(&lines).or_else(|| {
        last(is_from_the_vmm)
            .or_else(|| last(is_error))
            .or_else(|| lines.last())
            .map(|line| line.to_string())
    })?;
    Some(
        words
            .chars()
            .filter(|c| !c.is_control())
            .take(500)
            .collect(),
    )
}

/// As Cloud Hypervisor and `ch-remote` end: a heading, and the causes numbered.
fn chain_of_causes(lines: &[&str]) -> Option<String> {
    let heading = lines
        .iter()
        .rposition(|line| line.ends_with("chain of errors:"))?;
    let causes: Vec<&str> = lines[heading + 1..]
        .iter()
        .map_while(|line| line.split_once(": "))
        .take_while(|(number, _)| number.parse::<u32>().is_ok())
        .map(|(_, cause)| cause)
        .collect();
    (!causes.is_empty()).then(|| causes.join(": "))
}

fn is_from_the_vmm(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    (lower.starts_with("qemu-system-") || lower.starts_with("cloud-hypervisor:"))
        && !["warning:", " warn:", " info:"]
            .iter()
            .any(|level| lower.contains(level))
}

fn is_error(line: &str) -> bool {
    line.to_ascii_lowercase().starts_with("error")
}

/// A VMM that ran this long has not failed again because of what it was started
/// with.
const LONG: Duration = Duration::from_secs(600);
const FIRST_WAIT: Duration = Duration::from_secs(10);
const LONGEST_WAIT: Duration = Duration::from_secs(300);

/// At once the first time, and then twice as long each time.
fn wait_after(failures: u32) -> Duration {
    match failures {
        0 | 1 => Duration::ZERO,
        n => (FIRST_WAIT * 2u32.pow((n - 2).min(5))).min(LONGEST_WAIT),
    }
}

/// The units that have failed one time after the other, by name. Kept in memory:
/// an agent that starts anew tries anew.
#[derive(Default)]
pub struct Failures(Mutex<BTreeMap<String, Series>>);

#[derive(Clone)]
struct Series {
    run: String,
    failures: u32,
    seen: Instant,
    cause: Cause,
}

impl Failures {
    /// Why the VMM in `unit` failed. `None` when it did not, when there is no
    /// such unit, and when systemd cannot be asked: none of them is a failure.
    pub async fn seen(&self, scope: Scope, unit: &str) -> Option<String> {
        let failure = failure_of(scope, unit).await?;
        self.note(unit, &failure, Instant::now());
        Some(failure.cause.to_string())
    }

    /// Before `unit` is started. An error, with the reason, while it is too
    /// early for the next attempt.
    pub async fn may_start(&self, scope: Scope, unit: &str) -> Result<()> {
        if let Some(failure) = failure_of(scope, unit).await {
            self.note(unit, &failure, Instant::now());
        }
        self.is_due(unit, Instant::now())
    }

    /// After it was started: whether it is over already. An error, with the
    /// reason, when it failed.
    pub async fn is_over(&self, scope: Scope, unit: &str) -> Result<bool> {
        let Some(state) = hostfs::unit_property(scope, unit, "ActiveState").await else {
            return Ok(false);
        };
        match failure_of(scope, unit).await {
            Some(failure) => {
                self.note(unit, &failure, Instant::now());
                Err(HostError::failed(failure.cause))
            }
            None => Ok(state == "inactive"),
        }
    }

    /// Somebody stopped it, so the next start is not one more attempt.
    pub fn forget(&self, units: &[String]) {
        let mut series = self.0.lock().unwrap();
        for unit in units {
            series.remove(unit);
        }
    }

    /// Each run once, in the log as well.
    fn note(&self, unit: &str, failure: &Failure, now: Instant) {
        let mut series = self.0.lock().unwrap();
        let before = series.get(unit);
        if before.is_some_and(|before| before.run == failure.run) {
            return;
        }
        let failures = match before {
            Some(before) if failure.lasted < LONG => before.failures.saturating_add(1),
            _ => 1,
        };
        let next = Series {
            run: failure.run.clone(),
            failures,
            seen: now,
            cause: failure.cause,
        };
        tracing::warn!(
            instance = %instance_of(unit),
            unit,
            failures,
            details = %failure.details,
            "the hypervisor of a guest failed"
        );
        series.insert(unit.to_string(), next);
    }

    fn is_due(&self, unit: &str, now: Instant) -> Result<()> {
        let Some(last) = self.0.lock().unwrap().get(unit).cloned() else {
            return Ok(());
        };
        let wait = wait_after(last.failures);
        if now - last.seen >= wait {
            return Ok(());
        }
        // The same for as long as it waits: a status is written when it changes.
        Err(HostError::failed(format!(
            "{} (failed {} times in a row; the next attempt is {} s after the last)",
            last.cause,
            last.failures,
            wait.as_secs()
        )))
    }
}

/// Whose unit it is: `velstra-<what>-<the instance's name>`.
fn instance_of(unit: &str) -> String {
    let name = unit.splitn(3, '-').nth(2).unwrap_or(unit);
    hostfs::from_unit_slug(name)
}

/// What a guest that has failed is shown with: what it wrote, and why its VMM
/// ended.
pub fn with_reason(console: String, why: Option<String>) -> String {
    match why {
        Some(why) if console.is_empty() => why,
        Some(why) => format!("{}\n{why}", console.trim_end()),
        None => console,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_line_that_says_most_is_the_one_shown() {
        for (output, shown) in [
            (
                "qemu-system-x86_64: -drive file.driver=rbd,file.pool=volumes: error connecting: Input/output error\n",
                "qemu-system-x86_64: -drive file.driver=rbd,file.pool=volumes: error connecting: Input/output error",
            ),
            // No word for "error" in it, and a warning before it that has one.
            (
                "qemu-system-x86_64: warning: failed to raise a limit\n\
                 qemu-system-x86_64: -device vhost-vsock-pci: Could not open '/dev/vhost-vsock': Permission denied\n",
                "qemu-system-x86_64: -device vhost-vsock-pci: Could not open '/dev/vhost-vsock': Permission denied",
            ),
            (
                "Could not open '/dev/vhost-vsock': Permission denied\n",
                "Could not open '/dev/vhost-vsock': Permission denied",
            ),
            (
                "cloud-hypervisor:   0.039547s: <main> ERROR:src/lib.rs:24 -- Fatal error: VmBoot(..)\n\
                 Error: Cloud Hypervisor exited with the following chain of errors:\n  \
                 0: Error booting VM\n  1: Cannot open kernel file\n  \
                 2: No such file or directory (os error 2)\n\nDebug Info: VmBoot(..)\n",
                "Error booting VM: Cannot open kernel file: No such file or directory (os error 2)",
            ),
            (
                "error: unexpected argument '--no-such-option' found\n\n  \
                 tip: a similar argument exists\n\nFor more information, try '--help'.\n",
                "error: unexpected argument '--no-such-option' found",
            ),
        ] {
            assert_eq!(last_words(output).as_deref(), Some(shown));
            assert_eq!(details("exit-code", "1", output), shown);
        }
        assert_eq!(last_words(" \n\n"), None);
    }

    #[test]
    fn one_that_was_ended_from_outside_says_so() {
        assert_eq!(
            details("signal", "9", ""),
            "the hypervisor ended (signal, status 9) without saying why"
        );
        let why = details("oom-kill", "9", "qemu-system-x86_64: hello\n");
        assert!(why.contains("oom-kill") && why.ends_with("last said: qemu-system-x86_64: hello"));
    }

    /// Its owner reads one of a few sentences, whatever the hypervisor said.
    #[test]
    fn the_owner_of_a_guest_is_told_the_cause_and_nothing_of_the_node() {
        for (result, said, cause) in [
            (
                "exit-code",
                "qemu-system-x86_64: unable to find CPU model 'EPYC-v9'",
                Cause::CpuModel,
            ),
            (
                "exit-code",
                "qemu-system-x86_64: -drive file.driver=rbd,file.pool=volumes,file.user=velstra: error connecting: Input/output error",
                Cause::Disk,
            ),
            (
                "exit-code",
                "qemu-system-x86_64: -blockdev driver=host_device,filename=/dev/vg0/root: Failed to get \"write\" lock",
                Cause::Disk,
            ),
            (
                "exit-code",
                "Error booting VM: Cannot open disk path: No such file or directory (os error 2)",
                Cause::Disk,
            ),
            (
                "exit-code",
                "qemu-system-x86_64: cannot set up guest memory 'pc.ram': Cannot allocate memory",
                Cause::Memory,
            ),
            ("oom-kill", "", Cause::Memory),
            (
                "exit-code",
                "qemu-system-x86_64: -device vhost-vsock-pci: Could not open '/dev/vhost-vsock': Permission denied",
                Cause::Device,
            ),
            (
                "exit-code",
                "Error booting VM: Cannot open kernel file: No such file",
                Cause::Other,
            ),
            ("exit-code", "", Cause::Other),
            (
                "signal",
                "qemu-system-x86_64: -drive file=/srv/x: slow",
                Cause::Other,
            ),
        ] {
            assert_eq!(
                Cause::of(result, last_words(said).as_deref()),
                cause,
                "{said}"
            );
            let shown = cause.to_string();
            assert!(!shown.contains('/') && !shown.contains("qemu"), "{shown}");
        }
    }

    #[test]
    fn a_key_of_the_cluster_is_not_repeated_to_the_operator_either() {
        for said in [
            "error parsing file /etc/ceph/ceph.client.velstra.keyring: 'key = c2VjcmV0' line 2",
            "2026-12-24T01:02:03 auth: key=c2VjcmV0",
        ] {
            let why = details("exit-code", "1", said);
            assert!(!why.contains("c2VjcmV0"), "{why}");
            assert!(why.contains("keyring"), "{why}");
        }
    }

    #[test]
    fn a_unit_names_its_instance() {
        for what in ["vm", "in", "recv"] {
            let unit = format!("velstra-{what}-projects_p-1_instances_web-1");
            assert_eq!(instance_of(&unit), "projects/p-1/instances/web-1");
        }
    }

    fn failure(run: u64, lasted: u64) -> Failure {
        Failure {
            run: run.to_string(),
            lasted: Duration::from_secs(lasted),
            cause: Cause::CpuModel,
            details: "no such model".into(),
        }
    }

    #[test]
    fn the_waits_grow_and_end_at_five_minutes() {
        let waits: Vec<u64> = (0..9).map(|n| wait_after(n).as_secs()).collect();
        assert_eq!(waits, [0, 0, 10, 20, 40, 80, 160, 300, 300]);
        assert_eq!(wait_after(u32::MAX), LONGEST_WAIT);
    }

    #[test]
    fn the_first_failure_is_tried_again_at_once_and_the_next_ones_later() {
        let (failures, start) = (Failures::default(), Instant::now());
        let after = |seconds| start + Duration::from_secs(seconds);
        failures.note("u", &failure(1, 0), start);
        assert!(failures.is_due("u", start).is_ok());
        failures.note("u", &failure(2, 0), start);
        // Seen once more, and still the same one.
        failures.note("u", &failure(2, 0), after(5));
        let why = failures.is_due("u", after(9)).unwrap_err().to_string();
        assert!(why.contains("CPU model (failed 2 times"), "{why}");
        assert_eq!(why, failures.is_due("u", start).unwrap_err().to_string());
        assert!(failures.is_due("u", after(10)).is_ok());
        assert!(failures.is_due("another", start).is_ok());
    }

    #[test]
    fn a_long_run_and_a_stop_begin_a_new_series() {
        let (failures, start) = (Failures::default(), Instant::now());
        for run in 1..4 {
            failures.note("u", &failure(run, 0), start);
        }
        assert!(failures.is_due("u", start).is_err());
        failures.note("u", &failure(4, 600), start);
        assert!(failures.is_due("u", start).is_ok());
        failures.note("u", &failure(5, 0), start);
        assert!(failures.is_due("u", start).is_err());
        failures.forget(&["u".to_string()]);
        assert!(failures.is_due("u", start).is_ok());
    }

    #[test]
    fn a_failed_guest_is_shown_with_what_it_wrote_and_why_it_ended() {
        let why = || Some("because".to_string());
        assert_eq!(with_reason(String::new(), why()), "because");
        assert_eq!(with_reason("login:\n".into(), why()), "login:\nbecause");
        assert_eq!(with_reason("login:\n".into(), None), "login:\n");
    }
}
