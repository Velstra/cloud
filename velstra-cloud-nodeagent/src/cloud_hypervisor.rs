//! Cloud Hypervisor, one process per guest, under systemd.
//!
//! ## What is true on this machine, and what is not
//!
//! Cloud Hypervisor is **not installed on the machine this was written on**, so
//! everything that requires the binary or a running guest — `start`, `stop`,
//! `delete`, the whole of the migration half, the API calls in
//! [`CloudHypervisorVmm::api`], and `observe` of a live VM — is written from the
//! documented API and has **never been run**. It is marked as such on each
//! method. What *is* exercised by the tests at the bottom of this file, because
//! it needs nothing but a filesystem: the run directory layout and the name
//! encoding, sparse disk creation, image verification, the HTTP framing over the
//! API socket, the shape of the `ch-remote` argument lists, and capacity
//! parsing.
//!
//! ## Why systemd owns the process and not this agent
//!
//! Each guest is started with `systemd-run` into its own transient unit inside
//! a slice. That is not decoration:
//!
//! - **The guest outlives the agent.** Its parent is systemd, so restarting,
//!   upgrading or crashing the agent cannot take a tenant's workload with it.
//!   An agent that forks its VMs as children has an upgrade path that is also
//!   an outage. The same argument applies twice over to a migration, which is
//!   why the receiver and the sender are units too: an agent restarted half way
//!   through a transfer finds it still running.
//! - **The slice is where the limits go.** CPU, memory and IO accounting for
//!   guests belong in one cgroup subtree, separate from the agent's own, so a
//!   busy node throttles guests rather than the thing that manages them.
//! - **systemd is the registry.** After a restart the agent asks systemd which
//!   units exist rather than reading a file it wrote — one source of truth on
//!   the node, and it is the node.
//!
//! ## Why the run directory is not a database
//!
//! `observe` reads the directory, the API socket and systemd. Nothing in it was
//! written to remember a decision: a directory exists because a disk is in it,
//! a socket answers because a VMM is alive, a receiver is ready because its unit
//! is active — and the URL it is listening on is read back out of that unit's
//! own command line. An image file is present *only* after its bytes hashed to
//! the digest in its name, so "cached" cannot be believed into existence.
//!
//! ## The order a migration happens in
//!
//! Not ours, and not negotiable — it is what Cloud Hypervisor documents:
//!
//! 1. The destination starts an empty `cloud-hypervisor --api-socket=…`.
//! 2. The destination runs `ch-remote --api-socket=… receive-migration
//!    receiver_url=<URL>`, which listens until a guest arrives.
//! 3. **Only then** the source runs `ch-remote --api-socket=… send-migration
//!    destination_url=<URL>`.
//!
//! A URL is `unix:/path` (one machine, which is what an in-place VMM upgrade
//! is) or `tcp:host:port` (two machines). TLS is available over TCP and only
//! over TCP. More than one connection is unsupported over a unix socket. The
//! kernel and initramfs must be at the same path on both machines, and the two
//! protocol versions must match or be one apart — which is why the model
//! refuses a version gap before anything is copied.

use std::{
    collections::BTreeSet,
    ffi::OsString,
    path::{Path, PathBuf},
    time::Duration,
};

use async_trait::async_trait;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use velstra_cloud_model::{
    carried::Arriving,
    handover::ReceiverPhase,
    hypervisor::{GuestHypervisor, NodeHypervisor},
    migration::MigrationMode,
    resources::{Capacity, ImageFormat, InstanceState},
};

pub use crate::hostfs::Layout;
use crate::{
    disk_image,
    disk_transfer::DiskHere,
    guest_cgroups::GuestCgroups,
    guest_failures::{Failures, with_reason},
    guest_sockets::{API, INCOMING_API, MIGRATE, RECEIVER_URL, SENT},
    guest_units::{self, Silences},
    host::{
        HostError, HostState, OpenDisk, Receiver, Result, Transfer, VmObservation, VmRequest, Vmm,
    },
    hostfs::{self, Boot, Console, slug, unslug},
    image_fetch::{self, ImageSource},
    old_errors,
    options::{Options, checked_path},
    release_gate::{self, ReleaseGate},
};

/// A guest's unit, the unit of one that arrived by migration, and of one that
/// is on its way out.
const UNIT_PREFIXES: [&str; 3] = ["velstra-vm-", "velstra-in-", "velstra-send-"];

/// How long to wait for a VMM's API socket to appear before giving up on it.
///
/// A receiver has to exist before `ch-remote` can be pointed at it, and the VMM
/// binds its socket a moment after systemd returns. Waiting is bounded so a VMM
/// that never came up is a failure on the object rather than a pass that never
/// ends.
const SOCKET_TIMEOUT: Duration = Duration::from_secs(5);

pub struct CloudHypervisorVmm {
    layout: Layout,
    release: ReleaseGate,
    cgroups: GuestCgroups,
    silences: Silences,
    failures: Failures,
}

/// What a VMM says of its guest.
enum Answer {
    /// `vm.info`.
    Guest(String),
    /// It answers that there is none: before there is one.
    Empty,
    /// It answers, and not whether there is one: an error, as at the very end of
    /// sending one away, or what nobody can read.
    Unclear,
    Silent,
}

impl Answer {
    fn of(raw: &[u8]) -> Self {
        match parse_response(raw) {
            Ok(body) if serde_json::from_str::<serde_json::Value>(&body).is_ok() => {
                Self::Guest(body)
            }
            Err(_) if says_no_guest(raw) => Self::Empty,
            _ => Self::Unclear,
        }
    }
}

/// Whether this is the refusal of a VMM without a guest. Its status is that of
/// other refusals too, so it is known by its reason.
fn says_no_guest(raw: &[u8]) -> bool {
    let text = String::from_utf8_lossy(raw);
    let body = text.split_once("\r\n\r\n").map_or("", |(_, body)| body);
    let reasons: Vec<String> = serde_json::from_str(body).unwrap_or_default();
    reasons.iter().any(|reason| reason == "VM is not created")
}

impl CloudHypervisorVmm {
    pub fn new(layout: Layout) -> Self {
        Self {
            release: ReleaseGate::new(&layout.binary),
            cgroups: GuestCgroups::new(layout.scope, &layout.slice),
            silences: Silences::default(),
            failures: Failures::default(),
            layout,
        }
    }

    pub fn layout(&self) -> &Layout {
        &self.layout
    }

    fn dir(&self, instance: &str) -> PathBuf {
        self.layout.dir(instance)
    }

    fn disk(&self, instance: &str) -> PathBuf {
        self.layout.disk(instance)
    }

    /// The socket the guest's own VMM answers on. See [`crate::guest_sockets`]
    /// for where that is.
    fn socket(&self, instance: &str) -> PathBuf {
        self.layout.socket(instance, API)
    }

    /// The socket a local transfer arrives over. Local means one machine, and
    /// the only reason to move a guest to the machine it is already on is to
    /// hand it to a newer VMM.
    fn migrate_socket(&self, instance: &str) -> PathBuf {
        self.layout.socket(instance, MIGRATE)
    }

    /// The guest's VMM, as started here.
    fn unit(&self, instance: &str) -> String {
        format!("velstra-vm-{}", hostfs::unit_slug(instance))
    }

    /// The VMM an **arriving** guest resumes into, and the socket it answers on.
    ///
    /// Distinct from [`Self::unit`], and it has to be: an in-place VMM upgrade
    /// migrates a guest to the node it is already on, so the outgoing VMM still
    /// holds that unit name and that socket path while the incoming one is being
    /// started. `systemd-run` refuses the name outright — "already loaded or has
    /// a fragment file" — which is how this was found, by running the whole
    /// chain rather than a fake.
    ///
    /// A guest that arrived this way keeps the incoming pair for the rest of its
    /// life on this node. A transient unit cannot be renamed, and pretending
    /// otherwise would mean asking a socket nobody is holding.
    fn incoming_unit(&self, instance: &str) -> String {
        format!("velstra-in-{}", hostfs::unit_slug(instance))
    }

    /// Every unit this guest may run in.
    fn units(&self, instance: &str) -> [String; 2] {
        [self.unit(instance), self.incoming_unit(instance)]
    }

    fn incoming_socket(&self, instance: &str) -> PathBuf {
        self.layout.socket(instance, INCOMING_API)
    }

    /// Whether a guest's directory is all this machine has of it. With shared
    /// storage that is every guest of every other machine: nothing of theirs is
    /// asked, and nothing of theirs is cleared away.
    fn is_elsewhere(&self, instance: &str, units: Option<&BTreeSet<String>>) -> bool {
        let unknown = |unit: String| units.is_some_and(|units| !units.contains(&unit));
        [API, INCOMING_API]
            .iter()
            .all(|name| !self.layout.socket(instance, name).exists())
            && unknown(self.unit(instance))
            && unknown(self.incoming_unit(instance))
            && unknown(self.send_unit(instance))
    }

    /// Whether the guest is in the incoming VMM **yet**.
    ///
    /// A receiver is an *empty* VMM with a `receive-migration` pointed at it.
    /// Counting its socket as the guest would read as "the guest here is broken"
    /// — and a node that believes that restarts a guest which is still running on
    /// the source: two copies, one disk.
    ///
    /// What it listens on is written beside its socket for as long as it waits.
    /// While it does, it does not answer at all; Cloud Hypervisor resumes the
    /// guest when the transfer lands, and `Running` is that moment. The note goes
    /// then, so that a guest which is slow to answer later is not taken for a
    /// receiver again.
    async fn has_arrived(&self, incoming: &Path) -> bool {
        let note = incoming.with_file_name(RECEIVER_URL);
        if !note.exists() {
            return true;
        }
        let is_running = matches!(
            self.ask(incoming).await,
            Answer::Guest(body) if state_of(&body) == InstanceState::Running
        );
        if is_running {
            let _ = std::fs::remove_file(note);
        }
        is_running
    }

    /// What a running guest was started with, asked of its own process.
    async fn running_hypervisor(&self, instance: &str) -> Option<GuestHypervisor> {
        let (_, socket) = self.live(instance).await;
        let answer = self.api_at(&socket, "GET", "/api/v1/vmm.ping", "").await;
        guest_hypervisor(&answer.ok()?)
    }

    async fn ask(&self, socket: &Path) -> Answer {
        let Ok(raw) = self.exchange(socket, "GET", "/api/v1/vm.info", "").await else {
            return Answer::Silent;
        };
        let answer = Answer::of(&raw);
        if matches!(answer, Answer::Guest(_)) {
            self.silences.heard(socket);
        }
        answer
    }

    /// Whether no VMM of this guest is left in either of its units.
    async fn has_ended(&self, instance: &str) -> bool {
        guest_units::are_over(self.layout.scope, &self.units(instance)).await
    }

    /// End the VMM a guest was to arrive in, if it is still only that. It answers
    /// nothing while it waits, so this comes before any question to the guest.
    async fn end_receiver(&self, instance: &str) -> Result<()> {
        // Looked at only where one was set up: a silent guest is not waited for.
        if self.receiver_url(instance).is_some()
            && matches!(self.incoming(instance).await, Incoming::Receiver(_))
        {
            self.end_empty_receiver(instance).await?;
        }
        Ok(())
    }

    /// The VMM before what waits for it, so that nothing lands in between.
    async fn end_empty_receiver(&self, instance: &str) -> Result<()> {
        guest_units::end_empty(self.layout.scope, self.incoming_unit(instance)).await?;
        hostfs::stop_unit(self.layout.scope, &self.receive_unit(instance)).await;
        Ok(())
    }

    /// End the guest wherever it runs. What was noted of a VMM ends with it: the
    /// next one listens in the same place.
    async fn end(&self, instance: &str) -> Result<()> {
        let sockets = [self.socket(instance), self.incoming_socket(instance)];
        guest_units::end(self.layout.scope, &self.units(instance)).await?;
        for socket in &sockets {
            self.silences.heard(socket);
        }
        self.failures.forget(&self.units(instance));
        Ok(())
    }

    /// Before a guest is started: whether it still has to be. One that is here
    /// is left alone, with its sockets. A VMM without one is ended first, the one
    /// it arrived in like the ordinary one, because a disk has one VMM at a time.
    /// One that shows no guest may only be busy, and is given time.
    async fn make_way(&self, instance: &str) -> Result<bool> {
        let mut idle = Vec::new();
        let mut silent = Vec::new();
        let mut is_receiver = false;

        let (unit, socket) = (self.unit(instance), self.socket(instance));
        if guest_units::is_over(self.layout.scope, &unit).await? {
            self.silences.heard(&socket);
        } else {
            match self.ask(&socket).await {
                Answer::Guest(body) if is_held(&body) => return Ok(false),
                Answer::Guest(_) => {}
                Answer::Empty | Answer::Unclear | Answer::Silent => silent.push(socket),
            }
            idle.push(unit);
        }

        let (unit, socket) = (self.incoming_unit(instance), self.incoming_socket(instance));
        match self.incoming(instance).await {
            Incoming::Absent => self.silences.heard(&socket),
            Incoming::Receiver(ReceiverPhase::Receiving) => {
                return Err(HostError::failed(format!(
                    "{instance} is on its way in; it is not started from its disk now"
                )));
            }
            Incoming::Receiver(_) => is_receiver = true,
            Incoming::Guest => {
                if matches!(self.ask(&socket).await, Answer::Guest(body) if is_held(&body)) {
                    return Ok(false);
                }
                idle.push(unit);
            }
            Incoming::Unanswered => {
                silent.push(socket);
                idle.push(unit);
            }
        }
        self.silences.all_missed(&silent, self.layout.patience)?;
        if is_receiver {
            self.end_empty_receiver(instance).await?;
        }
        guest_units::end(self.layout.scope, &idle).await?;
        for socket in &silent {
            self.silences.heard(socket);
        }
        Ok(true)
    }

