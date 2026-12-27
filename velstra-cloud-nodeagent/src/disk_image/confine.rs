//! Running one conversion: what it may see and take, and when it ends. Clearing a
//! device is one as well, from nothing.
//!
//! It runs in a unit of its own, which the system's manager owns. So its end has
//! to be arranged: the unit is named after what it writes and stopped before
//! another one writes there, when nobody waits for it any more, and with the
//! agent's own unit.

use std::{
    ffi::OsString,
    os::unix::fs::{FileTypeExt, MetadataExt},
    path::{Path, PathBuf},
    process::Stdio,
    sync::Once,
    time::Duration,
};

use sha2::{Digest, Sha256};
use tokio::{io::AsyncReadExt, process::Command};
use velstra_cloud_model::resources::ImageFormat;

use crate::{
    file_calls::on_file,
    host::{HostError, Result},
};

/// `qemu-img convert` works in a few buffers of 2 MiB. The pages it read and
/// wrote count too, and are given back when they are needed.
const MEMORY_BYTES: u64 = 1 << 30;

/// The longest a conversion may go without getting further. It reports each
/// percent, so this is a start and then a percent of the disk at a rate below
/// what any storage worth the name does.
const STALL_BASE: Duration = Duration::from_secs(30 * 60);
const SLOWEST_BYTES_PER_SECOND: u64 = 1 << 20;

/// What a qcow2 needs beside the data itself, generously.
const METADATA_BYTES: u64 = 64 << 20;
const METADATA_SHARE: u64 = 100;

/// What `systemctl stop` answers about a unit there is none of.
const NOT_LOADED: i32 = 5;
const STOPS_WITHIN: Duration = Duration::from_secs(30);

/// As much of what a program says as anybody needs.
const MOST_TEXT: usize = 64 << 10;

/// Where a program and its libraries are, on Debian and on NixOS.
const PROGRAM_PATHS: [&str; 7] = [
    "/usr",
    "/bin",
    "/lib",
    "/lib64",
    "/nix/store",
    "/etc/ld.so.cache",
    "/etc/alternatives",
];

/// What every conversion is held to, whatever it converts.
const FIXED: [&str; 15] = [
    "TemporaryFileSystem=/",
    // `qemu-img` tries out its file locks on it, and complains without.
    "BindReadOnlyPaths=/dev/null",
    "PrivateNetwork=yes",
    "RestrictAddressFamilies=AF_UNIX",
    "CapabilityBoundingSet=CAP_DAC_OVERRIDE",
    "NoNewPrivileges=yes",
    "RestrictNamespaces=yes",
    "RestrictSUIDSGID=yes",
    "SystemCallFilter=@system-service",
    "SystemCallArchitectures=native",
    "DevicePolicy=closed",
    "TasksMax=256",
    "MemorySwapMax=0",
    "TimeoutStopSec=10",
    // A service that ends by SIGTERM has succeeded, as systemd sees it, and
    // half a disk must never count as a whole one.
    "KillSignal=SIGKILL",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Limits {
    /// Without getting further, not altogether.
    pub stall: Duration,
    /// Whether the program says how far it is. One that does not is a single
    /// step, and has got no further until it ends.
    pub is_reported: bool,
    pub output_bytes: u64,
    pub memory_bytes: u64,
}

impl Limits {
    pub fn for_disk(bytes: u64, to: ImageFormat) -> Self {
        let metadata = match to {
            ImageFormat::Raw => 0,
            ImageFormat::Qcow2 => METADATA_BYTES + bytes / METADATA_SHARE,
        };
        Self {
            stall: STALL_BASE + Duration::from_secs(bytes / 100 / SLOWEST_BYTES_PER_SECOND),
            // A volume's header is this platform's own, and may still be damaged.
            output_bytes: bytes
                .checked_next_multiple_of(4096)
                .unwrap_or(u64::MAX)
                .saturating_add(metadata),
            memory_bytes: MEMORY_BYTES,
            is_reported: true,
        }
    }

    /// For writing `bytes` of zeroes in one step.
    pub fn for_clearing(bytes: u64) -> Self {
        Self {
            stall: STALL_BASE + Duration::from_secs(bytes / SLOWEST_BYTES_PER_SECOND),
            output_bytes: bytes,
            memory_bytes: MEMORY_BYTES,
            is_reported: false,
        }
    }

    /// For an output that stays in memory. Its pages cannot be given back, so a
    /// disk larger than the limit would never be finished; how large it may get
    /// is limited all the same.
    fn with_output_in_memory(self) -> Self {
        Self {
            memory_bytes: self.memory_bytes.saturating_add(self.output_bytes),
            ..self
        }
    }
}

/// Whether what is written to `file` stays in memory. Blocks.
pub(super) fn is_in_memory(file: &Path) -> std::io::Result<bool> {
    // TMPFS_MAGIC and RAMFS_MAGIC of the kernel's `magic.h`.
    const IN_MEMORY: [i64; 2] = [0x0102_1994, 0x8584_58f6];
    Ok(IN_MEMORY.contains(&(rustix::fs::statfs(file)?.f_type as i64)))
}

/// The unit that writes `target`: always the same one, so it can be found again
/// by an agent that did not start it.
pub(super) fn unit_for(target: &Path) -> String {
    let digest = Sha256::digest(target.as_os_str().as_encoded_bytes());
    let short: String = digest[..16].iter().map(|b| format!("{b:02x}")).collect();
    format!("velstra-convert-{short}.service")
}

/// End whatever still writes `target`, and only then return.
pub(super) async fn stop(target: &Path) -> Result<()> {
    if !can_confine() {
        return Ok(());
    }
    let unit = unit_for(target);
    let stopped = Command::new("systemctl")
        .args(["stop", &unit])
        .stdin(Stdio::null())
        .output();
    let trouble = match tokio::time::timeout(STOPS_WITHIN, stopped).await {
        Ok(Ok(done)) if done.status.success() || done.status.code() == Some(NOT_LOADED) => {
            return Ok(());
        }
        Ok(Ok(done)) => String::from_utf8_lossy(&done.stderr).trim().to_string(),
        Ok(Err(e)) => e.to_string(),
        Err(_) => "it does not stop".into(),
    };
    Err(HostError::failed(format!(
        "an earlier conversion to {} ({unit}) could not be stopped: {trouble}",
        target.display()
    )))
}

/// Stops the unit when the call that waits for it is dropped.
struct StopWhenDropped(Option<String>);

impl Drop for StopWhenDropped {
    fn drop(&mut self) {
        let Some(unit) = self.0.take() else { return };
        // A thread and not a task: this may be the end of the runtime.
        std::thread::spawn(move || {
            let _ = std::process::Command::new("systemctl")
                .args(["stop", &unit])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        });
    }
}

/// Run `program`, which writes `target` and reports how far it is.
///
/// `place` is `target` as the caller calls it, which is what names the unit.
pub(super) async fn run(
    program: &Path,
    args: &[OsString],
    disks: (&Path, &Path, &Path),
    limits: &Limits,
) -> Result<()> {
    run_for(agent_unit().as_deref(), program, args, disks, limits).await
}

/// The same for the agent that runs in the unit `agent`.
async fn run_for(
    agent: Option<&str>,
    program: &Path,
    args: &[OsString],
    (source, target, place): (&Path, &Path, &Path),
    limits: &Limits,
) -> Result<()> {
    let is_confined = can_confine();
    let mut command = if is_confined {
        let limits = if on_file(target, |file| Ok(is_in_memory(file)?)).await? {
            limits.with_output_in_memory()
        } else {
            *limits
        };
        let mut command = Command::new("systemd-run");
        command
            .arg(format!("--unit={}", unit_for(place)))
            .args(confined(source, target, &limits, agent, is_block_device))
            .arg("--")
            .arg(program)
            .args(args.iter().map(as_written));
        command
    } else {
        say_it_is_not_confined();
        let mut command = Command::new(program);
        command.args(args);
        command
    };
    let mut left_running = StopWhenDropped(is_confined.then(|| unit_for(place)));
    let done = watched(&mut command, limits).await;
    if done.is_ok() {
        left_running.0 = None;
    } else if is_confined {
        // Before the caller removes what it wrote.
        stop(place).await?;
        left_running.0 = None;
    }
    done
}

/// Wait for a program as long as it gets further.
async fn watched(command: &mut Command, limits: &Limits) -> Result<()> {
    let stall = limits.stall;
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| HostError::failed(format!("it could not be started: {e}")))?;
    let (Some(progress), Some(errors)) = (child.stdout.take(), child.stderr.take()) else {
        return Err(HostError::failed("it could not be listened to"));
    };
    let errors = tokio::spawn(all_of(errors));
    let Some(reached) = until_it_stalls(progress, stall).await else {
        let _ = child.start_kill();
        return Err(HostError::failed(format!(
            "it got no further for {} minutes",
            stall.as_secs() / 60
        )));
    };
    let status = child
        .wait()
        .await
        .map_err(|e| HostError::failed(format!("it could not be waited for: {e}")))?;
    if status.success() && (reached >= 100.0 || !limits.is_reported) {
        return Ok(());
    }
    if status.success() {
        return Err(HostError::failed(format!(
            "it was ended before it was done, at {} %",
            reached.max(0.0)
        )));
    }
    let said = errors.await.unwrap_or_default();
    Err(HostError::failed(match said.trim() {
        "" => ended_in_silence(status),
        said => said.to_string(),
    }))
}