    /// Which of the two VMMs is this guest's, right now.
    ///
    /// The ordinary pair wins when both are present, which is the state during a
    /// transfer: the guest is still the outgoing one until it is not.
    async fn live(&self, instance: &str) -> (String, PathBuf) {
        let socket = self.socket(instance);
        if !socket.exists() {
            let incoming = self.incoming_socket(instance);
            if incoming.exists() && self.has_arrived(&incoming).await {
                return (self.incoming_unit(instance), incoming);
            }
        }
        (self.unit(instance), socket)
    }

    /// The `ch-remote receive-migration` that waits for a guest. Separate,
    /// because it blocks until the transfer completes and its liveness is the
    /// answer to "is a receiver listening".
    fn receive_unit(&self, instance: &str) -> String {
        format!("velstra-recv-{}", hostfs::unit_slug(instance))
    }

    /// The `ch-remote send-migration` that copies a guest away. Also separate,
    /// and also for its liveness: a transfer under way must not be started a
    /// second time by the next pass.
    fn send_unit(&self, instance: &str) -> String {
        format!("velstra-send-{}", hostfs::unit_slug(instance))
    }

    /// One request to a guest's API socket.
    ///
    /// **Untested:** needs a live Cloud Hypervisor. The framing it builds and
    /// the response parsing it uses are tested separately against bytes.
    async fn api(&self, instance: &str, method: &str, path: &str, body: &str) -> Result<String> {
        let (_, socket) = self.live(instance).await;
        self.api_at(&socket, method, path, body).await
    }

    /// The same, against a socket the caller names.
    ///
    /// Needed because one caller must not go through [`Self::live`]: tearing down
    /// a receiver asks the *incoming* VMM whether it is holding a guest, and
    /// `live` deliberately answers "the ordinary one" while a transfer is still
    /// arriving. Routing that question through it made the teardown decide the
    /// receiver held nothing and kill it a moment after it was started — which
    /// looked exactly like a receiver that never came up.
    async fn api_at(&self, socket: &Path, method: &str, path: &str, body: &str) -> Result<String> {
        parse_response(&self.exchange(socket, method, path, body).await?)
    }

    /// The answer as it came, whatever its status.
    async fn exchange(
        &self,
        socket: &Path,
        method: &str,
        path: &str,
        body: &str,
    ) -> Result<Vec<u8>> {
        let mut stream = tokio::net::UnixStream::connect(&socket)
            .await
            .map_err(|e| {
                HostError::NoAnswer(format!("{} is not answering: {e}", socket.display()))
            })?;
        let broken =
            |e: std::io::Error| HostError::NoAnswer(format!("{} broke off: {e}", socket.display()));
        stream
            .write_all(request(method, path, body).as_bytes())
            .await
            .map_err(broken)?;
        stream.flush().await.map_err(broken)?;
        // Read exactly one response and stop — never to end-of-file.
        //
        // Cloud Hypervisor sends a complete answer and then **keeps the
        // connection open**, `Connection: close` in the request
        // notwithstanding. A `read_to_end` therefore never returns, and because
        // this is called from `observe`, one running guest was enough to wedge
        // the agent's entire pass: the node stops reporting, stops reconciling,
        // stops everything, and says nothing about why. Measured, not guessed:
        // 1272 bytes arrive in milliseconds and the socket then sits there.
        //
        // The timeout is the second line of defence, for a VMM that stops
        // mid-header rather than after it. A local unix socket that has not
        // answered in this long is not going to.
        tokio::time::timeout(API_TIMEOUT, read_one_response(&mut stream))
            .await
            .map_err(|_| {
                HostError::NoAnswer(format!(
                    "{} accepted the connection and did not answer within {:?}",
                    socket.display(),
                    API_TIMEOUT
                ))
            })?
            .map_err(|e| HostError::NoAnswer(format!("{} broke off: {e}", socket.display())))
    }

    /// What is listening here for that guest, if anything.
    ///
    /// **Untested:** needs systemd. The unit is asked whether it is active and
    /// then asked what it was started with — so a receiver that died stops
    /// being ready on the next pass, and one started by a previous agent is
    /// found by this one with its URL intact.
    async fn observe_receiver(&self, instance: &str) -> Option<Receiver> {
        // Read from a file this node wrote, not from the unit that set the
        // receiver up: `ch-remote receive-migration` exits immediately, so by the
        // next pass there is no unit left to ask and its command line — where the
        // URL used to be read from — is gone with it. A receiver's URL is state on
        // this machine for as long as the VMM holding it is up, so that is where
        // it lives.
        let Incoming::Receiver(phase) = self.incoming(instance).await else {
            return None;
        };
        let url = self.receiver_url(instance)?;
        Some(Receiver {
            // Cloud Hypervisor does not tell the receiving side how much has
            // arrived — there is no counter in `vm.info` and none in
            // `ch-remote` — so this node reports nothing rather than inventing
            // progress. An operator watching a large guest move sees the
            // condition change, not a bar.
            phase,
            url,
            received_mib: 0,
            volumes: None,
        })
    }

    /// What a receiver leaves where this machine makes its sockets.
    fn forget_receiver(&self, instance: &str) {
        for name in [INCOMING_API, RECEIVER_URL, MIGRATE] {
            let _ = std::fs::remove_file(self.layout.socket(instance, name));
        }
    }

    /// The URL of the receiver that was set up here, until its guest has run.
    fn receiver_url(&self, instance: &str) -> Option<String> {
        let note = self.incoming_socket(instance).with_file_name(RECEIVER_URL);
        let url = std::fs::read_to_string(note).ok()?;
        let url = url.trim();
        (!url.is_empty()).then(|| url.to_string())
    }

    /// What is in the VMM that guests arrive in.
    ///
    /// It answers no questions while it waits for a guest or takes one in, and
    /// then its own sockets say which. That is why silence alone is not read as
    /// either.
    async fn incoming(&self, instance: &str) -> Incoming {
        let unit = self.incoming_unit(instance);
        let gone = guest_units::is_over(self.layout.scope, &unit).await.ok();
        let url = self.receiver_url(instance);
        if gone == Some(true) {
            return incoming_is(gone, url.is_some(), Default::default(), false, None);
        }
        let sockets = match (
            url.as_deref().and_then(hostfs::port_of),
            hostfs::main_pid(self.layout.scope, &unit).await,
        ) {
            (Some(port), Some(pid)) => {
                tokio::task::spawn_blocking(move || hostfs::port_use(pid, port))
                    .await
                    .unwrap_or_default()
            }
            _ => hostfs::PortUse::default(),
        };
        let answer = if sockets.connected || sockets.listening {
            None
        } else {
            match self.ask(&self.incoming_socket(instance)).await {
                Answer::Guest(body) => Some(vm_state(&body)),
                Answer::Empty => Some(None),
                Answer::Unclear | Answer::Silent => None,
            }
        };
        incoming_is(
            gone,
            url.is_some(),
            sockets,
            self.migrate_socket(instance).exists(),
            answer,
        )
    }

    /// Whether this guest's VMM is in the middle of sending it away.
    ///
    /// `ch-remote send-migration` is back long before the copy is done, so its
    /// unit says nothing. The VMM refuses `vm.counters` for exactly as long as a
    /// transfer has the guest.
    async fn is_sending(&self, socket: &Path) -> bool {
        if !socket.exists() {
            return false;
        }
        match self.api_at(socket, "GET", "/api/v1/vm.counters", "").await {
            Err(e) => says_migrating(&e.to_string()),
            Ok(_) => false,
        }
    }

    /// Start an empty VMM and have it listen.
    async fn open_receiver(&self, instance: &str, dir: &Path, url: &str) -> Result<()> {
        // First of all, so that whoever finds this VMM later knows what it is
        // for, also when this agent ends before it listens.
        std::fs::write(self.layout.socket(instance, RECEIVER_URL), url)?;
        // The VMM, empty, under its own name and socket — see `incoming_unit` for
        // why it cannot be the guest's.
        let socket = self.layout.socket(instance, INCOMING_API);
        let _ = std::fs::remove_file(&socket);
        hostfs::systemd_run(
            &self.layout,
            &self.incoming_unit(instance),
            dir,
            &self.layout.binary,
            &[OsString::from("--api-socket"), socket.clone().into()],
        )
        .await?;
        self.await_socket(&self.incoming_unit(instance), &socket)
            .await?;
        // Then the receiver, which listens until the guest arrives.
        hostfs::systemd_run(
            &self.layout,
            &self.receive_unit(instance),
            dir,
            "ch-remote",
            &receive_args(&self.layout, &socket, url)?,
        )
        .await?;
        self.await_receiver(instance, url).await
    }

    /// The migration ports this machine is already using, read off the units
    /// that are using them.
    async fn ports_in_use(&self, instances: &BTreeSet<String>) -> BTreeSet<u16> {
        let mut taken = BTreeSet::new();
        for instance in instances {
            if let Some(receiver) = self.observe_receiver(instance).await {
                if let Some(port) = hostfs::port_of(&receiver.url) {
                    taken.insert(port);
                }
            }
        }
        taken
    }