/// Why a program ended that said nothing itself.
///
/// One that a limit ended cannot say so. Neither can one that never started:
/// systemd has codes of its own for what it could not set up around it
/// (systemd.exec(5), "Process Exit Codes").
fn ended_in_silence(status: std::process::ExitStatus) -> String {
    match status.code() {
        Some(code @ 200..=243) => format!(
            "it was not started: systemd could not set up its confinement (status {code}); \
             the journal of this node has the reason"
        ),
        _ => format!(
            "it stopped with {status} and said nothing, as over a limit on its memory or output"
        ),
    }
}

/// How far it was when its output ended, or nothing if it stopped getting
/// further.
///
/// Counts the number and not the lines: the same percent again is no progress.
async fn until_it_stalls(
    mut from: impl tokio::io::AsyncRead + Unpin,
    stall: Duration,
) -> Option<f64> {
    let mut best = -1.0;
    let mut deadline = tokio::time::Instant::now() + stall;
    let mut text = String::new();
    let mut buffer = [0u8; 4096];
    loop {
        match tokio::time::timeout_at(deadline, from.read(&mut buffer)).await {
            Err(_) => return None,
            Ok(Ok(0) | Err(_)) => return Some(best),
            Ok(Ok(read)) => text.push_str(&String::from_utf8_lossy(&buffer[..read])),
        }
        let Some(end) = text.rfind('\r') else {
            if text.len() > MOST_TEXT {
                text.clear();
            }
            continue;
        };
        if let Some(percent) = text[..end].rsplit('\r').find_map(percent)
            && percent > best
        {
            best = percent;
            deadline = tokio::time::Instant::now() + stall;
        }
        text = text.split_off(end + 1);
    }
}

/// `    (12.34/100%)`, which is how `qemu-img -p` says it.
fn percent(line: &str) -> Option<f64> {
    line.trim()
        .strip_prefix('(')?
        .split_once('/')?
        .0
        .parse()
        .ok()
}

/// What it said on its error output, or the start of it.
async fn all_of(from: impl tokio::io::AsyncRead + Unpin) -> String {
    let mut said = Vec::new();
    let _ = from.take(MOST_TEXT as u64).read_to_end(&mut said).await;
    String::from_utf8_lossy(&said).into_owned()
}

/// The options that leave a conversion with its two files and nothing else.
///
/// The user stays root, because an unprivileged one could not open a pool's
/// files without changing who owns them. Of root's capabilities it keeps the one
/// to read an image somebody else owns; what else that would reach is not
/// mounted.
fn confined(
    source: &Path,
    target: &Path,
    limits: &Limits,
    agent: Option<&str>,
    is_device: impl Fn(&Path) -> bool,
) -> Vec<OsString> {
    let mut args: Vec<OsString> = ["--quiet", "--wait", "--collect", "--pipe"]
        .map(OsString::from)
        .to_vec();
    let mut set = |property: String| args.push(format!("--property={property}").into());
    for fixed in FIXED {
        set(fixed.into());
    }
    if let Some(agent) = agent {
        // And not BindsTo, with which restarting the agent starts it again.
        set(format!("StopPropagatedFrom={agent}"));
    }
    set(format!("MemoryMax={}", limits.memory_bytes));
    set(format!("LimitFSIZE={}", limits.output_bytes));
    for path in PROGRAM_PATHS {
        set(format!("BindReadOnlyPaths=-{path}"));
    }
    set(format!("BindReadOnlyPaths={}", unit_path(source)));
    set(format!("BindPaths={}", unit_path(target)));
    for (disk, access) in [(source, "r"), (target, "rw")] {
        if is_device(disk) {
            set(format!("DeviceAllow={} {access}", disk.display()));
        }
    }
    args
}

/// A path as `systemd-run` reads it in a bind option: quoted, because a space or
/// a colon would end it.
fn unit_path(path: &Path) -> String {
    let path = path.display().to_string();
    format!("\"{}\"", path.replace('\\', "\\\\").replace('"', "\\\""))
}

/// An argument that reaches the program as it is written here. The manager puts
/// variables into a unit's arguments; the option not to is newer than Debian 12.
pub(crate) fn as_written(arg: &OsString) -> OsString {
    arg.to_str()
        .map_or_else(|| arg.clone(), |arg| arg.replace('$', "$$").into())
}

/// The service this process runs in, if it runs in one.
fn agent_unit() -> Option<String> {
    service_in(&std::fs::read_to_string("/proc/self/cgroup").ok()?)
}

/// The outermost one, which is the one the system's manager knows.
fn service_in(cgroups: &str) -> Option<String> {
    cgroups
        .lines()
        .find_map(|line| line.strip_prefix("0::"))?
        .split('/')
        .find(|part| part.ends_with(".service"))
        .map(str::to_string)
}

/// Whether this process may ask the system's manager for a unit.
///
/// A development agent runs without root and a test without systemd. Both only
/// ever convert what the same person put there.
pub(super) fn can_confine() -> bool {
    Path::new("/run/systemd/system").is_dir()
        && std::fs::metadata("/proc/self").is_ok_and(|me| me.uid() == 0)
}

fn say_it_is_not_confined() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        tracing::warn!(
            "disks are converted without a unit of their own, because this agent does not run \
             as root under systemd"
        );
    });
}

fn is_block_device(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|m| m.file_type().is_block_device())
}