    /// `ch-remote` is back before the VMM has bound the port, and until it has,
    /// a receiver looks like one that has failed.
    async fn await_receiver(&self, instance: &str, url: &str) -> Result<()> {
        let (unit, waits) = (self.incoming_unit(instance), self.receive_unit(instance));
        let Some(port) = hostfs::port_of(url) else {
            return match url.strip_prefix("unix:") {
                Some(path) => self.await_socket(&waits, Path::new(path)).await,
                None => Ok(()),
            };
        };
        let deadline = std::time::Instant::now() + SOCKET_TIMEOUT;
        while std::time::Instant::now() < deadline {
            if let Some(pid) = hostfs::main_pid(self.layout.scope, &unit).await {
                let sockets = hostfs::port_use(pid, port);
                if sockets.listening || sockets.connected {
                    return Ok(());
                }
            }
            self.failures.is_over(self.layout.scope, &waits).await?;
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        Err(HostError::failed(format!(
            "nothing listens at {url}; the VMM did not take the receiver"
        )))
    }

    /// Wait for a VMM to bind the API socket it was told to.
    ///
    /// Takes the path rather than the instance, because an arriving guest's VMM
    /// binds a different one — waiting for the wrong socket here would mean
    /// handing `ch-remote` a receiver that is not listening yet.
    ///
    /// **Untested:** needs a live Cloud Hypervisor.
    async fn await_socket(&self, unit: &str, socket: &Path) -> Result<()> {
        let deadline = std::time::Instant::now() + SOCKET_TIMEOUT;
        while std::time::Instant::now() < deadline {
            if is_socket(socket) {
                return Ok(());
            }
            self.failures.is_over(self.layout.scope, unit).await?;
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        Err(HostError::failed(format!(
            "{} never appeared; the VMM did not come up",
            socket.display()
        )))
    }

    /// Wait until a VMM that was just started has its guest. An error with the
    /// reason when it failed; one that takes long is not over, and is asked again
    /// by the next pass.
    async fn come_up(&self, unit: &str, socket: &Path) -> Result<()> {
        let up = async {
            while !matches!(self.ask(socket).await, Answer::Guest(_))
                && !self.failures.is_over(self.layout.scope, unit).await?
            {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            Ok(())
        };
        tokio::time::timeout(guest_units::FAILS_WITHIN, up)
            .await
            .unwrap_or(Ok(()))
    }
}

#[async_trait]
impl Vmm for CloudHypervisorVmm {
    /// Re-derive everything from the machine.
    ///
    /// **Partly untested:** the directory and image scan are exercised by the
    /// tests below, and `tests/cloud_hypervisor_boots_a_guest.rs` reads a running guest's state back
    /// through it; asking systemd about receivers and transfers is not.
    fn vmm_name(&self) -> &'static str {
        "cloud-hypervisor"
    }

    async fn observe(&self) -> Result<HostState> {
        // `can_mask: false`, on every architecture, and not a stopgap.
        //
        // Cloud Hypervisor derives the guest CPUID from the host's
        // `KVM_GET_SUPPORTED_CPUID` and has no CPU model to name — `--cpus`
        // takes boot/max/topology/kvm_hyperv/max_phys_bits and a small feature
        // allowlist, none of which can present a different processor. So two
        // Cloud Hypervisor nodes exchange guests only if they are the same
        // machine, and the platform reports that rather than implying a
        // baseline could fix it. If upstream gains CPU models, this flag is
        // the only line that changes.
        let mut host = HostState {
            cpu: Some(crate::hostcpu::observe(false, None)),
            ..HostState::default()
        };

        // The machine's hardware as sysfs has it. Which guest holds which
        // device is *not* known here and is deliberately left blank: a device
        // passed to a guest is bound to `vfio-pci` exactly like a free one, so
        // sysfs cannot tell them apart. The agent overlays that from the
        // instances it holds — see `agent::hardware`.
        host.pci_devices = crate::pcidev::observe(&Default::default());
        host.installed = crate::installed::observe();

        for digest in hostfs::dir_names(&self.layout.image_dir).await? {
            // A file is only ever moved in here after its bytes hashed to this
            // name, so presence is verification. There is no marker file to
            // trust, and none to go stale.
            host.images.insert(unslug(&digest));
        }

        // What is on its way in. The incoming directory holds a copy that has
        // not been verified and moved across yet — which is what a fetch in
        // progress *is*, so there is nothing to record and nothing to go stale.
        for name in hostfs::arriving(&self.layout.incoming_dir).await {
            if !host.images.contains(&name) {
                host.fetching.insert(name);
            }
        }

        let units = hostfs::known_units(self.layout.scope, &UNIT_PREFIXES).await;
        let mut here = hostfs::dir_names(&self.layout.run_dir).await?;
        here.retain(|entry| !self.is_elsewhere(&unslug(entry), units.as_ref()));
        let mut looks = hostfs::look_at(&self.layout, &here, Console::Written).await;
        for entry in here {
            let instance = unslug(&entry);
            let look = looks.remove(&entry).unwrap_or_default();
            let dir = self.layout.run_dir.join(&entry);
            let incoming = self.incoming(&instance).await;
            match incoming {
                // A VMM in receive mode answers on its socket, but there is no
                // guest behind it yet. Reporting one would tell the control
                // plane the instance is here — and the source, which still has
                // it, would be the second copy.
                Incoming::Receiver(phase) => {
                    let receiver = Receiver {
                        url: self.receiver_url(&instance).unwrap_or_default(),
                        phase,
                        received_mib: 0,
                        volumes: None,
                    };
                    host.receivers.insert(instance, receiver);
                    continue;
                }
                // The guest's own VMM from here on, and no receiver again: if it
                // is slow to answer one day, that is not a guest arriving.
                Incoming::Guest => {
                    let socket = self.incoming_socket(&instance);
                    let _ = std::fs::remove_file(socket.with_file_name(RECEIVER_URL));
                    host.arrived.insert(instance.clone());
                }
                Incoming::Unanswered => {
                    host.unanswered.insert(instance.clone());
                }
                Incoming::Absent => {}
            }
            let (unit, socket) = self.live(&instance).await;
            // Before the guest is asked about: one that leaves in between is then
            // one that was on its way, and not one that nobody sends.
            let is_being_sent = socket.exists()
                && (hostfs::unit_is_active(self.layout.scope, &self.send_unit(&instance)).await
                    || self.is_sending(&socket).await);
            let answer = match socket.exists() {
                true => self.ask(&socket).await,
                false => Answer::Silent,
            };
            // A guest that was being sent away when its VMM failed may be running
            // where it was sent to. It is gone from here, however that ended.
            let was_sent = self.layout.socket(&instance, SENT).exists();
            let why = match answer {
                Answer::Guest(_) => None,
                _ if was_sent => None,
                _ => self.failures.seen(self.layout.scope, &unit).await,
            };
            if !socket.exists() && why.is_none() {
                // No socket: nothing of this guest is running, unless its unit
                // says otherwise. The disk stays, which is why a stopped instance
                // keeps its data.
                if !self.has_ended(&instance).await {
                    host.silent_on_disks.insert(instance);
                }
                continue;
            }
            if is_being_sent {
                host.sending.insert(instance.clone());
            }
            let started_at = socket
                .parent()
                .filter(|parent| *parent != dir)
                .and_then(hostfs::started_at)
                .or(look.made_at);
            // Cloud Hypervisor writes its serial output to the same file QEMU
            // does, so the capture and everything above it is one feature for
            // both backends rather than two.
            let (console_tail, console_bytes) = (look.console_tail, look.console_bytes);
            let is_over = match answer {
                Answer::Guest(_) => Some(false),
                _ => guest_units::is_over(self.layout.scope, &unit).await.ok(),
            };
            // One that has ended is neither, whatever it said last.
            let has_ended = is_over == Some(true);
            let is_unclear = !has_ended && matches!(answer, Answer::Unclear);
            let is_silent = !has_ended && matches!(answer, Answer::Silent);
            let observation = match answer {
                Answer::Guest(body) => {
                    // Which volumes this guest has open, out of the same answer.
                    // Nothing filled this in on either real backend, and because
                    // `attached` is computed from it, every pass asked the VMM to
                    // plug a disk in that it already had. Reported here so this
                    // backend does not have to learn it the way the other one
                    // did — from a live cell.
                    for (volume, device) in open_volumes(&body) {
                        host.volumes.insert(volume, device);
                    }
                    match open_disks(&body, &dir) {
                        Some(open) if open.is_empty() => {}
                        Some(open) => {
                            host.open_disks.insert(instance.clone(), open);
                        }
                        None => {
                            host.silent_on_disks.insert(instance.clone());
                        }
                    }
                    VmObservation {
                        // Out of the VMM's own view of itself, which `vm.info`
                        // carries beside the state — so this costs no extra call
                        // and needs no memory of what was asked for. Unreported
                        // when the storage of its disk does not answer.
                        size: look.disk_gib.and_then(|gib| size_of(&body, gib)),
                        console_tail: console_tail.clone(),
                        console_bytes,
                        // Cloud Hypervisor passthrough is not in this phase: the
                        // backend never passes a device, so a guest here holds none.
                        devices: Vec::new(),
                        state: state_of(&body),
                        pid: hostfs::main_pid(self.layout.scope, &unit).await,
                        started_at,
                    }
                }
                // Nobody answered *and* no VMM is running: the process is gone
                // and only its socket file is left. That is **absent**, not
                // failed, and the difference decides whether a migration can
                // finish: Cloud Hypervisor's source VMM exits when a transfer
                // completes, leaving exactly this, and reported as a failure it
                // kept the source from ever saying it had let go.
                //
                // The stale file goes with it, so the next pass does not have to
                // work this out again, and nothing else does: the guest may have
                // arrived in another VMM on this machine, and goes on answering
                // there.
                _ if has_ended && why.is_none() => {
                    if was_sent {
                        // Without the note it would be a guest that failed here.
                        self.failures.seen(self.layout.scope, &unit).await;
                        hostfs::forget_failure(self.layout.scope, &unit).await;
                    }
                    forget_ended(&socket);
                    continue;
                }
                Answer::Unclear if is_unclear && unit == self.incoming_unit(&instance) => {
                    host.unanswered.insert(instance.clone());
                    host.silent_on_disks.insert(instance);
                    continue;
                }
                // A receiver that is only being made, or has just been left.
                Answer::Empty if unit == self.incoming_unit(&instance) => continue,
                // A VMM that is running and not answering. That is a failure, and
                // it is reported as one rather than as "stopped", because the two
                // want different things done about them. One that answers without
                // showing a guest is no failure: that is how one looks that has
                // just sent its guest away, and a failed guest would be started
                // again.
                Answer::Empty | Answer::Unclear | Answer::Silent => VmObservation {
                    // A VMM that will not answer cannot say what it is running,
                    // and guessing would report a size that may not be true.
                    // Unreported reads as "nothing pending", which is the safe
                    // direction for a machine that is already failing.
                    size: None,
                    console_tail: with_reason(console_tail, why),
                    console_bytes,
                    // Cloud Hypervisor passthrough is not in this phase: the
                    // backend never passes a device, so a guest here holds none.
                    devices: Vec::new(),
                    state: match answer {
                        Answer::Empty | Answer::Unclear if !has_ended => InstanceState::Stopped,
                        _ => InstanceState::Failed,
                    },
                    pid: hostfs::main_pid(self.layout.scope, &unit).await,
                    started_at,
                },
            };
            // One that has ended has nothing open, also when it is shown as failed.
            let is_in_doubt = is_unclear || observation.state == InstanceState::Failed;
            if is_in_doubt && !self.has_ended(&instance).await {
                host.silent_on_disks.insert(instance.clone());
            }
            if is_unclear || is_silent {
                host.unanswered.insert(instance.clone());
            }
            host.vms.insert(instance, observation);
        }

        host.hypervisor = self.release.accepted().await.map(|version| NodeHypervisor {
            version: version.to_string(),
            ..Default::default()
        });
        for (instance, vm) in &host.vms {
            if vm.state == InstanceState::Running
                && let Some(process) = self.running_hypervisor(instance).await
            {
                host.hypervisors.insert(instance.clone(), process);
            }
        }
        Ok(host)
    }

    /// Verify bytes that arrived in `incoming` and publish them under their
    /// digest. Fetching them is somebody else's job — this node's job is to
    /// refuse to boot anything it has not hashed itself.
    async fn pull_image(&self, image: &str, digest: &str, source: ImageSource<'_>) -> Result<()> {
        image_fetch::fetch_image(&self.layout, image, digest, source).await
    }

    /// A sparse file of the asked-for size. Real, and covered by a test.
    async fn create_disk(
        &self,
        instance: &str,
        gib: u64,
        image: &str,
        format: velstra_cloud_model::resources::ImageFormat,
    ) -> Result<()> {
        let source = hostfs::image_path(&self.layout, image);
        hostfs::create_disk(&self.layout, instance, gib, source.as_deref(), format).await
    }
    async fn grow_disk(&self, instance: &str, gib: u64) -> Result<()> {
        hostfs::grow_disk(&self.layout, instance, gib).await
    }
    async fn root_disk_gib(&self, instance: &str) -> Result<Option<u64>> {
        hostfs::root_disk_gib(&self.layout.disk(instance)).await
    }
    async fn root_disk_id(&self, instance: &str) -> Result<Option<String>> {
        crate::root_id::read(&self.layout.dir(instance)).await
    }
    async fn write_root_disk_id(&self, instance: &str, id: &str) -> Result<()> {
        crate::root_id::write(&self.layout.dir(instance), id).await
    }
    async fn disk_here(&self, instance: &str) -> Result<Option<DiskHere>> {
        hostfs::disk_here(&self.layout.dir(instance)).await
    }
    async fn note_deleted(&self, id: &str) -> Result<()> {
        crate::deleted_note::write(&self.layout.run_dir, id).await
    }
    async fn has_deleted(&self, id: &str) -> Result<bool> {
        crate::deleted_note::is_there(&self.layout.run_dir, id).await
    }
    async fn forget_deleted(&self, node: &str, except: BTreeSet<String>) -> Result<()> {
        crate::deleted_note::keep_only(&self.layout.run_dir, node, except).await
    }
    async fn set_aside(&self) -> Result<Vec<String>> {
        hostfs::set_aside(&self.layout.run_dir).await
    }

    async fn state_dir_id(&self) -> Result<String> {
        crate::shared_state::id_of(&self.layout.run_dir).await
    }
    async fn expect_guest(&self, instance: &str, migration: &str) -> Result<()> {
        crate::shared_state::expect(self.layout.dir(instance), migration).await
    }
    async fn guest_expected(&self, instance: &str) -> Result<Option<String>> {
        crate::shared_state::expected(self.layout.dir(instance)).await
    }

    fn guests_alive(&self) -> Vec<String> {
        self.cgroups.alive()
    }

    fn guests_out_of_reach(&self) -> Vec<String> {
        self.cgroups.out_of_reach()
    }

    fn pull_the_plug(&self, instance: &str) -> Result<()> {
        self.cgroups.kill(instance)
    }

    async fn forget_image(&self, stored_as: &str) -> Result<()> {
        hostfs::forget_image(&self.layout, stored_as)
    }

    async fn forget_stale_arrivals(&self, older_than_seconds: u64) -> usize {
        hostfs::forget_stale_arrivals(&self.layout.incoming_dir, older_than_seconds)
    }

    async fn image_age_seconds(&self, stored_as: &str) -> Option<u64> {
        hostfs::image_age_seconds(&self.layout, stored_as)
    }

    /// **Untested against a live VMM;** the reply shape it reads is tested
    /// against bytes in [`disk_traffic_of`].
    async fn disk_traffic(&self, instance: &str) -> Option<crate::host::DiskTraffic> {
        let body = self
            .api(instance, "GET", "/api/v1/vm.counters", "")
            .await
            .ok()?;
        Some(disk_traffic_of(&body))
    }

    /// Covered by `tests/cloud_hypervisor_boots_a_guest.rs`, which starts a real guest and
    /// reads its console: "running" is what a VMM reports for a machine that
    /// loaded nothing, so the console is the only proof that it booted.
    fn disk_path(&self, instance: &str) -> Option<std::path::PathBuf> {
        let path = self.layout.disk(instance);
        path.exists().then_some(path)
    }

    fn guest_dir(&self, instance: &str) -> Option<std::path::PathBuf> {
        Some(self.layout.dir(instance))
    }

    async fn refuses_to_start(&self) -> Option<String> {
        let release = self.release.refusal().await;
        release.or_else(|| release_gate::boot_refusal(&self.layout.boot))
    }

    async fn start(&self, request: &VmRequest) -> Result<()> {
        if !request.devices.is_empty() {
            return Err(HostError::failed(format!(
                "{} wants a PCI device and this machine runs cloud-hypervisor, which passes none on. \
                 Run this guest on a machine whose VMM is qemu.",
                request.instance
            )));
        }
        if let Some(why) = self.refuses_to_start().await {
            return Err(HostError::failed(why));
        }
        // Cloud Hypervisor's `--disk` takes a path and nothing else: it has no
        // RBD client, so a guest whose root disk is a Ceph image cannot be
        // booted here. Said plainly, at the one moment somebody is waiting for
        // an answer — the alternative is `path=rbd:velstra-volumes/root-1`
        // reaching a VMM that reports a missing file and names a path that was
        // never one.
        if let Some(place) = request.boot_disk.as_deref() {
            if place.starts_with("rbd:") {
                return Err(HostError::failed(format!(
                    "{} boots from a Ceph volume and this machine runs cloud-hypervisor, which \
                     cannot open one. Run this guest on a machine whose VMM is qemu, or give it \
                     a root disk in a pool this one can open.",
                    request.instance
                )));
            }
        }
        if !self.make_way(&request.instance).await? {
            return Ok(());
        }
        let unit = self.unit(&request.instance);
        self.failures.may_start(self.layout.scope, &unit).await?;
        // The one it arrived in, if it did and failed there.
        hostfs::forget_failure(self.layout.scope, &self.incoming_unit(&request.instance)).await;
        old_errors::hear(&self.layout.root_of(request)).await?;
        let dir = self.dir(&request.instance);
        std::fs::create_dir_all(&dir)?;
        // A socket left by a dead VMM would make the new one fail to bind.
        self.layout.forget_sockets(&request.instance);
        self.layout.make_sockets_dir(&request.instance)?;
        let socket = self.layout.socket(&request.instance, API);

        hostfs::systemd_run(
            &self.layout,
            &unit,
            &dir,
            &self.layout.binary,
            &vmm_args(&self.layout, request, &socket)?,
        )
        .await?;
        // Whether the guest is running is answered by `observe`, on the next
        // round of the same pass. What is waited for here is only that the VMM
        // did not fail at once, because then this is where the reason is said.
        self.come_up(&unit, &socket).await
    }

    /// **Untested:** ACPI power button, the graceful stop.
    ///
    /// A guest that ignores ACPI stays running, and the agent will ask again on
    /// every pass until its round cap trips and says so on the object. That is
    /// deliberate: a node that escalates to a kill on its own would make an
    /// unclean shutdown a silent event.
    async fn stop(&self, instance: &str) -> Result<()> {
        self.api(instance, "PUT", "/api/v1/vm.power-button", "")
            .await
            .map(|_| ())
    }

    /// The teardown half of `tests/cloud_hypervisor_boots_a_guest.rs`: the guest is deleted and
    /// the machine is asked again, so "gone" is observed rather than assumed.
    async fn kill(&self, instance: &str) -> Result<()> {
        // `quit` ends the VMM process where `system_powerdown` only asks the
        // guest to. The unit goes with it; the disk and the directory stay,
        // because this is a stop and not a delete.
        self.end_receiver(instance).await?;
        // `vm.shutdown` here is the hard one: Cloud Hypervisor's `vm.power-button`
        // is the ACPI press that `stop` already made and this guest ignored.
        let _ = self.api(instance, "PUT", "/api/v1/vm.shutdown", "").await;
        // Both: a guest that arrived by migration runs in the second one for the
        // rest of its life here.
        self.end(instance).await?;
        // And the sockets go, for the same reason they do in the QEMU backend:
        // `observe` reads a socket file's presence as "a VMM was asked for
        // here", and a socket outlives the process that listened on it. A kill
        // that leaves one behind is not terminal — the orphan sweep sees the
        // guest again on the next pass and kills it again, for ever. Nothing
        // here is data; a socket is recreated when a VMM starts.
        self.layout.forget_sockets(instance);
        Ok(())
    }

    async fn holds_process(&self, instance: &str) -> Result<bool> {
        for unit in self.units(instance) {
            if !guest_units::is_over(self.layout.scope, &unit).await? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    async fn arrival(&self, instance: &str, poll: Duration) {
        let unit = self.incoming_unit(instance);
        let mut pid = None;
        loop {
            if pid.is_none() {
                pid = hostfs::main_pid(self.layout.scope, &unit).await;
            }
            let url = self.receiver_url(instance);
            let port = url.as_deref().and_then(hostfs::port_of);
            // It answers nothing while it waits for a guest or takes one in, so
            // its own sockets are looked at first, as in `incoming`.
            let is_receiving = match (pid, port) {
                (Some(pid), Some(port)) => {
                    let sockets = tokio::task::spawn_blocking(move || hostfs::port_use(pid, port));
                    sockets.await.is_ok_and(|s| s.connected || s.listening)
                }
                _ => false,
            };
            if !is_receiving {
                let socket = self.incoming_socket(instance);
                if let Answer::Guest(body) = self.ask(&socket).await
                    && state_of(&body) == InstanceState::Running
                {
                    return;
                }
                // It may be another process by now.
                pid = None;
            }
            tokio::time::sleep(poll).await;
        }
    }

    async fn delete(&self, instance: &str) -> Result<()> {
        self.end_receiver(instance).await?;
        // Either socket: a guest that arrived by migration answers on the
        // incoming one, and asking the absent one would skip the shutdown.
        if self.live(instance).await.1.exists() {
            let _ = self.api(instance, "PUT", "/api/v1/vm.shutdown", "").await;
        }
        // Anything this instance had in flight goes with it. A transfer of a
        // guest that is being deleted has nowhere to land.
        hostfs::stop_unit(self.layout.scope, &self.send_unit(instance)).await;
        hostfs::stop_unit(self.layout.scope, &self.receive_unit(instance)).await;
        // Both, because a guest that arrived by migration runs under the
        // incoming unit and stopping only the ordinary one would leave it up.
        self.failures.forget(&[self.receive_unit(instance)]);
        self.end(instance).await?;
        self.layout.forget_sockets(instance);
        hostfs::delete_guest_dir(&self.dir(instance))?;
        Ok(())
    }

    /// **Untested:** hot-plugs a volume into a running guest.
    async fn open_volume(
        &self,
        instance: &str,
        volume: &str,
        at: &str,
        read_only: bool,
        limits: velstra_cloud_model::throttle::Limits,
    ) -> Result<String> {
        // `at`, not a path derived from the guest's directory. The version that
        // derived one built `…/<guest>/<volume>` — a path nothing ever writes —
        // and had the same defect QEMU's did, for the same reason: a hypervisor
        // does not know whether a volume is a file, a logical volume or an RBD
        // image, and is not in a position to guess.
        old_errors::hear(at).await?;
        let body = add_disk_body(volume, at, read_only, limits)?.to_string();
        let response = self
            .api(instance, "PUT", "/api/v1/vm.add-disk", &body)
            .await?;
        // Cloud Hypervisor answers with the PCI address it plugged it into;
        // the device name the guest sees is derived from the order, and the
        // honest thing to report is what the hypervisor said.
        Ok(response.trim().to_string())
    }

    /// **Untested:** removes the disk from the running guest.
    async fn close_volume(&self, instance: &str, volume: &str) -> Result<()> {
        let body = serde_json::json!({ "id": slug(volume) }).to_string();
        self.api(instance, "PUT", "/api/v1/vm.remove-device", &body)
            .await
            .map(|_| ())
    }

    /// From `/proc` and `/sys`, which is where the truth about a Linux host is.
    async fn capacity(&self) -> Result<Capacity> {
        Ok(hostfs::capacity(&self.layout))
    }

    /// **Untested:** requires `cloud-hypervisor`, `ch-remote` and `systemd-run`.
    ///
    /// The two documented steps, in the documented order: an empty VMM, then a
    /// `receive-migration` pointed at it. Both are units, so a receiver started
    /// by one agent is found by its successor.
    async fn prepare_receiver(
        &self,
        request: &VmRequest,
        _volumes: &[Arriving],
        _mode: MigrationMode,
    ) -> Result<String> {
        if self.layout.migration_address.is_some() {
            hostfs::migration_tls_dir(&self.layout)?;
        }
        if let Some(receiver) = self.observe_receiver(&request.instance).await {
            // Already listening. Asking twice must not bind a second port and
            // must not answer with a URL nothing is behind.
            return Ok(receiver.url);
        }
        let dir = self.dir(&request.instance);
        std::fs::create_dir_all(&dir)?;
        self.layout.make_sockets_dir(&request.instance)?;
        // One that boots from a volume has no file here, and its receiver opens
        // the volume by the place the sender did.
        if request.boot_disk.is_none() && !self.disk(&request.instance).exists() {
            // The guest resumes into its own root disk, by the path its saved
            // configuration names. A receiver without one takes delivery of a
            // guest that cannot run.
            return Err(HostError::failed(format!(
                "{} has no root disk on this node",
                request.instance
            )));
        }
        // An arriving guest gets a new VMM here, which makes it a start. It asks for
        // the firmware again when it reboots.
        if let Some(why) = self.refuses_to_start().await {
            return Err(HostError::failed(why));
        }
        if self.incoming(&request.instance).await != Incoming::Absent {
            return Err(HostError::NoAnswer(format!(
                "{} is still here from an earlier move and may run this guest, so it gets no \
                 other receiver",
                self.incoming_unit(&request.instance)
            )));
        }
        let (vmm, waits) = (
            self.incoming_unit(&request.instance),
            self.receive_unit(&request.instance),
        );
        for unit in [&vmm, &waits] {
            self.failures.may_start(self.layout.scope, unit).await?;
        }

        old_errors::hear(&self.layout.root_of(request)).await?;

        let url = match &self.layout.migration_address {
            Some(address) => {
                let instances: BTreeSet<String> = hostfs::dir_names(&self.layout.run_dir)
                    .await?
                    .iter()
                    .map(|entry| unslug(entry))
                    .collect();
                let port = hostfs::free_port(&self.layout, &self.ports_in_use(&instances).await)?;
                hostfs::receiver_url(address, port).await?
            }
            None => {
                let socket = self.migrate_socket(&request.instance);
                // A socket left behind by an abandoned receiver would stop the
                // new one from binding.
                let _ = std::fs::remove_file(&socket);
                format!("unix:{}", socket.display())
            }
        };

        if let Err(why) = self.open_receiver(&request.instance, &dir, &url).await {
            // Nobody has been told of it, so no guest is on its way into it. Left
            // running it would hold its name, and be taken for one that is busy.
            guest_units::end(self.layout.scope, &[waits]).await?;
            guest_units::end_empty(self.layout.scope, vmm).await?;
            let socket = self.incoming_socket(&request.instance);
            self.silences.heard(&socket);
            self.forget_receiver(&request.instance);
            return Err(why);
        }
        Ok(url)
    }

    /// **Untested:** needs systemd.
    async fn tear_down_receiver(&self, instance: &str) -> Result<()> {
        // Once a transfer has landed, the receiver *is* the guest's VMM: stopping
        // that unit would kill the guest this migration just moved here.
        let incoming = self.incoming(instance).await;
        match incoming {
            Incoming::Guest => return Ok(()),
            Incoming::Unanswered => {
                return Err(HostError::NoAnswer(format!(
                    "the receiver of {instance} does not say whether a guest is in it, so it is \
                     not ended"
                )));
            }
            Incoming::Receiver(ReceiverPhase::Receiving) => {
                return Err(HostError::failed(format!(
                    "{instance} is on its way in; its receiver is not ended now"
                )));
            }
            Incoming::Receiver(_) | Incoming::Absent => {}
        }
        let units = [self.incoming_unit(instance), self.receive_unit(instance)];
        match incoming {
            // Why is asked before systemd forgets it: the next one is not tried
            // all the time.
            Incoming::Receiver(ReceiverPhase::Failed) => {
                for unit in &units {
                    self.failures.seen(self.layout.scope, unit).await;
                }
            }
            Incoming::Receiver(_) => self.failures.forget(&units),
            _ => {}
        }
        let socket = self.incoming_socket(instance);
        self.end_empty_receiver(instance).await?;
        self.silences.heard(&socket);
        self.forget_receiver(instance);
        Ok(())
    }

    /// **Untested:** requires `ch-remote` and `systemd-run`.
    ///
    /// Returns as soon as the transfer is running, not when it has finished:
    /// `ch-remote send-migration` blocks for as long as the copy takes, so it
    /// goes into a unit of its own and the pass moves on. `observe` is what
    /// says whether it is still going, and the guest leaving this machine is
    /// what says it worked.
    async fn send(&self, transfer: &Transfer) -> Result<()> {
        // The one it answers on: a guest that arrived here by migration has it
        // under another name than one that was started here.
        let (_, socket) = self.live(&transfer.instance).await;
        let args = send_args(&self.layout, transfer, &socket)?;
        self.layout.make_sockets_dir(&transfer.instance)?;
        std::fs::write(self.layout.socket(&transfer.instance, SENT), "")?;
        hostfs::systemd_run(
            &self.layout,
            &self.send_unit(&transfer.instance),
            &self.dir(&transfer.instance),
            "ch-remote",
            &args,
        )
        .await
    }

    /// Asked of the VMM itself. It says yes to that as long as it is sending, and
    /// does not heed it any more once it hands the guest over. How it ended, the
    /// next `observe` says.
    async fn cancel_send(&self, instance: &str) -> Result<()> {
        // The client first, so that it does not begin one after this.
        hostfs::stop_unit(self.layout.scope, &self.send_unit(instance)).await;
        let (_, socket) = self.live(instance).await;
        let asked = self
            .api_at(&socket, "PUT", "/api/v1/vm.cancel-migration", "")
            .await;
        match asked {
            // Without a transfer it is an error as well, and nothing is left to do.
            Err(why) if self.is_sending(&socket).await => Err(why),
            _ => Ok(()),
        }
    }

    fn has_stayed(&self, instance: &str) {
        let _ = std::fs::remove_file(self.layout.socket(instance, SENT));
    }
}

/// Clear away what one VMM left behind that has ended: its socket, and the note
/// that belongs to it.
fn forget_ended(socket: &Path) {
    let note = match socket.ends_with(INCOMING_API) {
        true => RECEIVER_URL,
        false => SENT,
    };
    for left in [socket, &socket.with_file_name(note)] {
        let _ = std::fs::remove_file(left);
    }
}

/// What `vm.add-disk` is sent for a volume at `at`.
///
/// The id is ours, because `vm.remove-device` takes nothing else. Without one
/// Cloud Hypervisor makes up its own.
///
/// The format is always stated. Cloud Hypervisor refuses a disk without one
/// since v54, and before that it read the disk to find out.
fn add_disk_body(
    volume: &str,
    at: &str,
    read_only: bool,
    limits: velstra_cloud_model::throttle::Limits,
) -> Result<serde_json::Value> {
    let mut disk = serde_json::json!({
        "id": hostfs::slug(volume),
        "path": checked_path(Path::new(at))?,
        "readonly": read_only,
        // The API spells the same two formats with a capital, and answers 400
        // to the command line's spelling.
        "image_type": match disk_image::volume_format(at) {
            ImageFormat::Raw => "Raw",
            ImageFormat::Qcow2 => "Qcow2",
        },
    });
    // The ceiling, if there is one. Cloud Hypervisor takes it on the disk
    // itself rather than as a later call, so it is set here and at no other
    // moment — which is why a changed ceiling reaches a guest at its next
    // attach and not before. The attachment's own doc says so.
    if !limits.is_unlimited()
        && let Some(rate) = rate_limiter(limits)
    {
        disk["rate_limiter_config"] = rate;
    }
    Ok(disk)
}

/// The command line for a guest's VMM.
///
/// Pure, so the argument list can be argued about without a hypervisor.
fn vmm_args(
    layout: &Layout,
    request: &VmRequest,
    socket: &std::path::Path,
) -> Result<Vec<OsString>> {
    // The disk this agent makes for a guest is raw. A volume is whatever its
    // pool keeps.
    let (root_disk, format) = match &request.boot_disk {
        Some(place) => (PathBuf::from(place), disk_image::volume_format(place)),
        None => (layout.disk(&request.instance), ImageFormat::Raw),
    };
    let mut disk = Options::cloud_hypervisor()
        .path("path", &root_disk)
        .set("image_type", disk_image::name(format));
    if let Some(volume) = &request.boot_volume {
        disk = disk.set("id", hostfs::slug(volume));
    }
    let mut args: Vec<OsString> = vec![
        "--api-socket".into(),
        checked_path(socket)?.into(),
        "--cpus".into(),
        format!("boot={}", request.vcpus).into(),
        "--memory".into(),
        format!("size={}M", request.memory_mib).into(),
        "--disk".into(),
        // The place the root disk is, which for a guest that boots from a
        // volume is its pool rather than this machine's filesystem. Cloud
        // Hypervisor takes a path and nothing else here; an `rbd:` image is
        // turned away in `start`, with the reason, rather than handed over as
        // a filename that was never one.
        disk.done()?,
        // To a file, always: a guest that will not boot is the one with the most
        // to say and the least chance of being heard.
        "--serial".into(),
        Options::cloud_hypervisor()
            .path("file", &layout.console(&request.instance))
            .done()?,
    ];
    match &layout.boot {
        // Cloud Hypervisor takes either a Linux kernel or a firmware blob here,
        // which is why one field served both backends for so long — and why the
        // same field quietly meant something else to QEMU.
        Boot::Firmware(Some(path)) => {
            args.push("--kernel".into());
            args.push(path.clone().into());
        }
        // Unlike QEMU, Cloud Hypervisor has no firmware of its own to fall back
        // on. `refuses_to_start` has turned the guest away before this.
        Boot::Firmware(None) => {}
        Boot::Kernel {
            kernel,
            cmdline,
            initrd,
        } => {
            args.push("--kernel".into());
            args.push(kernel.clone().into());
            if let Some(initrd) = initrd {
                args.push("--initramfs".into());
                args.push(initrd.clone().into());
            }
            if !cmdline.is_empty() {
                args.push("--cmdline".into());
                args.push(cmdline.clone().into());
            }
        }
    }
    for nic in &request.nics {
        args.push("--net".into());
        // The MAC is stated so that the guest's NIC is the one the platform
        // recorded: DHCP, the metadata service and the fabric all key off it,
        // and a VMM-invented address is an identity nothing else has heard of.
        //
        // Offloads off, as for QEMU: fabric redirects a frame before the host
        // has completed its checksum or split it. Written out, because the
        // default is not the same in every release.
        let mut net = Options::cloud_hypervisor()
            .set("tap", &nic.tap)
            .set("offload_tso", "off")
            .set("offload_ufo", "off")
            .set("offload_csum", "off");
        if let Some(mac) = &nic.mac {
            net = net.set("mac", mac);
        }
        args.push(net.done()?);
    }
    Ok(args)
}

/// `ch-remote … receive-migration receiver_url=<URL>[,tls_dir=<DIR>]`, as
/// documented.
///
/// TLS has to be asked for on **both** ends: a receiver started without it
/// speaks plaintext to a sender that opens with a TLS greeting, so the transfer
/// fails — and accepts a guest from anybody who does not. Over a unix socket
/// both ends refuse it, and there is no network between them.
fn receive_args(layout: &Layout, socket: &std::path::Path, url: &str) -> Result<Vec<OsString>> {
    let mut settings = Options::cloud_hypervisor().transfer_url("receiver_url", url);
    if !url.starts_with("unix:") {
        settings = settings.path("tls_dir", hostfs::migration_tls_dir(layout)?);
    }
    Ok(vec![
        "--api-socket".into(),
        socket.into(),
        "receive-migration".into(),
        settings.done()?,
    ])
}

/// `ch-remote … send-migration destination_url=<URL> …`, as documented.
///
/// The one thing this refuses outright is the combination Cloud Hypervisor
/// documents as unsupported: more than one connection over a unix socket. A
/// backend that passed it through would fail after the receiver was up, which
/// is a more expensive way to learn the same thing.
fn send_args(
    layout: &Layout,
    transfer: &Transfer,
    socket: &std::path::Path,
) -> Result<Vec<OsString>> {
    let local = transfer.url.starts_with("unix:");
    if local && transfer.connections > 1 {
        return Err(HostError::failed(
            "more than one connection is unsupported over a unix socket",
        ));
    }
    let memory_mode = match transfer.mode {
        MigrationMode::Live => "precopy",
        MigrationMode::PostCopy => "postcopy",
        MigrationMode::Reboot => {
            return Err(HostError::failed(
                "a reboot migration is not a transfer; it is a stop here and a start there",
            ));
        }
    };
    // **One** comma-joined argument, not one per setting. `ch-remote
    // send-migration` takes a single positional value —
    // `destination_url=…[,downtime_ms=…,timeout_s=…,…]` — and refuses anything
    // after it with "unexpected argument", which is how the transfer failed
    // silently as far as the platform could see: the source reported its action
    // done, the destination sat listening, and the migration stayed at 0 MiB.
    let mut settings = Options::cloud_hypervisor()
        .transfer_url("destination_url", &transfer.url)
        .set("downtime_ms", transfer.downtime_ms)
        .set("timeout_s", transfer.timeout_s)
        // Give the guest back rather than leaving it paused with half its
        // memory somewhere else. `ignore` is the setting that loses guests.
        .set("timeout_strategy", "cancel")
        .set("connections", transfer.connections)
        .set("memory_mode", memory_mode);
    // Not `local=on` over a unix socket. That hands the memory over as files,
    // which only a guest with shared memory has. Without it the memory is
    // copied, like between two machines.
    //
    // TLS is only available over TCP, and over TCP it is not optional: what is
    // being sent is a guest's whole memory.
    if !local {
        settings = settings.path("tls_dir", hostfs::migration_tls_dir(layout)?);
    }
    Ok(vec![
        "--api-socket".into(),
        socket.into(),
        "send-migration".into(),
        settings.done()?,
    ])
}

/// The size a Cloud Hypervisor guest is actually running with.
///
/// Read out of `vm.info`, which carries the whole configuration beside the
/// state — so this needs no extra call and no memory of what was asked for.
///
/// `None` when the shape is not the one this build knows. Deliberately: a
/// wrong number here reads as a pending change nobody asked for, and an
/// operator chasing a resize that never happened is worse off than one who
/// sees nothing.
///
/// The disk is not in `vm.info` as a size — it is a file — so it comes from
/// the caller, exactly as it does for QEMU.
fn size_of(vm_info: &str, disk_gib: u64) -> Option<velstra_cloud_model::resources::RunningSize> {
    let value: serde_json::Value = serde_json::from_str(vm_info).ok()?;
    let config = value.get("config")?;
    let vcpus = config.get("cpus")?.get("boot_vcpus")?.as_u64()?;
    // Bytes on the wire; mebibytes everywhere a person reads them.
    let bytes = config.get("memory")?.get("size")?.as_u64()?;
    Some(velstra_cloud_model::resources::RunningSize {
        vcpus: u32::try_from(vcpus).ok()?,
        memory_mib: bytes / (1024 * 1024),
        root_disk_gib: disk_gib,
    })
}

fn vm_state(vm_info: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(vm_info).ok()?;
    Some(value.get("state")?.as_str()?.to_string())
}

/// What is in the VMM that guests arrive in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Incoming {
    Absent,
    Receiver(ReceiverPhase),
    /// The guest is here and runs in it.
    Guest,
    /// There is a process, and it does not say what it is doing.
    Unanswered,
}

/// `gone` is what systemd says of the process, `None` if it said nothing;
/// `answer` is what the VMM says of its guest: nothing at all, that it has none,
/// or the state it is in.
fn incoming_is(
    gone: Option<bool>,
    has_url: bool,
    sockets: hostfs::PortUse,
    waits_on_a_path: bool,
    answer: Option<Option<String>>,
) -> Incoming {
    if gone == Some(true) {
        return match has_url {
            true => Incoming::Receiver(ReceiverPhase::Failed),
            false => Incoming::Absent,
        };
    }
    if sockets.connected {
        return Incoming::Receiver(ReceiverPhase::Receiving);
    }
    if sockets.listening {
        return Incoming::Receiver(ReceiverPhase::Waiting);
    }
    match (answer, has_url) {
        (Some(Some(state)), _) if state == "Running" => Incoming::Guest,
        // All of it is here, and it has not been let run yet.
        (Some(Some(state)), true) if state == "Paused" => {
            Incoming::Receiver(ReceiverPhase::Receiving)
        }
        // Also one that nobody finished setting up.
        (Some(None), _) | (Some(_), true) => Incoming::Receiver(ReceiverPhase::Failed),
        // A guest that ran here and does not any more. Its VMM says so itself.
        (Some(Some(_)), false) => Incoming::Guest,
        (None, true) if gone.is_none() => Incoming::Unanswered,
        (None, true) if waits_on_a_path => Incoming::Receiver(ReceiverPhase::Waiting),
        // It has stopped listening and is loading what it got.
        (None, true) => Incoming::Receiver(ReceiverPhase::Receiving),
        (None, false) => Incoming::Unanswered,
    }
}

fn is_socket(path: &Path) -> bool {
    use std::os::unix::fs::FileTypeExt;
    std::fs::metadata(path).is_ok_and(|found| found.file_type().is_socket())
}

/// Whether there is a guest that runs, or that is only held for a moment.
fn is_held(vm_info: &str) -> bool {
    let info: serde_json::Value = serde_json::from_str(vm_info).unwrap_or_default();
    matches!(info["state"].as_str(), Some("Running" | "Paused"))
}

/// The release in an answer to `vmm.ping`.
fn guest_hypervisor(ping: &str) -> Option<GuestHypervisor> {
    let ping: serde_json::Value = serde_json::from_str(ping).ok()?;
    let version = ping.get("version")?.as_str()?;
    Some(GuestHypervisor {
        version: format!("v{}", version.trim_start_matches('v')),
        machine_type: String::new(),
    })
}

fn state_of(vm_info: &str) -> InstanceState {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(vm_info) else {
        return InstanceState::Failed;
    };
    match value.get("state").and_then(|s| s.as_str()) {
        Some("Running") => InstanceState::Running,
        // `Created` is a VMM holding a machine that is not executing, and
        // `Paused` is one that stopped executing. Both are "not running", which
        // is what a status is for; neither is a transition.
        Some("Created") | Some("Shutdown") | Some("Paused") => InstanceState::Stopped,
        _ => InstanceState::Failed,
    }
}

fn request(method: &str, path: &str, body: &str) -> String {
    format!(
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nAccept: */*\r\nContent-Type: \
         application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

/// Split an HTTP/1.1 response into its status and body.
///
/// Written by hand rather than pulled in as a dependency because the whole
/// conversation is one request to a socket owned by this node, and a client
/// library would bring a connection pool, TLS and a retry policy for a Unix
/// socket that is either there or not.
/// How long a VMM on a local socket gets to answer.
///
/// Generous for something on the same machine, and the point is not the number:
/// it is that there *is* one, so a wedged VMM costs one pass rather than every
/// pass from now on.
const API_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Read one HTTP response: the headers, then exactly `Content-Length` bytes.
///
/// Framed by the message rather than by the socket closing, because this
/// server does not close it. Anything without a `Content-Length` is read as a
/// bodyless response — the VMM sends one for every call that has nothing to
/// say, and waiting for a body it will never send is the bug this exists to
/// avoid.
async fn read_one_response(stream: &mut tokio::net::UnixStream) -> Result<Vec<u8>> {
    let mut raw = Vec::new();
    let mut chunk = [0u8; 4096];
    let head_end = loop {
        if let Some(at) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            break at + 4;
        }
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            return Err(HostError::failed(
                "the VMM closed the connection before finishing its headers",
            ));
        }
        raw.extend_from_slice(&chunk[..n]);
    };
    let length = String::from_utf8_lossy(&raw[..head_end])
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.trim()
                .eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().ok())?
        })
        .unwrap_or(0);
    while raw.len() < head_end + length {
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            return Err(HostError::failed(
                "the VMM closed the connection part way through its answer",
            ));
        }
        raw.extend_from_slice(&chunk[..n]);
    }
    raw.truncate(head_end + length);
    Ok(raw)
}

/// Whether an API error is `VmError::VmMigrating`, which has no code of its own.
fn says_migrating(error: &str) -> bool {
    error.contains("currently migrating")
}

fn parse_response(raw: &[u8]) -> Result<String> {
    let text = String::from_utf8_lossy(raw);
    let (head, body) = text
        .split_once("\r\n\r\n")
        .ok_or_else(|| HostError::failed("the VMM sent an answer with no end of headers"))?;
    let status = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(|| HostError::failed("the VMM sent an answer with no status line"))?;
    if !(200..300).contains(&status) {
        return Err(HostError::failed(format!(
            "the VMM answered {status}: {}",
            body.trim()
        )));
    }
    Ok(body.to_string())
}

/// Cloud Hypervisor's `rate_limiter_config`, from what the attachment says.
///
/// A token bucket per second: `size` is the budget and `refill_time` the
/// millisecond window it refills over, so a one-second window makes the number
/// read as "per second" — which is what the platform's units mean.
///
/// `None` when there is nothing to say, so the caller never writes an empty
/// limiter onto a disk. An empty one is not the same as none: the VMM reads a
/// present bucket of zero as a disk that may do nothing at all.
fn rate_limiter(limits: velstra_cloud_model::throttle::Limits) -> Option<serde_json::Value> {
    let mut config = serde_json::Map::new();
    // One bandwidth bucket, and it has to carry reads and writes together
    // because that is all the VMM offers here. The larger of the two is the
    // honest reading of a pair of one-directional limits under one bucket:
    // taking the smaller would throttle the direction nobody limited.
    let mibps = limits.read_mibps.max(limits.write_mibps);
    if mibps > 0 {
        config.insert(
            "bandwidth".into(),
            serde_json::json!({
                "size": u64::from(mibps) * 1024 * 1024,
                "one_time_burst": 0,
                "refill_time": 1_000,
            }),
        );
    }
    if limits.iops > 0 {
        config.insert(
            "ops".into(),
            serde_json::json!({
                "size": u64::from(limits.iops),
                "one_time_burst": 0,
                "refill_time": 1_000,
            }),
        );
    }
    (!config.is_empty()).then_some(serde_json::Value::Object(config))
}

/// The disks of a guest that are not in its own directory, out of `vm.info`.
///
/// Each with the volume it was opened as, where its id names one.
/// `None` where the answer does not say what the guest is made of.
fn open_disks(body: &str, own: &Path) -> Option<Vec<OpenDisk>> {
    let info: serde_json::Value = serde_json::from_str(body).ok()?;
    let disks = info["config"].as_object()?.get("disks");
    let disks = disks.and_then(|d| d.as_array()).into_iter().flatten();
    let elsewhere = disks
        .filter_map(|disk| Some((disk["path"].as_str()?, disk["id"].as_str())))
        .filter(|(path, _)| !Path::new(path).starts_with(own))
        .map(|(path, id)| OpenDisk {
            volume: id.and_then(volume_of),
            place: path.to_string(),
        });
    Some(elsewhere.collect())
}

/// The volumes a guest has open, out of `vm.info`, each with where it is.
///
/// By the id each disk was given, which is the volume's name. A disk that has one
/// of Cloud Hypervisor's own is known by its place: it is open just the same, and
/// stays so until the guest stops, because it cannot be taken out by our id.
///
/// A disk leaves `config.disks` as soon as it is told to go, and `device_tree`
/// once the guest has let it go and the file is closed. Until then it is open,
/// and nobody else may have it.
fn open_volumes(body: &str) -> Vec<(String, String)> {
    let Ok(info) = serde_json::from_str::<serde_json::Value>(body) else {
        return Vec::new();
    };
    let disks = info["config"]["disks"].as_array().into_iter().flatten();
    let configured: Vec<(String, String)> = disks
        .filter_map(|disk| {
            let place = disk["path"].as_str()?;
            let by_id = disk["id"].as_str().and_then(volume_of);
            let volume = by_id.or_else(|| crate::places::volume_at(place))?;
            Some((volume, place.to_string()))
        })
        .collect();
    let leaving = info["device_tree"]
        .as_object()
        .into_iter()
        .flat_map(|tree| tree.keys())
        .filter_map(|id| Some((volume_of(id)?, id.clone())))
        .filter(|(volume, _)| configured.iter().all(|(name, _)| name != volume))
        .collect::<Vec<_>>();
    [configured, leaving].concat()
}

/// The volume a disk's id names. A guest's own disk has an id that names none.
fn volume_of(id: &str) -> Option<String> {
    let name = velstra_cloud_model::meta::ResourceName::parse(&hostfs::unslug(id)).ok()?;
    (name.collection() == "volumes").then(|| name.to_string())
}

#[cfg(test)]
mod tests {
    /// Ask until there is an answer.
    async fn pulled(vmm: &CloudHypervisorVmm, image: &str, digest: &str, url: &str) -> Result<()> {
        let source = from_url(url);
        loop {
            match vmm.pull_image(image, digest, source).await {
                Err(HostError::Waiting(_)) => {
                    let ended = source.fetching.has_ended_one();
                    let in_time = tokio::time::timeout(Duration::from_secs(20), ended).await;
                    in_time.expect("it ends");
                }
                answer => return answer,
            }
        }
    }

    fn from_url(url: &str) -> ImageSource<'_> {
        ImageSource {
            url,
            size_bytes: 1 << 20,
            local_roots: &[],
            fetching: Box::leak(Box::default()),
        }
    }

    /// Moved within one machine, a guest leaves one VMM and arrives in another
    /// next to it.
    #[test]
    fn a_vmm_that_ended_takes_only_its_own_socket_along() {
        let dir = tempfile::tempdir().unwrap();
        let there = |name: &str| dir.path().join(name);
        for name in [API, SENT, INCOMING_API, RECEIVER_URL] {
            std::fs::write(there(name), "").unwrap();
        }
        super::forget_ended(&there(API));
        assert!(!there(API).exists() && !there(SENT).exists());
        assert!(there(INCOMING_API).exists() && there(RECEIVER_URL).exists());
        super::forget_ended(&there(INCOMING_API));
        assert!(!there(INCOMING_API).exists() && !there(RECEIVER_URL).exists());
    }

    /// Whatever the pool calls it, the id says which volume it is. Where a disk
    /// has an id that Cloud Hypervisor made up, or none, its place does. A guest's
    /// own disk and its seed are neither.
    #[test]
    fn a_volume_is_known_by_its_id() {
        let info = serde_json::json!({ "config": { "disks": [
            { "id": "_disk0", "path": "/var/lib/velstra/instances/i1/disk.raw" },
            { "id": "projects~p1~volumes~root.qcow2",
              "path": "/dev/vg0/velstra+projects+p1+volumes+root.qcow2" },
            { "id": "projects~p1~volumes~data",
              "path": "/srv/pool/projects~p1~volumes~data.qcow2" },
            { "path": "/srv/pool/projects~p1~volumes~other.qcow2" },
            { "id": "_disk2", "path": "/dev/vg0/velstra+projects+p1+volumes+plugged" },
            { "id": "_disk3", "path": "/var/lib/velstra/instances/i1/seed.img" },
        ]}});
        let open = super::open_volumes(&info.to_string());
        let names: Vec<&str> = open.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(
            names,
            [
                "projects/p1/volumes/root.qcow2",
                "projects/p1/volumes/data",
                "projects/p1/volumes/other",
                "projects/p1/volumes/plugged",
            ]
        );
    }

    /// What v54.2 answers after `vm.remove-device`, while the guest has not let
    /// the disk go: the file is still open.
    #[test]
    fn a_volume_is_open_until_the_guest_has_let_it_go() {
        let info = serde_json::json!({
            "config": { "disks": [
                { "id": "projects~p1~volumes~root", "path": "/dev/vg0/root" },
            ]},
            "device_tree": {
                "_virtio-pci-projects~p1~volumes~root": {},
                "projects~p1~volumes~root": {},
                "_virtio-pci-projects~p1~volumes~data": {},
                "projects~p1~volumes~data": {},
                "_net1": {},
            },
        });
        let open = super::open_volumes(&info.to_string());
        let names: Vec<&str> = open.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(
            names,
            ["projects/p1/volumes/root", "projects/p1/volumes/data"]
        );
    }

    /// A response is framed by its own length, not by the socket closing.
    ///
    /// This is the shape of the worst bug found in this crate. Cloud Hypervisor
    /// answers in milliseconds and then **keeps the connection open**, whatever
    /// `Connection: close` said. The old code read to end-of-file, so it never
    /// returned — and since `observe` calls this, one running guest wedged the
    /// agent's whole pass for ever: no reports, no reconciliation, no error,
    /// nothing in a log to say why.
    ///
    /// The server here does exactly that, because a server that closes politely
    /// cannot show the difference.
    #[tokio::test]
    async fn a_server_that_never_closes_does_not_wedge_the_reader() {
        let dir = std::env::temp_dir().join(format!("vq-frame-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("api.sock");
        let listener = tokio::net::UnixListener::bind(&path).expect("a socket");

        let held = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("a connection");
            let body = r#"{"state":"Running"}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            stream
                .write_all(response.as_bytes())
                .await
                .expect("written");
            stream.flush().await.expect("flushed");
            // …and now hold it open, which is the whole point. Kept until the
            // task is dropped, so the reader has no end-of-file to wait for.
            tokio::time::sleep(std::time::Duration::from_secs(30)).await;
        });

        let mut client = tokio::net::UnixStream::connect(&path)
            .await
            .expect("connects");
        client
            .write_all(request("GET", "/api/v1/vm.info", "").as_bytes())
            .await
            .expect("written");
        client.flush().await.expect("flushed");

        // Two seconds is a hundred times what a local socket needs, and far
        // under the API timeout — so this fails by hanging if the framing is
        // wrong, rather than by quietly taking the timeout path.
        let raw = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            read_one_response(&mut client),
        )
        .await
        .expect("the reader waited for an end-of-file that was never coming")
        .expect("a response");

        assert_eq!(
            parse_response(&raw).expect("parsed"),
            r#"{"state":"Running"}"#
        );
        assert_eq!(
            state_of(&parse_response(&raw).unwrap()),
            InstanceState::Running
        );

        held.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }
    use sha2::Digest;

    use super::*;

    #[test]
    fn only_a_receiver_that_says_so_is_free_to_be_ended() {
        use hostfs::PortUse;
        const QUIET: PortUse = PortUse {
            listening: false,
            connected: false,
        };
        let says = |state: &str| Some(Some(state.to_string()));
        let here = Some(false);
        let failed = Incoming::Receiver(ReceiverPhase::Failed);
        let receiving = Incoming::Receiver(ReceiverPhase::Receiving);

        // Set up halfway: it runs, and nothing was ever sent to it.
        assert_eq!(incoming_is(here, true, QUIET, false, Some(None)), failed);
        assert_eq!(incoming_is(here, false, QUIET, false, Some(None)), failed);
        assert_eq!(incoming_is(Some(true), true, QUIET, false, None), failed);
        assert_eq!(
            incoming_is(Some(true), false, QUIET, false, None),
            Incoming::Absent
        );

        // A guest that arrived long ago and is slow to answer is no receiver.
        assert_eq!(
            incoming_is(here, false, QUIET, false, None),
            Incoming::Unanswered
        );
        assert_eq!(
            incoming_is(None, true, QUIET, false, None),
            Incoming::Unanswered
        );
        assert_eq!(
            incoming_is(here, false, QUIET, false, says("Shutdown")),
            Incoming::Guest
        );

        // Loading what it got, and loaded but not let run.
        assert_eq!(incoming_is(here, true, QUIET, false, None), receiving);
        assert_eq!(
            incoming_is(here, true, QUIET, false, says("Paused")),
            receiving
        );
        assert_eq!(
            incoming_is(here, true, QUIET, false, says("Running")),
            Incoming::Guest
        );
        assert_eq!(
            incoming_is(here, true, QUIET, true, None),
            Incoming::Receiver(ReceiverPhase::Waiting)
        );
    }

    #[test]
    fn a_transfer_shows_in_what_the_vmm_refuses() {
        // Recorded from the VMM's own error chain.
        let raw = b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 2\r\n\r\n\
            [\"Error from API\",\"The VM counters could not be retrieved\",\
            \"VM is currently migrating and can't be modified\"]";
        assert!(says_migrating(
            &parse_response(raw).unwrap_err().to_string()
        ));
        let raw = b"HTTP/1.1 500 Internal Server Error\r\n\r\n[\"VM is not running\"]";
        assert!(!says_migrating(
            &parse_response(raw).unwrap_err().to_string()
        ));
    }
    use crate::host::Nic;

    /// As v54.2 says them. The error is what a VMM answers at the very end of
    /// sending its guest away.
    #[test]
    fn only_a_vmm_that_says_so_has_no_guest() {
        const NONE: &str =
            r#"["Error from API","The VM info is not available","VM is not created"]"#;
        const ERROR: &str =
            r#"["Error from API","API response receive error","receiving on a closed channel"]"#;
        let of = |status: &str, body: &str| {
            let length = body.len();
            let raw = format!("HTTP/1.1 {status} \r\nContent-Length: {length}\r\n\r\n{body}");
            Answer::of(raw.as_bytes())
        };
        assert!(matches!(
            of("200", r#"{"state":"Running"}"#),
            Answer::Guest(_)
        ));
        assert!(matches!(of("404", NONE), Answer::Empty));
        for (status, body) in [
            ("500", ERROR),
            ("404", r#"["Not Found"]"#),
            ("404", ""),
            ("200", "not json"),
        ] {
            assert!(
                matches!(of(status, body), Answer::Unclear),
                "{status} {body}"
            );
        }
        assert!(matches!(Answer::of(b"what?"), Answer::Unclear));
    }

    #[test]
    fn a_disk_outside_the_guests_directory_is_said_with_its_place() {
        let own = Path::new("/run/guests/projects~p1~instances~i1");
        let body = serde_json::json!({ "config": { "disks": [
            { "path": "/run/guests/projects~p1~instances~i1/root.raw" },
            { "path": "/run/guests/projects~p1~instances~i11/root.raw" },
            { "id": "projects~p1~volumes~b", "path": "/dev/vg/velstra+projects+p1+volumes+a" },
            { "path": null, "vhost_user": true },
        ] } });
        let open = open_disks(&body.to_string(), own).unwrap();
        let disk = |volume: Option<&str>, place: &str| OpenDisk {
            volume: volume.map(str::to_string),
            place: place.to_string(),
        };
        let others = "/run/guests/projects~p1~instances~i11/root.raw";
        let opened_as = Some("projects/p1/volumes/b");
        let at = "/dev/vg/velstra+projects+p1+volumes+a";
        assert_eq!(open, [disk(None, others), disk(opened_as, at)]);
        // One without a disk of another place, and answers that say nothing of any.
        assert_eq!(open_disks(r#"{"config":{}}"#, own), Some(Vec::new()));
        for silent in ["", "{}", r#"{"config":null}"#] {
            assert_eq!(open_disks(silent, own), None, "{silent}");
        }
    }

    /// A directory of our own, cleaned up by the test that made it.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(what: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "velstra-nodeagent-{}-{what}-{:?}",
                std::process::id(),
                std::thread::current().id()
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn vmm(scratch: &Scratch) -> CloudHypervisorVmm {
        CloudHypervisorVmm::new(Layout {
            run_dir: scratch.0.join("instances"),
            image_dir: scratch.0.join("images"),
            incoming_dir: scratch.0.join("images/incoming"),
            disk_gib: 100,
            ..Default::default()
        })
    }

    fn transfer(url: &str) -> Transfer {
        Transfer {
            instance: "projects/p1/instances/i1".into(),
            url: url.into(),
            mode: MigrationMode::Live,
            downtime_ms: 300,
            timeout_s: 3600,
            connections: 1,
        }
    }

    fn vmm_args(l: &Layout, r: &VmRequest, socket: &Path) -> Vec<OsString> {
        super::vmm_args(l, r, socket).unwrap()
    }

    #[test]
    fn no_value_of_a_guest_adds_an_option() {
        let mut usual = request_booting(Some("/dev/vg/usual"));
        usual.boot_volume = Some("projects/p1/volumes/usual".into());
        usual.nics = vec![crate::host::Nic {
            tap: "tap0".into(),
            mac: Some("02:00:00:00:00:01".into()),
        }];
        usual.devices = vec![String::new()];
        let names = |args: Vec<OsString>| -> Vec<Vec<String>> {
            let name = |part: &str| part.split('=').next().unwrap().to_string();
            words(&args)
                .iter()
                .map(|word| word.split(',').map(name).collect())
                .collect()
        };
        let layout = Layout::default();
        let socket = Path::new("/run/api.sock");
        let expected = names(vmm_args(&layout, &usual, socket));
        let mut said = 0;
        for (what, request) in crate::options::unusual_requests(&usual) {
            if let Ok(args) = super::vmm_args(&layout, &request, socket) {
                assert_eq!(names(args), expected, "{what}");
                said += 1;
            }
        }
        assert!(said > 0, "nothing was let through, so nothing was compared");
        for at in ["relative", "/a/../b", "/a\nb", "rbd:pool/image"] {
            assert!(
                add_disk_body("projects/p1/volumes/data", at, false, Default::default()).is_err(),
                "{at:?}"
            );
        }
        for url in ["tcp:h:1,tls_dir=/a", "exec:true", "unix:/a,b"] {
            assert!(
                send_args(&encrypted(), &transfer(url), socket).is_err(),
                "{url}"
            );
            assert!(receive_args(&encrypted(), socket, url).is_err(), "{url}");
        }
    }

    fn words(args: &[OsString]) -> Vec<String> {
        args.iter()
            .map(|a| a.to_string_lossy().to_string())
            .collect()
    }

    /// The settings out of the one positional value `ch-remote` takes.
    ///
    /// Split here rather than asserted as separate argv entries, because that is
    /// the shape the tool documents — and asserting the other shape is exactly
    /// how these tests passed while every real transfer was refused with
    /// "unexpected argument".
    fn settings(args: &[OsString]) -> Vec<String> {
        words(args)
            .last()
            .map(|value| value.split(',').map(str::to_string).collect())
            .unwrap_or_default()
    }

    #[tokio::test]
    async fn a_disk_is_the_size_that_was_asked_for_and_making_it_twice_is_fine() {
        let scratch = Scratch::new("disk");
        let vmm = vmm(&scratch);
        vmm.create_disk(
            "projects/p1/instances/i1",
            2,
            "projects/p1/images/sha256-abc",
            velstra_cloud_model::resources::ImageFormat::Raw,
        )
        .await
        .unwrap();
        let path = vmm.disk("projects/p1/instances/i1");
        assert_eq!(
            std::fs::metadata(&path).unwrap().len(),
            2 * 1024 * 1024 * 1024
        );
        // Idempotence, on a method that would otherwise truncate a guest's
        // root disk on the second pass over the same instance.
        vmm.create_disk(
            "projects/p1/instances/i1",
            2,
            "projects/p1/images/sha256-abc",
            velstra_cloud_model::resources::ImageFormat::Raw,
        )
        .await
        .unwrap();
        assert!(path.exists());
    }

    #[tokio::test]
    async fn a_disk_that_exists_is_what_observe_reports() {
        let scratch = Scratch::new("observe");
        let vmm = vmm(&scratch);
        vmm.create_disk(
            "projects/p1/instances/i1",
            1,
            "projects/p1/images/sha256-abc",
            velstra_cloud_model::resources::ImageFormat::Raw,
        )
        .await
        .unwrap();
        let host = vmm.observe().await.unwrap();
        let disk_of = |guest| vmm.root_disk_gib(guest);
        let there = disk_of("projects/p1/instances/i1").await.unwrap();
        assert_eq!(there, Some(1));
        let none = disk_of("projects/p1/instances/i2").await.unwrap();
        assert_eq!(none, None);
        // No socket, so nothing is running — and that is a fact read off the
        // machine, not a memory of never having started it.
        assert!(host.vms.is_empty());
        assert!(host.receivers.is_empty(), "a receiver was invented");
        assert!(host.sending.is_empty());
    }

    #[tokio::test]
    async fn an_image_is_only_cached_once_its_bytes_hash_to_its_name() {
        let scratch = Scratch::new("image");
        let vmm = vmm(&scratch);
        std::fs::create_dir_all(&vmm.layout.incoming_dir).unwrap();

        let bytes = b"a small disk image";
        let digest: String = sha2::Sha256::digest(bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        // The object may be called anything; the bytes are filed under their
        // digest, which is what makes one node's copy serve every name.
        let image = "projects/p1/images/debian-13";
        let value = format!("sha256:{digest}");
        let stored = format!("sha256-{digest}");
        std::fs::write(vmm.layout.incoming_dir.join(&stored), bytes).unwrap();

        // The source names a file that does not exist: the copy already in
        // `incoming` must be what is verified and published, and if the fetch
        // were attempted anyway this would fail rather than pass quietly.
        pulled(&vmm, image, &value, "file:///nonexistent")
            .await
            .unwrap();
        assert!(vmm.observe().await.unwrap().images.contains(&stored));
    }

    #[tokio::test]
    async fn bytes_that_are_not_what_they_claim_are_refused_and_kept() {
        let scratch = Scratch::new("badimage");
        let vmm = vmm(&scratch);
        std::fs::create_dir_all(&vmm.layout.incoming_dir).unwrap();

        let digest: String = sha2::Sha256::digest(b"the real thing")
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let image = "projects/p1/images/debian-13";
        let value = format!("sha256:{digest}");
        let arrived = vmm.layout.incoming_dir.join(format!("sha256-{digest}"));
        std::fs::write(&arrived, b"something else entirely").unwrap();

        let err = pulled(&vmm, image, &value, "file:///nonexistent")
            .await
            .unwrap_err();
        let said = err.to_string();
        assert!(said.contains("what arrived"), "{said}");
        // The answer is about the record.
        let wrong: String = sha2::Sha256::digest(b"something else entirely")
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        assert!(!said.contains(&wrong), "{said}");
        assert!(
            vmm.observe().await.unwrap().images.is_empty(),
            "a node cached bytes it had not verified"
        );
        // Kept, but out of the way. Left under the name it was fetched as, the
        // next pass hashed the same wrong bytes and refused again for ever —
        // that image was bricked on that node until somebody deleted a file by
        // hand. Moved aside, the evidence survives and a retry has somewhere
        // to land.
        assert!(
            !arrived.exists(),
            "a bad copy still blocks the name it came under"
        );
        assert!(
            arrived.with_extension("rejected").exists(),
            "the evidence was deleted rather than set aside"
        );
        // And it is not reported as a fetch in progress. It was, for as long
        // as the file existed — which was for ever, because nothing under
        // `incoming` was ever deleted. So this node told the cell it was
        // fetching an image it had already refused.
        assert!(
            vmm.observe().await.unwrap().fetching.is_empty(),
            "a refused copy is reported as an arrival"
        );
    }

    /// A bad copy that cannot be set aside is removed rather than blocking the
    /// name for ever.
    ///
    /// The rename used to warn and carry on while the sentence still promised
    /// "the copy is kept as …". The bytes stayed under the incoming name, every
    /// later pass re-hashed and re-refused them, and the platform said a file
    /// was somewhere it was not.
    #[tokio::test]
    async fn a_bad_copy_that_cannot_be_set_aside_is_removed_rather_than_blocking_the_name() {
        let scratch = Scratch::new("badimage-stuck");
        let vmm = vmm(&scratch);
        std::fs::create_dir_all(&vmm.layout.incoming_dir).unwrap();

        let digest: String = sha2::Sha256::digest(b"the real thing")
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let value = format!("sha256:{digest}");
        let arrived = vmm.layout.incoming_dir.join(format!("sha256-{digest}"));
        std::fs::write(&arrived, b"something else entirely").unwrap();
        // A directory where the rejected copy would go: the rename cannot win.
        std::fs::create_dir_all(arrived.with_extension("rejected")).unwrap();

        let err = pulled(&vmm, "projects/p1/images/x", &value, "file:///nonexistent")
            .await
            .unwrap_err();
        assert!(
            !arrived.exists(),
            "a bad copy that could not be set aside still blocks its name"
        );
        assert!(
            !err.to_string().contains("is kept as"),
            "the refusal claims a copy was kept that was not: {err}"
        );
    }

    /// Bytes under `incoming` that nobody is coming back for are reclaimed on
    /// the sweep that already exists — never inside the fetch, where the
    /// evidence has to survive the pass that made it.
    #[tokio::test]
    async fn what_nobody_is_coming_back_for_is_reclaimed() {
        let scratch = Scratch::new("reclaim");
        let vmm = vmm(&scratch);
        std::fs::create_dir_all(&vmm.layout.incoming_dir).unwrap();
        let rejected = vmm.layout.incoming_dir.join("sha256-abc.rejected");
        std::fs::write(&rejected, b"bad").unwrap();

        // Nothing is old enough yet with a long retention.
        assert_eq!(vmm.forget_stale_arrivals(86_400).await, 0);
        assert!(rejected.exists());

        // With none, everything under `incoming` has outlived its keep.
        assert_eq!(vmm.forget_stale_arrivals(0).await, 1);
        assert!(!rejected.exists());
    }

    #[tokio::test]
    async fn an_image_without_a_digest_in_its_name_is_refused() {
        // Nothing can be verified about it, and a node that boots unverified
        // bytes is a node whose tenant isolation rests on the network alone.
        let scratch = Scratch::new("nodigest");
        let err = vmm(&scratch)
            .pull_image(
                "projects/p1/images/ubuntu-latest",
                // No digest at all: a name is not one, and this is the case the
                // refusal is for — a node that downloads bytes it cannot check
                // is a node whose tenant isolation rests on the network alone.
                "",
                from_url("http://images.invalid/x"),
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("verify"), "{err}");
    }

    #[tokio::test]
    async fn a_receiver_that_has_no_disk_to_resume_into_is_refused_before_it_listens() {
        // Cheap to check here and expensive to find out later: the guest's
        // configuration names a disk path, and the destination resolves it
        // against its own filesystem after the memory has been copied.
        let scratch = Scratch::new("nodisk");
        let vmm = vmm(&scratch);
        let request = VmRequest {
            devices: Vec::new(),
            instance: "projects/p1/instances/i1".into(),
            vcpus: 2,
            memory_mib: 2048,
            image: "projects/p1/images/sha256-abc".into(),
            root_disk_gib: 20,
            boot_disk: None,
            boot_volume: None,
            nics: vec![],
            cpu_baseline: None,
            machine_type: None,
            cloud_init: None,
        };
        let err = vmm
            .prepare_receiver(&request, &[], MigrationMode::Live)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("root disk"), "{err}");
    }

    /// A node with the certificates a transfer over the network needs.
    fn encrypted() -> Layout {
        Layout {
            migration_tls_dir: Some(PathBuf::from("/etc/velstra/migration")),
            ..Default::default()
        }
    }

    /// Started without it, the guest would run and nobody would say what is missing.
    #[tokio::test]
    async fn a_guest_that_wants_a_device_is_not_started_without_it() {
        let vmm = CloudHypervisorVmm::new(Layout::default());
        let mut request = request_booting(Some("/dev/vg/root"));
        request.devices = vec!["0000:41:00.0".into()];
        let why = vmm.start(&request).await.unwrap_err().to_string();
        assert!(why.contains("PCI device") && why.contains("qemu"), "{why}");
    }

    /// `echo` stands in for a binary that is no Cloud Hypervisor release.
    #[tokio::test]
    async fn an_unknown_hypervisor_starts_nothing_and_receives_nothing() {
        let scratch = Scratch::new("refused");
        let vmm = CloudHypervisorVmm::new(Layout {
            binary: "echo".into(),
            ..vmm(&scratch).layout().clone()
        });
        let request = request_booting(None);
        let start = vmm.start(&request).await.unwrap_err();
        assert!(start.to_string().contains("v54.2 or later"), "{start}");
        assert!(
            !vmm.dir(&request.instance).exists(),
            "something was prepared for a guest that may not start"
        );

        std::fs::create_dir_all(vmm.dir(&request.instance)).unwrap();
        std::fs::write(vmm.disk(&request.instance), b"").unwrap();
        let receive = vmm
            .prepare_receiver(&request, &[], MigrationMode::Live)
            .await
            .unwrap_err();
        assert!(receive.to_string().contains("v54.2 or later"), "{receive}");
    }

    #[test]
    fn a_transfer_says_exactly_what_the_documentation_says_it_should() {
        let layout = encrypted();
        let args = send_args(
            &layout,
            &transfer("tcp:10.0.0.2:4901"),
            std::path::Path::new("/s"),
        )
        .unwrap();
        assert!(words(&args).contains(&"send-migration".to_string()));
        let args = settings(&args);
        assert!(args.contains(&"destination_url=tcp:10.0.0.2:4901".to_string()));
        assert!(args.contains(&"downtime_ms=300".to_string()));
        assert!(args.contains(&"timeout_s=3600".to_string()));
        assert!(args.contains(&"memory_mode=precopy".to_string()));
        // Giving the guest back is the only safe answer to a transfer that will
        // not converge.
        assert!(
            args.contains(&"timeout_strategy=cancel".to_string()),
            "{args:?}"
        );

        let receiving =
            words(&receive_args(&layout, std::path::Path::new("/s"), "tcp:10.0.0.2:4901").unwrap());
        assert!(receiving.contains(&"receive-migration".to_string()));
        // One comma-joined argument, like the sender's.
        assert!(
            receiving.contains(
                &"receiver_url=tcp:10.0.0.2:4901,tls_dir=/etc/velstra/migration".to_string()
            ),
            "{receiving:?}"
        );
        // And what a receiver was started with is what a later pass reads back
        // to answer "where is it listening".
        assert_eq!(
            hostfs::url_in(&receiving.join(" ")).as_deref(),
            Some("tcp:10.0.0.2:4901")
        );
    }

    #[test]
    fn the_combination_the_documentation_calls_unsupported_is_refused_here() {
        // More than one connection over a unix socket. Passing it through would
        // fail at the far end, after the receiver was up and the operator had
        // been told the migration had started.
        let layout = Layout::default();
        let mut local = transfer("unix:/var/lib/velstra/instances/p~i1/migrate.sock");
        local.connections = 4;
        let err = send_args(&layout, &local, std::path::Path::new("/s")).unwrap_err();
        assert!(err.to_string().contains("unix socket"), "{err}");

        local.connections = 1;
        assert!(send_args(&layout, &local, std::path::Path::new("/s")).is_ok());
    }

    #[test]
    fn tls_is_only_ever_asked_for_over_tcp() {
        // Both ends refuse it over a unix socket, and asking anyway would turn
        // a local VMM upgrade into a failed migration.
        let layout = encrypted();
        let remote = settings(
            &send_args(
                &layout,
                &transfer("tcp:10.0.0.2:4901"),
                std::path::Path::new("/s"),
            )
            .unwrap(),
        );
        assert!(
            remote.contains(&"tls_dir=/etc/velstra/migration".to_string()),
            "{remote:?}"
        );

        let local = settings(
            &send_args(
                &layout,
                &transfer("unix:/tmp/s"),
                std::path::Path::new("/s"),
            )
            .unwrap(),
        );
        assert!(
            !local
                .iter()
                .any(|a| a.starts_with("tls_dir=") || a.starts_with("local=")),
            "{local:?}"
        );
        let local =
            words(&receive_args(&layout, std::path::Path::new("/s"), "unix:/tmp/s").unwrap());
        assert!(
            local.contains(&"receiver_url=unix:/tmp/s".to_string()),
            "{local:?}"
        );
    }

    /// A guest's memory does not cross a network in the clear, from either end.
    ///
    /// The sender used to add TLS when it had certificates and say nothing when
    /// it had none, and the receiver never added it at all — so with
    /// certificates every transfer failed, and without them every transfer was
    /// plaintext.
    #[tokio::test]
    async fn a_transfer_over_the_network_without_certificates_is_refused_at_both_ends() {
        let bare = Layout::default();
        let at = std::path::Path::new("/s");
        for refused in [
            send_args(&bare, &transfer("tcp:10.0.0.2:4901"), at),
            receive_args(&bare, at, "tcp:10.0.0.2:4901"),
        ] {
            let why = refused.unwrap_err().to_string();
            assert!(why.contains("certificate directory"), "{why}");
        }
        // One machine needs none.
        assert!(send_args(&bare, &transfer("unix:/tmp/s"), at).is_ok());
        assert!(receive_args(&bare, at, "unix:/tmp/s").is_ok());

        // And the node says so before it starts a VMM to receive into.
        let node = CloudHypervisorVmm::new(Layout {
            migration_address: Some("10.0.0.2".into()),
            ..Default::default()
        });
        let request = VmRequest {
            devices: Vec::new(),
            instance: "projects/p1/instances/i1".into(),
            vcpus: 2,
            memory_mib: 2048,
            image: "projects/p1/images/sha256-abc".into(),
            root_disk_gib: 20,
            boot_disk: None,
            boot_volume: None,
            nics: vec![],
            cpu_baseline: None,
            machine_type: None,
            cloud_init: None,
        };
        let why = node
            .prepare_receiver(&request, &[], MigrationMode::Live)
            .await
            .unwrap_err()
            .to_string();
        assert!(why.contains("certificate directory"), "{why}");
    }

    #[test]
    fn a_reboot_migration_is_not_a_transfer_and_says_so() {
        let mut reboot = transfer("tcp:10.0.0.2:4901");
        reboot.mode = MigrationMode::Reboot;
        let err = send_args(&Layout::default(), &reboot, std::path::Path::new("/s")).unwrap_err();
        assert!(
            err.to_string().contains("stop here and a start there"),
            "{err}"
        );
    }

    #[test]
    fn a_guest_is_started_with_the_taps_in_the_order_its_ports_are_declared() {
        // The guest's NIC order is the order of this list, and a guest that
        // finds its addresses on the wrong NIC after a move is an outage with
        // no error message.
        let request = VmRequest {
            devices: Vec::new(),
            instance: "projects/p1/instances/i1".into(),
            vcpus: 4,
            memory_mib: 8192,
            image: "projects/p1/images/sha256-abc".into(),
            root_disk_gib: 20,
            boot_disk: None,
            boot_volume: None,
            nics: vec![
                Nic {
                    tap: "vt-a".into(),
                    mac: Some("52:54:00:00:00:0a".into()),
                },
                Nic {
                    tap: "vt-b".into(),
                    mac: None,
                },
            ],
            cpu_baseline: None,
            machine_type: None,
            cloud_init: None,
        };
        let args = words(&vmm_args(
            &Layout::default(),
            &request,
            std::path::Path::new("/s"),
        ));
        let nets: Vec<&String> = args.iter().filter(|a| a.starts_with("tap=")).collect();
        // The MAC travels with the tap: a guest whose NIC comes up with an
        // address the platform never recorded is one DHCP cannot recognise and
        // the metadata service cannot describe.
        let off = "offload_tso=off,offload_ufo=off,offload_csum=off";
        assert_eq!(
            nets,
            [
                &format!("tap=vt-a,{off},mac=52:54:00:00:00:0a"),
                &format!("tap=vt-b,{off}"),
            ]
        );
        assert!(args.contains(&"boot=4".to_string()));
        assert!(args.contains(&"size=8192M".to_string()));
    }

    fn request_booting(boot_disk: Option<&str>) -> VmRequest {
        VmRequest {
            devices: Vec::new(),
            instance: "projects/p1/instances/i1".into(),
            vcpus: 1,
            memory_mib: 512,
            image: "projects/p1/images/sha256-abc".into(),
            root_disk_gib: 1,
            boot_disk: boot_disk.map(str::to_string),
            boot_volume: boot_disk.map(|_| "projects/p1/volumes/root".to_string()),
            nics: Vec::new(),
            cpu_baseline: None,
            machine_type: None,
            cloud_init: None,
        }
    }

    fn root_disk_argument(boot_disk: Option<&str>) -> String {
        let args = words(&vmm_args(
            &Layout::default(),
            &request_booting(boot_disk),
            std::path::Path::new("/s"),
        ));
        let at = args.iter().position(|a| a == "--disk").expect("a disk");
        args[at + 1].clone()
    }

    #[test]
    fn the_root_disk_always_says_what_format_it_is() {
        let local = root_disk_argument(None);
        assert!(local.contains(",image_type=raw"), "{local}");
        let pool_file = root_disk_argument(Some("/srv/pool/root.qcow2"));
        assert!(pool_file.contains(",image_type=qcow2"), "{pool_file}");
        let device = root_disk_argument(Some("/dev/vg0/velstra-projects-p1-volumes-root"));
        assert!(device.contains(",image_type=raw"), "{device}");
    }

    #[test]
    fn a_plugged_disk_always_says_what_format_it_is() {
        let limits = velstra_cloud_model::throttle::Limits::default();
        let volume = "projects/p1/volumes/data";
        let device = add_disk_body(volume, "/dev/vg0/velstra-data", false, limits).unwrap();
        assert_eq!(device["id"], "projects~p1~volumes~data");
        assert_eq!(device["image_type"], "Raw");
        assert_eq!(device["readonly"], false);
        let file = add_disk_body(volume, "/srv/pool/data.qcow2", true, limits).unwrap();
        assert_eq!(file["image_type"], "Qcow2");
        assert_eq!(file["path"], "/srv/pool/data.qcow2");
    }

    #[test]
    fn an_answer_from_the_vmm_is_read_as_a_status_and_a_body() {
        let ok = b"HTTP/1.1 200 OK\r\nContent-Length: 20\r\n\r\n{\"state\":\"Running\"}";
        assert_eq!(
            state_of(&parse_response(ok).unwrap()),
            InstanceState::Running
        );

        let refused = b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n";
        assert!(parse_response(refused).is_err());

        let truncated = b"HTTP/1.1 200 OK\r\nContent-Len";
        assert!(parse_response(truncated).is_err());
    }

    #[test]
    fn a_vm_the_hypervisor_cannot_describe_is_failed_not_stopped() {
        // The two want different things done about them: one is restarted, the
        // other is left alone.
        assert_eq!(state_of("{\"state\":\"Paused\"}"), InstanceState::Stopped);
        assert_eq!(state_of("not json at all"), InstanceState::Failed);
    }

    #[test]
    fn a_request_says_how_long_its_body_is() {
        let r = request("PUT", "/api/v1/vm.shutdown", "{}");
        assert!(r.contains("Content-Length: 2"));
        assert!(r.ends_with("\r\n\r\n{}"));
    }
    #[test]
    fn a_running_guest_says_its_release() {
        let ping = r#"{"build_version":"v54.2.0","version":"54.2.0","pid":7,"features":[]}"#;
        assert_eq!(guest_hypervisor(ping).unwrap().version, "v54.2.0");
        assert_eq!(guest_hypervisor("{}"), None);
        assert_eq!(guest_hypervisor(""), None);
    }

    /// The size comes out of `vm.info`, which the VMM already answers.
    ///
    /// Without this, a resize of a Cloud Hypervisor guest showed nothing
    /// pending — the spec said one thing, the machine ran another, and the
    /// object read as settled. That is the silent divergence the pending-change
    /// work exists to remove, and it was still there on this backend.
    #[test]
    fn the_running_size_is_read_out_of_what_the_vmm_already_reports() {
        let info = r#"{
            "state": "Running",
            "config": {
                "cpus": { "boot_vcpus": 4, "max_vcpus": 8 },
                "memory": { "size": 8589934592, "shared": false }
            }
        }"#;
        let size = size_of(info, 40).expect("vm.info carries a size");
        assert_eq!(size.vcpus, 4);
        // Bytes on the wire, mebibytes where a person reads them.
        assert_eq!(size.memory_mib, 8192);
        assert_eq!(size.root_disk_gib, 40);
    }

    /// A shape this build does not know reports nothing, not a guess.
    ///
    /// A wrong number here reads as a pending change nobody asked for, and an
    /// operator chasing a resize that never happened is worse off than one who
    /// sees nothing.
    #[test]
    fn an_unfamiliar_shape_reports_no_size_rather_than_a_wrong_one() {
        assert!(size_of("{}", 40).is_none());
        assert!(size_of(r#"{"config":{"cpus":{}}}"#, 40).is_none());
        assert!(size_of(r#"{"config":{"cpus":{"boot_vcpus":4}}}"#, 40).is_none());
        assert!(size_of("not json at all", 40).is_none());
    }
}

/// `vm.counters`, added up.
///
/// This backend answers with an object keyed by device id, each holding its own
/// counters — a different shape from QEMU's list, which is why the two are
/// parsed in two places rather than through one type that would have to be
/// wrong for one of them.
///
/// Every device, including the root disk: it is a disk this guest is using, and
/// leaving it out would answer "no disk traffic" about a guest that does
/// nothing but write to it. Names vary by version (`read_bytes`, `_disk0_read_bytes`),
/// so the counters are matched by what their key *ends* with.
pub fn disk_traffic_of(body: &str) -> crate::host::DiskTraffic {
    let mut out = crate::host::DiskTraffic::default();
    let Ok(answer) = serde_json::from_str::<serde_json::Value>(body) else {
        return out;
    };
    let Some(devices) = answer.as_object() else {
        return out;
    };
    for (device, counters) in devices {
        // Only the block devices. Cloud Hypervisor keys this answer by device
        // id — `_disk0`, `_net0` — and the counter names underneath are the
        // same words for both, so reading them all would add a guest's network
        // traffic to its disk figures. The taps already carry the network side,
        // and counting it twice in two units is worse than not counting it.
        if !device.contains("disk") {
            continue;
        }
        let Some(counters) = counters.as_object() else {
            continue;
        };
        for (key, value) in counters {
            let Some(number) = value.as_u64() else {
                continue;
            };
            if key.ends_with("read_bytes") {
                out.read_bytes = out.read_bytes.saturating_add(number);
            } else if key.ends_with("write_bytes") {
                out.write_bytes = out.write_bytes.saturating_add(number);
            } else if key.ends_with("read_ops") {
                out.read_ops = out.read_ops.saturating_add(number);
            } else if key.ends_with("write_ops") {
                out.write_ops = out.write_ops.saturating_add(number);
            }
        }
    }
    out
}

#[cfg(test)]
mod counters_tests {
    use super::*;

    /// The shape this backend really answers with: an object per device, and
    /// the block ones counted while the network ones are left to the taps.
    #[test]
    fn the_disks_are_counted_and_the_wires_are_not() {
        let body = r#"{
            "_disk0": {
                "read_bytes": 1048576, "write_bytes": 4194304,
                "read_ops": 64, "write_ops": 128
            },
            "_disk1": {
                "read_bytes": 2000, "write_bytes": 3000,
                "read_ops": 2, "write_ops": 3
            }
        }"#;
        let seen = disk_traffic_of(body);
        assert_eq!(seen.read_bytes, 1_050_576);
        assert_eq!(seen.write_bytes, 4_197_304);
        assert_eq!(seen.read_ops, 66);
        assert_eq!(seen.write_ops, 131);
    }

    /// A guest's wires are not its disks. The counter names are the same
    /// words under both, so reading every device would add the network
    /// traffic to the disk figures — and the taps already carry that side.
    #[test]
    fn the_network_counters_are_left_alone_even_beside_a_disk() {
        let body = r#"{
            "_net0": {"read_bytes": 900, "write_bytes": 800, "read_ops": 9, "write_ops": 8},
            "_disk0": {"read_bytes": 10, "write_bytes": 20, "read_ops": 1, "write_ops": 2}
        }"#;
        let seen = disk_traffic_of(body);
        assert_eq!(seen.read_bytes, 10, "the wires were counted as a disk");
        assert_eq!(seen.write_bytes, 20);
        assert_eq!(seen.read_ops, 1);
        assert_eq!(seen.write_ops, 2);

        let only_wires = r#"{"_net0": {"read_bytes": 900, "write_bytes": 800}}"#;
        assert_eq!(
            disk_traffic_of(only_wires),
            crate::host::DiskTraffic::default()
        );
    }

    /// And a body that is not an object is nothing rather than a panic.
    #[test]
    fn an_odd_body_reads_as_nothing() {
        assert_eq!(
            disk_traffic_of("not json"),
            crate::host::DiskTraffic::default()
        );
        assert_eq!(disk_traffic_of("[]"), crate::host::DiskTraffic::default());
    }
}