/// A transient unit does not inherit this process's `PATH`.
pub(super) fn find_program(name: &str) -> Result<PathBuf> {
    if name.contains('/') {
        return Ok(name.into());
    }
    std::env::var_os("PATH")
        .and_then(|paths| {
            std::env::split_paths(&paths)
                .map(|dir| dir.join(name))
                .find(|candidate| candidate.is_file())
        })
        .ok_or_else(|| HostError::failed(format!("{name} is not installed on this machine")))
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: u64 = 1 << 30;

    /// 226 is a namespace systemd could not make. No limit was reached.
    #[test]
    fn a_program_that_never_started_was_not_over_a_limit() {
        use std::os::unix::process::ExitStatusExt;
        let ended = |code: i32| ended_in_silence(std::process::ExitStatus::from_raw(code << 8));
        assert!(ended(226).contains("not started"), "{}", ended(226));
        assert!(!ended(226).contains("limit"), "{}", ended(226));
        for by_a_limit in [1, 255] {
            assert!(ended(by_a_limit).contains("limit"), "{}", ended(by_a_limit));
        }
    }

    /// Room enough, and this long without getting further.
    fn within(stall: Duration) -> Limits {
        Limits {
            stall,
            ..Limits::for_disk(1 << 20, ImageFormat::Raw)
        }
    }

    fn shell(script: &str) -> Command {
        let mut command = Command::new("sh");
        command.args(["-c", script]);
        command
    }

    #[test]
    fn a_confined_conversion_has_its_two_files_and_its_limits() {
        let limits = Limits::for_disk(10 * GIB, ImageFormat::Raw);
        assert_eq!(limits.output_bytes, 10 * GIB);
        // A percent of 10 GiB at 1 MiB/s, after the start.
        assert_eq!(limits.stall, Duration::from_secs(30 * 60 + 102));
        let args: Vec<String> = confined(
            Path::new("/srv/in: 1"),
            Path::new("/dev/dm-7"),
            &limits,
            Some("agent.service"),
            |path| path.starts_with("/dev"),
        )
        .into_iter()
        .map(|a| a.into_string().unwrap())
        .collect();
        for wanted in [
            "--wait",
            "--property=TemporaryFileSystem=/",
            "--property=BindReadOnlyPaths=/dev/null",
            "--property=PrivateNetwork=yes",
            "--property=RestrictAddressFamilies=AF_UNIX",
            "--property=CapabilityBoundingSet=CAP_DAC_OVERRIDE",
            "--property=NoNewPrivileges=yes",
            "--property=RestrictNamespaces=yes",
            "--property=RestrictSUIDSGID=yes",
            "--property=SystemCallFilter=@system-service",
            "--property=SystemCallArchitectures=native",
            "--property=DevicePolicy=closed",
            "--property=TasksMax=256",
            "--property=MemorySwapMax=0",
            "--property=KillSignal=SIGKILL",
            "--property=MemoryMax=1073741824",
            "--property=StopPropagatedFrom=agent.service",
            "--property=LimitFSIZE=10737418240",
            "--property=BindReadOnlyPaths=\"/srv/in: 1\"",
            "--property=BindPaths=\"/dev/dm-7\"",
            "--property=DeviceAllow=/dev/dm-7 rw",
        ] {
            assert!(args.iter().any(|a| a == wanted), "{wanted} not in {args:?}");
        }
        let devices = args.iter().filter(|a| a.contains("DeviceAllow")).count();
        assert_eq!(devices, 1, "a file is no device: {args:?}");
        let qcow2 = Limits::for_disk(10 * GIB, ImageFormat::Qcow2);
        assert!(qcow2.output_bytes > limits.output_bytes);
    }

    #[test]
    fn a_unit_is_named_after_what_it_writes() {
        let one = unit_for(Path::new("/dev/vg0/velstra-a"));
        assert_eq!(one, unit_for(Path::new("/dev/vg0/velstra-a")));
        assert_ne!(one, unit_for(Path::new("/dev/vg0/velstra-b")));
        assert!(one.starts_with("velstra-convert-") && one.ends_with(".service"));
    }

    #[test]
    fn the_agents_own_unit_is_the_one_the_system_knows() {
        for (cgroups, unit) in [
            ("0::/system.slice/agent.service\n", Some("agent.service")),
            (
                "0::/system.slice/agent.service/sub\n",
                Some("agent.service"),
            ),
            (
                "0::/user.slice/user@0.service/app.slice/a.service\n",
                Some("user@0.service"),
            ),
            ("0::/user.slice/session-1.scope\n", None),
            ("1:name=systemd:/x.service\n", None),
        ] {
            assert_eq!(service_in(cgroups).as_deref(), unit, "{cgroups}");
        }
    }

    #[test]
    fn progress_is_the_number_it_reports() {
        assert_eq!(percent("    (12.34/100%)"), Some(12.34));
        assert_eq!(percent("something else"), None);
    }

    #[tokio::test]
    async fn a_program_that_gets_further_may_take_longer_than_the_limit() {
        let stall = Duration::from_secs(3);
        let started = std::time::Instant::now();
        watched(
            &mut shell(
                "for n in 1 2 3 4 5 100; do printf '    (%s.00/100%%)\\r' $n; sleep 0.7; done",
            ),
            &within(stall),
        )
        .await
        .unwrap();
        assert!(started.elapsed() > stall);
    }

    #[tokio::test]
    async fn one_that_says_the_same_again_is_stopped() {
        let started = std::time::Instant::now();
        let why = watched(
            &mut shell("while :; do printf '    (5.00/100%%)\\r'; sleep 0.1; done"),
            &within(Duration::from_secs(2)),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(why.contains("no further"), "{why}");
        assert!(started.elapsed() < Duration::from_secs(20));
    }

    /// A shell that waits for ever. A unit has no `sleep` everywhere.
    const WAIT: &str = "kill -STOP $$";

    /// Whether the unit that writes `target` is there, once it had time to be.
    async fn is_running(target: &Path, wanted: bool) -> bool {
        for _ in 0..100 {
            let done = Command::new("systemctl")
                .args(["is-active", "--quiet", &unit_for(target)])
                .status()
                .await
                .unwrap();
            if done.success() == wanted {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        false
    }

    #[tokio::test]
    async fn a_unit_ends_with_its_agent() {
        if !can_confine() {
            eprintln!("skipped: needs root and systemd");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let to = dir.path().join("to");
        std::fs::write(&to, b"").unwrap();
        let agent = format!("velstra-test-agent-{}.service", std::process::id());
        let manage = async |args: &[&str]| {
            let done = Command::new(args[0]).args(&args[1..]).status().await;
            assert!(done.unwrap().success(), "{args:?}");
        };
        let unit = format!("--unit={agent}");
        for end in ["restart", "kill", "stop"] {
            manage(&[
                "systemd-run",
                "--quiet",
                "--collect",
                &unit,
                "sleep",
                "1000",
            ])
            .await;
            let call = tokio::spawn({
                let (agent, to) = (agent.clone(), to.clone());
                async move {
                    let wait: [OsString; 2] = ["-c".into(), WAIT.into()];
                    let limits = Limits::for_disk(1 << 20, ImageFormat::Raw);
                    let disks = (Path::new("/dev/null"), &*to, &*to);
                    run_for(Some(&agent), Path::new("/bin/sh"), &wait, disks, &limits).await
                }
            });
            assert!(is_running(&to, true).await, "it did not start");
            manage(&["systemctl", end, &agent]).await;
            assert!(is_running(&to, false).await, "it outlived a {end}");
            call.await.unwrap().unwrap_err();
            assert!(is_running(&to, false).await, "it came back after a {end}");
            let _ = Command::new("systemctl")
                .args(["stop", &agent])
                .status()
                .await;
        }
    }

    /// Only where there is a system manager to ask, which is every node and no
    /// ordinary build machine.
    #[tokio::test]
    async fn a_unit_ends_when_nobody_waits_for_it() {
        if !can_confine() {
            eprintln!("skipped: needs root and systemd");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let (from, to) = (dir.path().join("from"), dir.path().join("to"));
        std::fs::write(&from, b"x").unwrap();
        std::fs::write(&to, b"").unwrap();
        let wait: [OsString; 2] = ["-c".into(), WAIT.into()];
        let patient = within(Duration::from_secs(600));
        let start = |limits: Limits| {
            let (from, to, wait) = (from.clone(), to.clone(), wait.clone());
            tokio::spawn(async move {
                run(Path::new("/bin/sh"), &wait, (&from, &to, &to), &limits).await
            })
        };

        // The call is dropped.
        let call = start(patient);
        assert!(is_running(&to, true).await, "it did not start");
        call.abort();
        assert!(is_running(&to, false).await, "it outlived its call");

        // Another one is about to write the same disk.
        let call = start(patient);
        assert!(is_running(&to, true).await, "it did not start");
        stop(&to).await.unwrap();
        assert!(is_running(&to, false).await, "two of them write one disk");
        call.await.unwrap().unwrap_err();
        stop(&to).await.expect("there is nothing to stop");

        // It gets no further, and has ended by the time that is said.
        let call = start(Limits {
            stall: Duration::from_secs(1),
            ..patient
        });
        let why = call.await.unwrap().unwrap_err().to_string();
        assert!(why.contains("no further"), "{why}");
        let left = Command::new("systemctl")
            .args(["is-active", "--quiet", &unit_for(&to)])
            .status()
            .await
            .unwrap();
        assert!(!left.success());
    }

    #[tokio::test]
    async fn one_that_ends_early_has_not_succeeded() {
        let half = "printf '    (0.00/100%%)\\r    (50.00/100%%)\\r'";
        let why = watched(&mut shell(half), &within(STALL_BASE))
            .await
            .unwrap_err()
            .to_string();
        assert!(why.contains("50 %"), "{why}");
    }

    #[tokio::test]
    async fn one_that_says_nothing_has_succeeded_when_it_ends_so() {
        let limits = Limits::for_clearing(GIB);
        assert_eq!(limits.stall, STALL_BASE + Duration::from_secs(1024));
        watched(&mut shell("true"), &limits).await.unwrap();
        watched(&mut shell("false"), &limits).await.unwrap_err();
        let limits = Limits {
            stall: Duration::from_secs(1),
            ..limits
        };
        let why = watched(&mut shell("sleep 60"), &limits)
            .await
            .unwrap_err()
            .to_string();
        assert!(why.contains("no further"), "{why}");
    }

    #[tokio::test]
    async fn one_that_fails_is_quoted() {
        let why = watched(
            &mut shell("echo no such disk >&2; exit 1"),
            &within(STALL_BASE),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(why.contains("no such disk"), "{why}");
    }
}
