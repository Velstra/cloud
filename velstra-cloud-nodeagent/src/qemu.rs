//! QEMU, one process per guest, under systemd, driven over QMP.
//!
//! ## What is true on this machine, and what is not
//!
//! The QMP framing, command lines, and run-state mapping are covered by unit
//! tests. Boot-volume startup and cross-node live migration have also been
//! exercised against real QEMU processes; those observations do not replace
//! testing every storage, network, and failure combination.
//!
//! ## The shape of a migration here
//!
//! It is the mirror image of Cloud Hypervisor's, which is what makes one trait
//! fit both:
//!
//! 1. The destination starts the guest's QEMU with `-incoming tcp:ADDRESS:PORT` (or
//!    `-incoming unix:/path` on one machine). That process *is* the guest's VMM
//!    — it sits in the `inmigrate` run state until a guest arrives, which is
//!    also how this node observes that a receiver is ready.
//! 2. The source sets `downtime-limit` and then issues `migrate` over QMP.
//!    QMP's `migrate` returns as soon as the transfer has started, which is
//!    what `-d` means on the human monitor; progress and completion come from
//!    `query-migrate`.
//! 3. `migrate_cancel` abandons it, and under pre-copy the guest is still
//!    running here when it does.
//!
//! Two things QEMU shares with the other backend and which the model refuses
//! before anything is copied: the kernel and disk must be reachable at the same
//! paths on both machines, and the two versions must be close enough to
//! deserialise each other's device state.

use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsString,
    path::{Path, PathBuf},
};

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use velstra_cloud_model::{
    carried::{Arriving, DeviceOptions},
    handover::ReceiverPhase,
    hypervisor::{GuestHypervisor, board_version, to_start_with},
    migration::MigrationMode,
    resources::{Capacity, InstanceState},
    throttle::Limits,
};

use crate::{
    cephadm::CephAdmin,
    disk_image,
    disk_transfer::DiskHere,
    file_calls::on_file_within,
    guest_cgroups::GuestCgroups,
    guest_failures::{Failures, with_reason},
    guest_sockets::{INCOMING_MONITOR, MIGRATE, MONITOR},
    guest_units::{self, Silences},
    host::{
        HostError, HostState, OpenDisk, ReceivedVolume, Receiver, Result, Transfer, VmObservation,
        VmRequest, Vmm,
    },
    hostfs::{self, Boot, Console, Layout, unslug},
    image_fetch::{self, ImageSource},
    old_errors,
    options::{Options, checked_transfer_url},
    qemu_release::QemuRelease,
    volume_device::{self, block_node_name},
};

const MIB: u64 = 1024 * 1024;

/// A guest's unit, and the unit of one that arrived by migration.
const UNIT_PREFIXES: [&str; 2] = ["velstra-vm-", "velstra-in-"];

/// How long to wait for a receiver that was just started to answer. Its address
/// is given out next.
const RECEIVER_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

pub struct QemuVmm {
    layout: Layout,
    cgroups: GuestCgroups,
    /// Ceph's tools, held rather than built per observation.
    ///
    /// Held for two reasons. It keeps whatever binaries this node was
    /// configured with instead of silently reverting to the defaults on the
    /// observation path; and [`CephAdmin`] only says a standing failure once
    /// per spell, which a value rebuilt every pass would defeat by making
    /// every pass the first one.
    cephadm: CephAdmin,
    release: QemuRelease,
    silences: Silences,
    failures: Failures,
}

impl QemuVmm {
    /// `layout.binary` is the QEMU to run — `qemu-system-x86_64` on a normal
    /// node — and `layout.firmware` is what it boots.
    pub fn new(layout: Layout) -> Self {
        let release = QemuRelease::new(&layout.binary);
        Self {
            cgroups: GuestCgroups::new(layout.scope, &layout.slice),
            layout,
            cephadm: CephAdmin::default(),
            release,
            silences: Silences::default(),
            failures: Failures::default(),
        }
    }

    /// Point this VMM's Ceph observation at particular binaries.
    ///
    /// The counterpart to the agent's own `with_ceph_tools`: the deployment
    /// path and the observation path are two different call sites, and a test
    /// that redirected only one of them would be testing the redirection
    /// rather than the node.
    pub fn with_ceph_tools(mut self, cephadm: CephAdmin) -> Self {
        self.cephadm = cephadm;
        self
    }

    pub fn layout(&self) -> &Layout {
        &self.layout
    }

    fn monitor(&self, instance: &str) -> PathBuf {
        self.layout.socket(instance, MONITOR)
    }

    fn migrate_socket(&self, instance: &str) -> PathBuf {
        self.layout.socket(instance, MIGRATE)
    }

    fn unit(&self, instance: &str) -> String {
        format!("velstra-vm-{}", hostfs::unit_slug(instance))
    }

    /// The VMM an **arriving** guest resumes into, and the monitor it answers on.
    ///
    /// Distinct from [`Self::unit`], and it has to be: an in-place VMM upgrade
    /// migrates a guest to the node it is already on, so the outgoing QEMU still
    /// holds that unit name and that monitor path while the incoming one is
    /// started. `systemd-run` refuses the name outright — "already loaded or has
    /// a fragment file" — which is how this was found, by running the whole chain
    /// against a real hypervisor.
    ///
    /// A guest that arrived this way keeps the incoming pair for the rest of its
    /// life on this node: a transient unit cannot be renamed.
    fn incoming_unit(&self, instance: &str) -> String {
        format!("velstra-in-{}", hostfs::unit_slug(instance))
    }

    /// Every unit this guest may run in.
    fn units(&self, instance: &str) -> [String; 2] {
        [self.unit(instance), self.incoming_unit(instance)]
    }

    fn incoming_monitor(&self, instance: &str) -> PathBuf {
        self.layout.socket(instance, INCOMING_MONITOR)
    }

    /// Only where this machine makes them: one in the guest's directory may be
    /// another machine's, and in use.
    fn forget_receiver_sockets(&self, instance: &str) {
        let _ = std::fs::remove_file(self.layout.socket(instance, INCOMING_MONITOR));
        let _ = std::fs::remove_file(self.migrate_socket(instance));
    }

    async fn write_cloud_init_seed(&self, request: &VmRequest) -> Result<()> {
        let Some(seed) = &request.cloud_init else {
            return Ok(());
        };
        let dir = self.layout.dir(&request.instance);
        let source = dir.join("cloud-init");
        let output = dir.join("seed.iso.new");
        let (files, to, old) = (seed.clone(), source.clone(), output.clone());
        on_file_within(&dir, hostfs::LOOK_TAKES, move |_| {
            std::fs::create_dir_all(&to)?;
            std::fs::write(to.join("meta-data"), &files.meta_data)?;
            std::fs::write(to.join("user-data"), &files.user_data)?;
            std::fs::write(to.join("network-config"), &files.network_config)?;
            let _ = std::fs::remove_file(old);
            Ok(())
        })
        .await?;
        let result = tokio::process::Command::new("genisoimage")
            .args(["-quiet", "-volid", "cidata", "-joliet", "-rock", "-output"])
            .arg(&output)
            .arg(&source)
            .output()
            .await
            .map_err(|e| HostError::failed(format!("could not run genisoimage: {e}")))?;
        if !result.status.success() {
            return Err(HostError::failed(format!(
                "genisoimage could not build the cloud-init seed: {}",
                String::from_utf8_lossy(&result.stderr).trim()
            )));
        }
        on_file_within(&dir, hostfs::LOOK_TAKES, move |dir| {
            Ok(std::fs::rename(output, dir.join("seed.iso"))?)
        })
        .await
    }

    /// Whether no VMM of this guest is left in either of its units.
    async fn has_ended(&self, instance: &str) -> bool {
        let units = [self.unit(instance), self.incoming_unit(instance)];
        guest_units::are_over(self.layout.scope, &units).await
    }

    /// The PCI devices its VMMs were started with, of both units as long as they are
    /// not over. `None` when nobody can say.
    async fn passed_to(&self, instance: &str) -> Option<Vec<String>> {
        let mut held = Vec::new();
        for unit in [self.unit(instance), self.incoming_unit(instance)] {
            let is_over = guest_units::is_over(self.layout.scope, &unit).await;
            if !is_over.unwrap_or(false) {
                let command = hostfs::unit_command(self.layout.scope, &unit).await?;
                held.extend(passed_devices(&command));
            }
        }
        Some(held)
    }

    /// The devices of units that are not running and not over either, with no directory
    /// beside them: a VMM that is still stopping holds what it had.
    async fn note_the_rest(&self, units: Option<BTreeSet<String>>, host: &mut HostState) {
        host.may_run_others = units.is_none();
        for unit in units.into_iter().flatten() {
            let slugged = UNIT_PREFIXES.iter().find_map(|p| unit.strip_prefix(p));
            let Some(instance) = slugged.map(hostfs::from_unit_slug) else {
                continue;
            };
            if host.vms.contains_key(&instance) || host.silent_on_disks.contains(&instance) {
                continue;
            }
            let devices = noted(host, &instance, self.passed_to(&instance).await);
            if !devices.is_empty() {
                host.also_held.insert(instance, devices);
            }
        }
    }

    /// Which of the two VMMs is this guest's, right now. The ordinary pair wins
    /// when both are there, which is the state during a transfer: the guest is
    /// still the outgoing one until it is not.
    async fn live(&self, instance: &str) -> (String, PathBuf) {
        let monitor = self.monitor(instance);
        if !monitor.exists() {
            let incoming = self.incoming_monitor(instance);
            if incoming.exists() {
                return (self.incoming_unit(instance), incoming);
            }
        }
        (self.unit(instance), monitor)
    }

    /// One QMP command.
    ///
    /// **Untested:** needs a live QEMU. The handshake it performs and the reply
    /// parsing it uses are tested separately against bytes.
    ///
    /// A fresh connection per command, deliberately: a long-lived monitor
    /// connection is a piece of state this process would have to keep correct
    /// across a VMM restart, and the whole design of this crate is that it keeps
    /// none.
    async fn qmp(&self, instance: &str, command: &str, arguments: Value) -> Result<Value> {
        let (_, socket) = self.live(instance).await;
        self.qmp_at(&socket, command, arguments).await
    }

    /// The same, against a monitor the caller names — needed by the receiver
    /// paths, which must ask the *incoming* VMM even while the outgoing one is
    /// still answering on its own socket.
    async fn qmp_at(&self, socket: &Path, command: &str, arguments: Value) -> Result<Value> {
        self.qmp_at_with_timeout(
            socket,
            command,
            arguments,
            std::time::Duration::from_secs(5),
        )
        .await
    }

    async fn qmp_at_with_timeout(
        &self,
        socket: &Path,
        command: &str,
        arguments: Value,
        limit: std::time::Duration,
    ) -> Result<Value> {
        let mut answers = self.qmp_all(socket, &[(command, arguments)], limit).await?;
        answers.remove(0)
    }

    /// Several commands over one connection, each with its own answer.
    async fn qmp_all(
        &self,
        socket: &Path,
        commands: &[(&str, Value)],
        limit: std::time::Duration,
    ) -> Result<Vec<Result<Value>>> {
        let socket = socket.to_path_buf();
        let named = commands.first().map_or("nothing", |(name, _)| *name);
        tokio::time::timeout(limit, async {
            let stream = tokio::net::UnixStream::connect(&socket)
                .await
                .map_err(|e| {
                    HostError::failed(format!("{} is not answering: {e}", socket.display()))
                })?;
            let (read, mut write) = stream.into_split();
            let mut lines = BufReader::new(read).lines();

            // The greeting comes first, unasked. Then capabilities negotiation,
            // which QEMU requires before it will accept anything else.
            let _greeting = lines.next_line().await?;
            ask(&mut write, &json!({ "execute": "qmp_capabilities" })).await?;
            answer(&mut lines, "qmp_capabilities").await?;
            let mut answers = Vec::new();
            for (command, arguments) in commands {
                let asked = json!({ "execute": command, "arguments": arguments });
                ask(&mut write, &asked).await?;
                answers.push(answer(&mut lines, command).await);
            }
            Ok(answers)
        })
        .await
        .map_err(|_| {
            HostError::failed(format!(
                "{} did not answer {named} within {} seconds",
                socket.display(),
                limit.as_secs_f32()
            ))
        })?
    }

    /// **Untested:** needs a live QEMU. Whether a transfer this node started is
    /// still running — the thing that stops a pass from issuing a second
    /// `migrate` on top of the first.
    /// What a running guest was started with, asked of its own process.
    async fn running_hypervisor(&self, instance: &str) -> Option<GuestHypervisor> {
        let version = self.qmp(instance, "query-version", json!({})).await.ok()?;
        let board = json!({ "path": "/machine", "property": "type" });
        let board = self.qmp(instance, "qom-get", board).await.ok()?;
        guest_hypervisor(&version, &board)
    }

    async fn migration_state(&self, instance: &str) -> Option<Value> {
        self.qmp(instance, "query-migrate", json!({})).await.ok()
    }

    /// The request with a machine type this QEMU has. For a start only: a guest
    /// that arrives already runs with one.
    async fn with_machine(&self, request: &VmRequest) -> VmRequest {
        let known = self.release.read().await.unwrap_or_default();
        let given = request.machine_type.as_deref();
        VmRequest {
            machine_type: to_start_with(given, &known),
            ..request.clone()
        }
    }

    async fn ensure_outgoing_tls(&self, instance: &str) -> Result<()> {
        let Some(dir) = &self.layout.migration_tls_dir else {
            return Err(HostError::failed(
                "network migration requires a configured X.509 certificate directory",
            ));
        };
        let objects = self
            .qmp(instance, "qom-list", json!({ "path": "/objects" }))
            .await?;
        if objects.as_array().is_some_and(|objects| {
            objects.iter().any(|object| {
                object.get("name").and_then(Value::as_str) == Some("migration-client")
            })
        }) {
            return Ok(());
        }
        // A guest can predate migration configuration. Add credentials to its
        // existing process rather than restarting it or falling back to plaintext.
        self.qmp(
            instance,
            "object-add",
            json!({
                "qom-type": "tls-creds-x509", "id": "migration-client",
                "endpoint": "client", "dir": dir, "verify-peer": true,
            }),
        )
        .await?;
        Ok(())
    }

    /// **Untested:** needs a live QEMU.
    async fn run_state(&self, instance: &str) -> Option<String> {
        let (_, socket) = self.live(instance).await;
        self.run_state_at(&socket).await
    }

    async fn run_state_at(&self, socket: &Path) -> Option<String> {
        let answer = self.qmp_at(socket, "query-status", json!({})).await.ok()?;
        self.silences.heard(socket);
        answer.get("status")?.as_str().map(str::to_string)
    }

    /// End the guest wherever it runs. What was noted of a VMM ends with it: the
    /// next one listens in the same place.
    async fn end(&self, instance: &str) -> Result<()> {
        let sockets = [self.monitor(instance), self.incoming_monitor(instance)];
        guest_units::end(self.layout.scope, &self.units(instance)).await?;
        for socket in &sockets {
            self.silences.heard(socket);
        }
        self.failures.forget(&self.units(instance));
        Ok(())
    }

    /// Before a guest is started: whether it still has to be. Reconciliation may
    /// ask for a start from a status observation that raced with QEMU or with
    /// another pass, so one that is here is left alone, with its sockets: once
    /// the pathname of a monitor is removed there is no way to reconnect, and
    /// every later migration stalls without moving a byte.
    ///
    /// A VMM without a guest is ended, and so is one whose monitor
    /// is missing or silent, because it can be neither managed nor migrated. The
    /// silent one may only be busy, and is given time.
    async fn make_way(&self, instance: &str) -> Result<bool> {
        let vmms = [
            (self.unit(instance), self.monitor(instance)),
            (
                self.incoming_unit(instance),
                self.incoming_monitor(instance),
            ),
        ];
        let mut idle = Vec::new();
        let mut silent = Vec::new();
        for (unit, monitor) in vmms {
            if guest_units::is_over(self.layout.scope, &unit).await? {
                self.silences.heard(&monitor);
                continue;
            }
            match self.run_state_at(&monitor).await.as_deref() {
                // The second has sent its guest away, and the guest did not arrive:
                // whoever asks for a start knows that. It would stand still for
                // ever. It is not resumed but started from its disk, because
                // nobody can say that nothing was written there meanwhile.
                Some("inmigrate" | "postmigrate") => {}
                Some(_) => return Ok(false),
                None => silent.push(monitor),
            }
            idle.push(unit);
        }
        self.silences.all_missed(&silent, self.layout.patience)?;
        guest_units::end(self.layout.scope, &idle).await?;
        for monitor in &silent {
            self.silences.heard(monitor);
        }
        Ok(true)
    }

    /// Wait until a VMM that was just started answers. An error with the reason
    /// when it failed; one that takes long is not over, and is asked again by the
    /// next pass.
    async fn come_up(&self, unit: &str, monitor: &Path, within: std::time::Duration) -> Result<()> {
        let up = async {
            while self.run_state_at(monitor).await.is_none()
                && !self.failures.is_over(self.layout.scope, unit).await?
            {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            Ok(())
        };
        tokio::time::timeout(within, up).await.unwrap_or(Ok(()))
    }

    /// What is listening here for that guest, if anything.
    ///
    /// **Untested:** needs QEMU and systemd. Two questions, both asked of the
    /// machine: is the VMM in the `inmigrate` run state — QEMU's own word for
    /// "waiting for a guest" — and what was it started with. A receiver whose
    /// process died answers neither, and so stops being ready.
    async fn observe_receiver(&self, instance: &str) -> Option<Receiver> {
        // Asked of the incoming VMM by name: during a same-machine transfer the
        // outgoing one is still answering on its own monitor, and it is not the
        // one in `inmigrate`.
        if self
            .run_state_at(&self.incoming_monitor(instance))
            .await
            .as_deref()
            != Some("inmigrate")
        {
            return None;
        }
        let incoming = hostfs::url_in(
            &hostfs::unit_command(self.layout.scope, &self.incoming_unit(instance)).await?,
        )?;
        let progress = self
            .qmp_at(&self.incoming_monitor(instance), "query-migrate", json!({}))
            .await
            .ok();
        Some(Receiver {
            url: incoming,
            // The destination's `query-migrate` carries the counters only once
            // pages start arriving, and often not at all; it reports what it
            // has and nothing when it has nothing.
            received_mib: progress.as_ref().map(transferred_mib).unwrap_or(0),
            phase: receiver_phase(progress.as_ref()),
            volumes: self.received(&self.incoming_monitor(instance)).await,
        })
    }

    /// The volumes this guest has open, as volume name to the node-name QEMU
    /// knows it by.
    ///
    /// From `query-block`, and specifically from `inserted.node-name`, which is
    /// exactly what `blockdev-add` was given. The neighbouring `qdev` is *not*
    /// it — a real answer, recorded from a live guest holding a disk:
    ///
    /// ```json
    /// { "device": "",
    ///   "qdev": "/machine/peripheral/projects_p1_volumes_data/virtio-backend",
    ///   "inserted": { "node-name": "projects_p1_volumes_data" } }
    /// ```
    /// Device IDs preserve the resource name; block node names must fit in
    /// QEMU's 31-byte limit. Older guests identify their volumes by node name.
    async fn open_volumes(&self, instance: &str) -> Vec<(String, String)> {
        let devices = self.block_devices(instance).await;
        volumes_in(&devices.unwrap_or_default())
    }

    /// `query-block`, or `None` where the guest does not answer.
    async fn block_devices(&self, instance: &str) -> Option<Vec<Value>> {
        match self.qmp(instance, "query-block", json!({})).await {
            Ok(Value::Array(devices)) => Some(devices),
            _ => None,
        }
    }

    /// How these volumes are plugged in, as this QEMU says. One it says nothing of
    /// is not in the answer.
    async fn device_options(
        &self,
        socket: &Path,
        devices: &[Value],
    ) -> BTreeMap<String, DeviceOptions> {
        let attached: Vec<_> = attached_in(devices).collect();
        let asked: Vec<(&str, Value)> = attached
            .iter()
            .flat_map(|(volume, _)| {
                let path = volume_device::path_of(volume);
                volume_device::settings_of_the_device().map(move |name| {
                    let arguments = json!({ "path": path, "property": name });
                    ("qom-get", arguments)
                })
            })
            .collect();
        if asked.is_empty() {
            return BTreeMap::new();
        }
        let limit = std::time::Duration::from_secs(5);
        let Ok(answers) = self.qmp_all(socket, &asked, limit).await else {
            return BTreeMap::new();
        };
        let mut all = BTreeMap::new();
        let settings = volume_device::settings_of_the_device().count();
        for ((volume, block), answers) in attached.into_iter().zip(answers.chunks(settings)) {
            let device = volume_device::settings_of_the_device().zip(answers);
            // A setting this QEMU does not have is none its device can differ in.
            let device = device.filter_map(|(name, answer)| {
                let said = volume_device::read_device(name, answer.as_ref().ok()?)?;
                Some((name.to_string(), said))
            });
            let options: DeviceOptions = device.chain(volume_device::read_storage(block)).collect();
            // Without its place it cannot be made again, whatever else is known.
            if options.contains_key("addr") {
                all.insert(volume, options);
            }
        }
        all
    }

    /// The volumes a receiver was started with. `None` when it does not say.
    async fn received(&self, socket: &Path) -> Option<BTreeMap<String, ReceivedVolume>> {
        let name = self.qmp_at(socket, "query-name", json!({})).await.ok()?;
        let wanted = started_for(&name)?;
        let devices = self.qmp_at(socket, "query-block", json!({})).await.ok()?;
        let devices = devices.as_array()?;
        let mut options = self.device_options(socket, devices).await;
        let mut received = BTreeMap::new();
        for (volume, block) in attached_in(devices) {
            let it = ReceivedVolume {
                attachment: wanted.get(&volume)?.clone(),
                at: place_of(block["inserted"]["file"].as_str()?)?,
                limits: limits_in(block)?.1,
                device_options: options.remove(&volume)?,
            };
            received.insert(volume, it);
        }
        (received.len() == wanted.len()).then_some(received)
    }

    async fn remove_volume_block_node(&self, instance: &str, volume: &str) -> Result<()> {
        let node = block_node_name(volume);
        // device_del only starts hot-unplug. The block node may still be in
        // use when that command replies, and releasing the attachment then
        // strands an RBD watcher that prevents the pool from deleting it.
        let mut last_error = String::new();
        for _ in 0..50 {
            let listing = self
                .qmp(instance, "query-named-block-nodes", json!({}))
                .await?;
            let present = named_block_node_exists(&listing, &node).ok_or_else(|| {
                HostError::failed("QEMU returned an invalid named block-node listing")
            })?;
            if !present {
                return Ok(());
            }
            match self
                .qmp(instance, "blockdev-del", json!({ "node-name": node }))
                .await
            {
                Ok(_) => continue, // Observe removal before reporting that the handle is gone.
                Err(e) => last_error = e.to_string(),
            }
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        }
        Err(HostError::failed(format!(
            "QEMU still holds the block node for {volume} after hot-unplug: {last_error}"
        )))
    }

    /// What every disk this guest holds has moved, added up.
    ///
    /// **Untested against a live QEMU;** the reply shape it reads is tested
    /// against bytes in [`disk_traffic_of`].
    async fn block_stats(&self, instance: &str) -> Option<crate::host::DiskTraffic> {
        let answer = self
            .qmp(instance, "query-blockstats", json!({}))
            .await
            .ok()?;
        Some(disk_traffic_of(&answer))
    }

    /// Whether a guest's directory is all this machine has of it: no VMM ever
    /// listened here, and systemd knows no unit of it. With shared storage that
    /// is every guest of every other machine, and they are not worth asking
    /// about one by one.
    fn is_elsewhere(&self, instance: &str, units: Option<&BTreeSet<String>>) -> bool {
        let unknown = |unit: String| units.is_some_and(|units| !units.contains(&unit));
        [MONITOR, INCOMING_MONITOR]
            .iter()
            .all(|name| !self.layout.socket(instance, name).exists())
            && unknown(self.unit(instance))
            && unknown(self.incoming_unit(instance))
    }

    /// The migration ports this machine is already using, read off the units
    /// using them.
    async fn ports_in_use(&self) -> Result<BTreeSet<u16>> {
        let mut taken = BTreeSet::new();
        for entry in hostfs::dir_names(&self.layout.run_dir).await? {
            let instance = unslug(&entry);
            let Some(command) =
                // The incoming unit is the one started with `-incoming <url>`, so
                // that is where a port in use is named.
                hostfs::unit_command(self.layout.scope, &self.incoming_unit(&instance)).await
            else {
                continue;
            };
            if let Some(port) = hostfs::url_in(&command)
                .as_deref()
                .and_then(hostfs::port_of)
            {
                taken.insert(port);
            }
        }
        Ok(taken)
    }
}

#[async_trait]
impl Vmm for QemuVmm {
    /// **Partly untested:** the directory and image scan need only a
    /// filesystem and are exercised below; the run state of a live guest is
    /// not.
    fn receives_with_volumes(&self) -> bool {
        true
    }

    fn leaves_ports_down(&self) -> bool {
        true
    }

    fn vmm_name(&self) -> &'static str {
        "qemu"
    }

    async fn observe(&self) -> Result<HostState> {
        let mut host = HostState::default();

        for digest in hostfs::dir_names(&self.layout.image_dir).await? {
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

        // The machine's disks, and what it runs of Ceph. Best-effort on both:
        // a node without `lsblk` or without `cephadm` is an ordinary node that
        // simply cannot be a Ceph host, and failing the whole observation over
        // it would take that node's guests down for a feature it does not use.
        match crate::devices::observe_devices().await {
            Ok(devices) => host.devices = devices,
            Err(e) => tracing::debug!("could not read this machine's disks: {e}"),
        }
        // `can_mask: true` on x86: QEMU has a CPU model system, which is what
        // lets a mixed fleet be baselined into one migration domain. Not on
        // aarch64, where QEMU has no models either — the capability belongs to
        // the pair, not to the VMM's name.
        // Silicon only. What this node *presents* is the agent's to apply,
        // because it is declared on the node object and this backend cannot
        // see it — see `Agent::present_baseline`.
        // Asked of this QEMU, not inferred from the architecture. A machine
        // whose QEMU has no `x86-64-vN` models cannot be baselined, and saying
        // it can is how an operator ends up with guests that will not start.
        host.cpu = Some(crate::hostcpu::observe(
            std::env::consts::ARCH == "x86_64" && presents_levels(&self.layout.binary).await,
            None,
        ));

        // The machine's hardware as sysfs has it. Which guest holds which
        // device is *not* known here and is deliberately left blank: a device
        // passed to a guest is bound to `vfio-pci` exactly like a free one, so
        // sysfs cannot tell them apart. The agent overlays that from the
        // instances it holds — see `agent::hardware`.
        host.pci_devices = crate::pcidev::observe(&Default::default());
        host.installed = crate::installed::observe();

        let ceph = self.cephadm.installed().await;
        if ceph.installed {
            host.ceph = Some(ceph);
        }

        let units = hostfs::known_units(self.layout.scope, &UNIT_PREFIXES).await;
        let mut here = hostfs::dir_names(&self.layout.run_dir).await?;
        here.retain(|entry| !self.is_elsewhere(&unslug(entry), units.as_ref()));
        let mut looks = hostfs::look_at(&self.layout, &here, Console::Appended).await;
        for entry in here {
            let instance = unslug(&entry);
            let look = looks.remove(&entry).unwrap_or_default();
            let started_at = hostfs::started_at(&self.layout.sockets(&instance)).or(look.made_at);
            if !self.live(&instance).await.1.exists() {
                // No monitor. Usually that means no VMM was ever asked for here
                // — a directory left from a guest that has gone — and skipping
                // is right.
                //
                // But it is also what a VMM that died *before* opening its
                // monitor looks like, and those two must not be confused. A
                // QEMU that exits at argument-parsing creates no socket, so the
                // guest simply vanished from this observation: the control plane
                // was told `Stopped`, the console was empty, and the reason
                // existed only in the unit's journal. Found live, from a CPU
                // baseline this platform advised.
                let pid = match hostfs::main_pid(self.layout.scope, &self.unit(&instance)).await {
                    Some(pid) => Some(pid),
                    None => {
                        hostfs::main_pid(self.layout.scope, &self.incoming_unit(&instance)).await
                    }
                };
                let failure = if pid.is_some() {
                    Some(
                        "the guest process is active but its QMP monitor socket is missing; it will be restarted automatically"
                            .to_string(),
                    )
                } else {
                    self.failures
                        .seen(self.layout.scope, &self.unit(&instance))
                        .await
                };
                if pid.is_some() {
                    host.unanswered.insert(instance.clone());
                }
                let mut devices = Vec::new();
                if !self.has_ended(&instance).await {
                    host.silent_on_disks.insert(instance.clone());
                    devices = noted(&mut host, &instance, self.passed_to(&instance).await);
                }
                if failure.is_none() && !devices.is_empty() {
                    host.also_held.insert(instance.clone(), devices.clone());
                }
                if let Some(why) = failure {
                    host.vms.insert(
                        instance,
                        VmObservation {
                            size: None,
                            // The hypervisor's own words, put where a person is
                            // already looking. It never reached the console log,
                            // because it never opened one.
                            console_tail: why,
                            console_bytes: 0,
                            state: InstanceState::Failed,
                            pid,
                            started_at,
                            devices,
                        },
                    );
                }
                continue;
            }
            let (console_tail, console_bytes) = (look.console_tail, look.console_bytes);
            let Some(state) = self.run_state(&instance).await else {
                // The socket is there and nobody answers: the VMM died and left
                // it, or it runs and is busy. A failure, not a stop — the two want
                // different things done about them.
                //
                // One that may be alive is nothing anybody may give a guest up
                // for, nor release a volume of.
                let (unit, _) = self.live(&instance).await;
                let why = self.failures.seen(self.layout.scope, &unit).await;
                let mut devices = Vec::new();
                if !self.has_ended(&instance).await {
                    host.unanswered.insert(instance.clone());
                    host.silent_on_disks.insert(instance.clone());
                    devices = noted(&mut host, &instance, self.passed_to(&instance).await);
                }
                host.vms.insert(
                    instance,
                    VmObservation {
                        // A dead VMM is running nothing, so there is no size
                        // to report — and a stale one would make a stopped
                        // guest look as though it disagreed with its spec.
                        size: None,
                        // Especially here. A VMM that died and left its socket
                        // behind is the case this whole capture exists for.
                        console_tail: with_reason(console_tail, why),
                        console_bytes,
                        state: InstanceState::Failed,
                        pid: hostfs::main_pid(self.layout.scope, &unit).await,
                        started_at,
                        // A dead VMM holds nothing: whatever it had is back
                        // with the host. One that only does not answer has it
                        // still.
                        devices,
                    },
                );
                continue;
            };
            if state == "inmigrate" {
                // Waiting for a guest, not holding one. Reporting a VM here
                // would tell the control plane the instance has arrived while
                // the source still has it.
                match self.observe_receiver(&instance).await {
                    Some(receiver) => {
                        host.receivers.insert(instance, receiver);
                    }
                    // It answered a moment ago and does not now. That is no
                    // guest, and no sign that there is none.
                    None => {
                        host.unanswered.insert(instance);
                    }
                }
                continue;
            }
            if let Some(migration) = self.migration_state(&instance).await {
                if migration
                    .get("status")
                    .and_then(Value::as_str)
                    .is_some_and(still_going)
                {
                    host.sending.insert(instance.clone());
                }
                if let Some(why) = migration_failure(&migration) {
                    host.migration_failures.insert(instance.clone(), why);
                }
            }
            // Which volumes this guest has open, asked of the VMM itself.
            //
            // Nothing filled this in before, on either real backend, and the
            // consequence was invisible until an attach worked: `attached` is
            // computed from this map, so it was always false, so every pass
            // asked the VMM to plug the disk in again — and QEMU answered
            // `Duplicate nodes with node-name='…'` for ever while the guest sat
            // there with the disk perfectly well attached. The fake filled it in,
            // which is why the tests were happy.
            let devices = self.block_devices(&instance).await;
            if devices.is_none() {
                host.silent_on_disks.insert(instance.clone());
            }
            let devices = devices.unwrap_or_default();
            host.volumes.extend(volumes_in(&devices));
            let monitor = self.live(&instance).await.1;
            let options = self.device_options(&monitor, &devices).await;
            host.device_options.extend(options);
            host.limits.extend(devices.iter().filter_map(limits_in));
            let own = self.layout.dir(&instance);
            let open: Vec<OpenDisk> = devices.iter().filter_map(|d| open_disk(d, &own)).collect();
            if !open.is_empty() {
                host.open_disks.insert(instance.clone(), open);
            }

            let (unit, _) = self.live(&instance).await;
            // Read back off the running VMM's own command line, the same way a
            // receiver's URL is. The agent therefore remembers nothing: a
            // restarted agent recovers which guest holds which device from the
            // machine, which is the rule this whole crate is built on.
            let started_with = hostfs::unit_command(self.layout.scope, &unit).await;
            let passed = started_with.as_deref().map(passed_devices);
            let devices = noted(&mut host, &instance, passed);
            let command = if unit == self.incoming_unit(&instance) {
                host.arrived.insert(instance.clone());
                hostfs::unit_command(self.layout.scope, &self.unit(&instance)).await
            } else {
                started_with
            };
            // Unreported when its storage does not answer.
            let size = look
                .disk_gib
                .and_then(|gib| running_size(&command.unwrap_or_default(), gib));
            host.vms.insert(
                instance.clone(),
                VmObservation {
                    size,
                    console_tail,
                    console_bytes,
                    state: state_of(&state),
                    pid: hostfs::main_pid(self.layout.scope, &self.unit(&instance)).await,
                    started_at,
                    devices,
                },
            );
        }

        // The guests systemd is running that the run directory said nothing
        // about. A delete that took the directory while this agent was down
        // leaves the VMM running with no bookkeeping around it — invisible to
        // the loop above, so the control plane was told this machine runs
        // nothing while a two-day-old QEMU held a tap on it. Both unit
        // prefixes: a guest that arrived by migration lives in `velstra-in-`
        // for the rest of its life here.
        for prefix in UNIT_PREFIXES {
            for unit in hostfs::vm_units(self.layout.scope, prefix).await {
                let Some(slugged) = unit.strip_prefix(prefix) else {
                    continue;
                };
                let instance = hostfs::from_unit_slug(slugged);
                if host.vms.contains_key(&instance)
                    || host.receivers.contains_key(&instance)
                    || host.unanswered.contains(&instance)
                {
                    continue;
                }
                // Nobody has asked it anything.
                host.unanswered.insert(instance.clone());
                host.silent_on_disks.insert(instance.clone());
                let devices = noted(&mut host, &instance, self.passed_to(&instance).await);
                host.vms.insert(
                    instance.clone(),
                    VmObservation {
                        size: None,
                        console_tail: String::new(),
                        console_bytes: 0,
                        state: InstanceState::Running,
                        pid: hostfs::main_pid(self.layout.scope, &unit).await,
                        started_at: None,
                        devices,
                    },
                );
            }
        }
        self.note_the_rest(units, &mut host).await;

        host.hypervisor = self.release.read().await;
        for (instance, vm) in &host.vms {
            if vm.state == InstanceState::Running
                && let Some(process) = self.running_hypervisor(instance).await
            {
                host.hypervisors.insert(instance.clone(), process);
            }
        }
        Ok(host)
    }

    async fn pull_image(&self, image: &str, digest: &str, source: ImageSource<'_>) -> Result<()> {
        image_fetch::fetch_image(&self.layout, image, digest, source).await
    }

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

    async fn disk_traffic(&self, instance: &str) -> Option<crate::host::DiskTraffic> {
        self.block_stats(instance).await
    }

    /// Covered by `tests/qemu_boots_a_guest.rs`, which starts a real guest and
    /// reads its console: "running" is what a VMM reports for a machine that
    /// loaded nothing, so the console is the only proof that it booted.
    fn disk_path(&self, instance: &str) -> Option<std::path::PathBuf> {
        Some(self.layout().disk(instance))
    }

    async fn start(&self, request: &VmRequest) -> Result<()> {
        let dir = self.layout.dir(&request.instance);
        hostfs::make_guest_dir(&dir).await?;
        self.write_cloud_init_seed(request).await?;

        if !self.make_way(&request.instance).await? {
            return Ok(());
        }
        let unit = self.unit(&request.instance);
        self.failures.may_start(self.layout.scope, &unit).await?;
        // The one it arrived in, if it did and failed there.
        hostfs::forget_failure(self.layout.scope, &self.incoming_unit(&request.instance)).await;
        // A socket left by a dead VMM would stop the new one binding, and one
        // left by an arrival would be asked in its place.
        self.layout.forget_sockets(&request.instance);
        self.layout.make_sockets_dir(&request.instance)?;
        let monitor = self.layout.socket(&request.instance, MONITOR);
        if let Some(place) = &request.boot_disk {
            self.layout.ceph.probe(place, &self.layout.binary).await?;
        }
        old_errors::hear(&self.layout.root_of(request)).await?;
        hostfs::systemd_run(
            &self.layout,
            &unit,
            &dir,
            &self.layout.binary,
            &qemu_args(
                &self.layout,
                &self.with_machine(request).await,
                &monitor,
                None,
            )?,
        )
        .await?;
        self.come_up(&unit, &monitor, guest_units::FAILS_WITHIN)
            .await
    }

    /// **Untested:** ACPI power button, the graceful stop. A guest that ignores
    /// it stays running and the object says so, rather than this node
    /// escalating to a kill on its own.
    async fn stop(&self, instance: &str) -> Result<()> {
        self.qmp(instance, "system_powerdown", json!({}))
            .await
            .map(|_| ())
    }

    /// The teardown half of `tests/qemu_boots_a_guest.rs`: the guest is deleted and
    /// the machine is asked again, so "gone" is observed rather than assumed.
    async fn kill(&self, instance: &str) -> Result<()> {
        // `quit` ends the VMM process where `system_powerdown` only asks the
        // guest to. The unit goes with it; the disk and the directory stay,
        // because this is a stop and not a delete.
        let _ = self.qmp(instance, "quit", json!({})).await;
        self.end(instance).await?;
        // And the sockets go, because a socket file outlives the process
        // listening on it and `observe` reads its presence as "a VMM was asked
        // for here".
        //
        // Without this a kill was not terminal. The orphan sweep in the agent
        // kills a guest whose instance has gone from the cell, observed it
        // again on the next pass through the same stale `qmp.sock`, and killed
        // it again — on a live node that ran for twelve days and 1055 warnings
        // an hour, about a guest whose VMM had been dead since August. Nothing
        // here is data: a monitor socket is recreated when a VMM starts, so
        // removing it costs a stopped guest nothing and is what makes stopping
        // one mean something.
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

    async fn arrival(&self, instance: &str, poll: std::time::Duration) {
        loop {
            let monitor = self.incoming_monitor(instance);
            if monitor.exists() && self.run_state_at(&monitor).await.as_deref() == Some("running") {
                return;
            }
            tokio::time::sleep(poll).await;
        }
    }

    async fn delete(&self, instance: &str) -> Result<()> {
        if self.live(instance).await.1.exists() {
            let _ = self.qmp(instance, "quit", json!({})).await;
        }
        // Both, because a guest that arrived by migration runs in the incoming
        // one. And before the disk goes: nothing may have it open by then.
        self.end(instance).await?;
        self.layout.forget_sockets(instance);
        hostfs::delete_guest_dir(&self.layout.dir(instance)).await
    }

    /// **Untested:** hot-plugs a volume into a running guest.
    async fn open_volume(
        &self,
        instance: &str,
        volume: &str,
        at: &str,
        read_only: bool,
        limits: Limits,
    ) -> Result<String> {
        let options = volume_device::when_attached(read_only);
        self.layout.ceph.probe(at, &self.layout.binary).await?;
        old_errors::hear(at).await?;
        // The guest may have it since the machine was last looked at: it boots from it.
        let devices = self.block_devices(instance).await.unwrap_or_default();
        if disk_of(&devices, volume).is_some() {
            self.limit_volume(instance, volume, limits).await?;
            return Ok(volume_device::device_id(volume));
        }
        // Left open by a try that ended halfway.
        self.remove_volume_block_node(instance, volume).await?;
        self.qmp(
            instance,
            "blockdev-add",
            volume_device::storage(&self.layout.ceph, volume, at, &options)?,
        )
        .await?;
        let device = volume_device::device(volume, &options)?;
        if let Err(e) = self.qmp(instance, "device_add", device).await {
            // Without its device the volume is open for nothing, and the next try
            // would find its name taken.
            if let Err(left) = self.remove_volume_block_node(instance, volume).await {
                tracing::warn!(%left, %volume, "a volume that was not attached is still open");
            }
            return Err(e);
        }
        // The ceiling, if there is one. The same call as for a disk that is
        // open already, so a changed ceiling has one path to take rather than
        // two.
        if !limits.is_unlimited() {
            self.limit_volume(instance, volume, limits).await?;
        }
        // The name the guest's kernel gives it depends on the guest; what this
        // node can honestly report is the device it plugged in. The same string
        // comes back from `query-block`, which is what makes the next pass see
        // the disk as attached rather than plug it in again.
        Ok(volume_device::device_id(volume))
    }

    async fn limit_volume(&self, instance: &str, volume: &str, limits: Limits) -> Result<()> {
        let devices = self.block_devices(instance).await.unwrap_or_default();
        let disk = disk_of(&devices, volume).ok_or_else(|| {
            HostError::failed(format!("QEMU names no disk of {instance} for {volume}"))
        })?;
        self.qmp(
            instance,
            "block_set_io_throttle",
            throttle_args(disk, limits),
        )
        .await?;
        Ok(())
    }

    /// Unplug the device and wait until the block node releases its image.
    async fn close_volume(&self, instance: &str, volume: &str) -> Result<()> {
        let id = volume_device::device_id(volume);
        if self
            .open_volumes(instance)
            .await
            .iter()
            .any(|(name, _)| name == volume)
        {
            self.qmp(instance, "device_del", json!({ "id": id }))
                .await?;
        }
        self.remove_volume_block_node(instance, volume).await
    }

    async fn cleanup_detached_volume(&self, instance: &str, volume: &str) -> Result<()> {
        self.remove_volume_block_node(instance, volume).await
    }

    async fn capacity(&self) -> Result<Capacity> {
        Ok(hostfs::capacity(&self.layout))
    }

    /// **Untested:** requires `qemu-system-*` and `systemd-run`.
    ///
    /// One process and no second one: QEMU's receiver is the guest's own VMM,
    /// started with `-incoming` and sitting in `inmigrate` until the transfer
    /// lands.
    async fn prepare_receiver(
        &self,
        request: &VmRequest,
        volumes: &[Arriving],
        _mode: MigrationMode,
    ) -> Result<String> {
        if self.layout.migration_address.is_some() {
            hostfs::migration_tls_dir(&self.layout)?;
        }
        if let Some(receiver) = self.observe_receiver(&request.instance).await {
            return Ok(receiver.url);
        }
        let unit = self.incoming_unit(&request.instance);
        self.failures.may_start(self.layout.scope, &unit).await?;
        if hostfs::unit_is_active(self.layout.scope, &unit).await {
            return Err(HostError::failed(format!(
                "the receiver for {} is active but its monitor is not answering",
                request.instance
            )));
        }
        let dir = self.layout.dir(&request.instance);
        hostfs::make_guest_dir(&dir).await?;
        self.layout.make_sockets_dir(&request.instance)?;
        self.write_cloud_init_seed(request).await?;
        // A guest booting from a volume keeps its root disk in a pool, not on
        // this filesystem, and the receiver opens it by the same place the
        // sender did — which is the arrangement that makes the move possible
        // without both machines sharing a filesystem.
        if request.boot_disk.is_none() && self.root_disk_gib(&request.instance).await?.is_none() {
            // The guest resumes into its own root disk by the path its command
            // line names, and QEMU opens that disk at start — before anything
            // arrives. A receiver without one fails immediately.
            return Err(HostError::failed(format!(
                "{} has no root disk on this node",
                request.instance
            )));
        }

        let incoming = match &self.layout.migration_address {
            // The address peers are told, and no other. A receiver accepts a
            // whole guest, so it belongs on the network chosen for that and
            // not on every one this machine is attached to.
            Some(address) => {
                hostfs::receiver_url(
                    address,
                    hostfs::free_port(&self.layout, &self.ports_in_use().await?)?,
                )
                .await?
            }
            None => {
                let socket = self.migrate_socket(&request.instance);
                let _ = std::fs::remove_file(&socket);
                format!("unix:{}", socket.display())
            }
        };
        // Its own name and monitor — see `incoming_unit` for why it cannot be the
        // guest's.
        let monitor = self.layout.socket(&request.instance, INCOMING_MONITOR);
        let _ = std::fs::remove_file(&monitor);
        if let Some(place) = &request.boot_disk {
            self.layout.ceph.probe(place, &self.layout.binary).await?;
        }
        old_errors::hear(&self.layout.root_of(request)).await?;
        for volume in volumes {
            self.layout
                .ceph
                .probe(&volume.at, &self.layout.binary)
                .await?;
            old_errors::hear(&volume.at).await?;
        }
        let mut args = qemu_args(&self.layout, request, &monitor, Some(&incoming))?;
        args.extend(receiver_args(&self.layout, volumes)?);
        hostfs::systemd_run(&self.layout, &unit, &dir, &self.layout.binary, &args).await?;
        if let Err(why) = self.come_up(&unit, &monitor, RECEIVER_TIMEOUT).await {
            // The reason is known, and nobody comes back for this unit when the
            // migration is given up.
            hostfs::forget_failure(self.layout.scope, &unit).await;
            // One that is left reads as a guest that arrived and died.
            let _ = std::fs::remove_file(&monitor);
            return Err(why);
        }
        Ok(incoming)
    }

    async fn limit_received(&self, instance: &str, volume: &str, limits: Limits) -> Result<()> {
        let monitor = self.incoming_monitor(instance);
        let devices = self.qmp_at(&monitor, "query-block", json!({})).await?;
        let devices = devices.as_array().map_or(&[][..], Vec::as_slice);
        let disk = disk_of(devices, volume).ok_or_else(|| {
            HostError::failed(format!(
                "the receiver of {instance} names no disk for {volume}"
            ))
        })?;
        let throttle = throttle_args(disk, limits);
        self.qmp_at(&monitor, "block_set_io_throttle", throttle)
            .await
            .map(|_| ())
    }

    /// **Untested:** needs systemd.
    async fn tear_down_receiver(&self, instance: &str) -> Result<()> {
        // Only a VMM that is still waiting may be stopped. Once the guest has
        // arrived this same unit *is* the guest, and stopping it would be the
        // migration killing what it just moved.
        // Asked of the incoming VMM by name: on one machine the outgoing one is
        // still answering, and it is not the one that may be stopped.
        let unit = self.incoming_unit(instance);
        if !guest_units::is_over(self.layout.scope, &unit).await? {
            let monitor = self.incoming_monitor(instance);
            match self.run_state_at(&monitor).await.as_deref() {
                Some("inmigrate") => {
                    let progress = self.qmp_at(&monitor, "query-migrate", json!({})).await.ok();
                    if receiver_phase(progress.as_ref()) == ReceiverPhase::Receiving {
                        return Err(HostError::failed(format!(
                            "{instance} is on its way in; its receiver is not ended now"
                        )));
                    }
                }
                Some(_) => return Ok(()),
                None => {
                    return Err(HostError::NoAnswer(format!(
                        "the receiver of {instance} does not say whether a guest is in it, so it \
                         is not ended"
                    )));
                }
            }
            hostfs::stop_unit(self.layout.scope, &unit).await;
            if !guest_units::is_over(self.layout.scope, &unit).await? {
                return Err(HostError::failed(format!("{unit} did not stop")));
            }
            self.failures.forget(&[unit]);
            let _ = std::fs::remove_file(&monitor);
        }
        self.forget_receiver_sockets(instance);
        Ok(())
    }

    /// **Untested:** needs a live QEMU.
    ///
    /// Parameters first, then the transfer. `migrate` over QMP returns as soon
    /// as the copy is under way — the same thing `-d` means on the human
    /// monitor — so this returns then too, and `observe` answers what happened.
    async fn send(&self, transfer: &Transfer) -> Result<()> {
        let tls_creds = outgoing_tls_credentials(&self.layout, &transfer.url)?;
        if !tls_creds.is_empty() {
            self.ensure_outgoing_tls(&transfer.instance).await?;
        }
        self.qmp(
            &transfer.instance,
            "migrate-set-parameters",
            json!({ "tls-creds": tls_creds }),
        )
        .await?;
        for (parameter, value) in migrate_parameters(transfer)? {
            self.qmp(
                &transfer.instance,
                "migrate-set-parameters",
                json!({ parameter: value }),
            )
            .await?;
        }
        if transfer.connections > 1 {
            self.qmp(
                &transfer.instance,
                "migrate-set-capabilities",
                json!({ "capabilities": [{ "capability": "multifd", "state": true }] }),
            )
            .await?;
        }
        if transfer.mode == MigrationMode::PostCopy {
            self.qmp(
                &transfer.instance,
                "migrate-set-capabilities",
                json!({ "capabilities": [{ "capability": "postcopy-ram", "state": true }] }),
            )
            .await?;
        }
        self.qmp(
            &transfer.instance,
            "migrate",
            json!({ "uri": transfer.url }),
        )
        .await?;
        if let Some(answer) = self.migration_state(&transfer.instance).await
            && let Some(why) = migration_failure(&answer)
        {
            return Err(HostError::failed(why));
        }
        if transfer.mode == MigrationMode::PostCopy {
            // Post-copy resumes the destination first and faults pages in, so
            // from here on a failure loses the guest. That is why it is never a
            // default and why the model makes it a stated mode.
            self.qmp(&transfer.instance, "migrate-start-postcopy", json!({}))
                .await?;
        }
        Ok(())
    }

    /// **Untested:** needs a live QEMU. Under pre-copy the guest never stopped
    /// running here, so cancelling costs the memory that was copied and nothing
    /// else.
    ///
    /// That is asked first and not assumed. QEMU also accepts a cancel in the
    /// last phase, with the guest stopped and everything sent, and resumes it.
    /// What remains is the time between this question and the command.
    async fn cancel_send(&self, instance: &str) -> Result<()> {
        let status = self.qmp(instance, "query-status", json!({})).await?;
        let status = status.get("status").and_then(Value::as_str);
        if matches!(status, Some("finish-migrate" | "postmigrate")) {
            tracing::info!(%instance, ?status,
                "not cancelling: the guest is stopped here and may already run on the destination");
            return Ok(());
        }
        self.qmp(instance, "migrate_cancel", json!({}))
            .await
            .map(|_| ())
    }
}

/// Write one QMP command.
async fn ask(write: &mut tokio::net::unix::OwnedWriteHalf, request: &Value) -> std::io::Result<()> {
    write.write_all(request.to_string().as_bytes()).await?;
    write.write_all(b"\n").await?;
    write.flush().await
}

/// Read until the monitor says something that is an answer.
///
/// Events arrive whenever QEMU feels like it, including between a command and
/// its reply, so this reads past them rather than mistaking the first line for
/// the answer.
async fn answer(
    lines: &mut tokio::io::Lines<BufReader<tokio::net::unix::OwnedReadHalf>>,
    command: &str,
) -> Result<Value> {
    while let Some(line) = lines.next_line().await? {
        if let Some(answer) = qmp_reply(&line)? {
            return Ok(answer);
        }
    }
    Err(HostError::failed(format!(
        "the monitor closed before answering {command}"
    )))
}

/// The command line for a guest, with or without an incoming transfer.
///
/// Pure, so what a guest is started with can be argued about without QEMU. The
/// receiving command line is the same one plus `-incoming`, which is what makes
/// a migrated guest come back as the machine it was: a destination that boots a
/// different shape of machine is a guest that resumes into missing devices.
/// The value for `-cpu`.
///
/// No baseline declared: `host`, the machine the guest was actually placed on.
/// A baseline: the model, with `enforce` appended so QEMU refuses to start
/// rather than quietly presenting the guest something smaller than promised.
///
/// `enforce` is what makes a baseline a promise instead of a hope. Without it
/// a node that cannot provide the model starts the guest anyway with whatever
/// subset it has, the platform reports the baseline as met, and the first
/// symptom is a guest faulting on the destination of a migration the platform
/// had every reason to believe was safe.
/// The size a QEMU command line describes.
///
/// Parsed back out for the same reason the devices are: the agent remembers
/// nothing, so what a running guest *is* has to be recoverable from the
/// machine. `-smp 4 -m 8192`, in the form `qemu_args` writes them.
///
/// The disk is not on the command line as a size — it is a file — so it is
/// read from the file instead, by the caller.
fn running_size(
    command: &str,
    disk_gib: u64,
) -> Option<velstra_cloud_model::resources::RunningSize> {
    let words: Vec<&str> = command.split_whitespace().collect();
    let after = |flag: &str| -> Option<&str> {
        words
            .iter()
            .position(|w| *w == flag)
            .and_then(|at| words.get(at + 1))
            .copied()
    };
    Some(velstra_cloud_model::resources::RunningSize {
        vcpus: after("-smp")?.split(',').next()?.parse().ok()?,
        memory_mib: after("-m")?.parse().ok()?,
        root_disk_gib: disk_gib,
    })
}

/// What this guest holds, or a note that nobody can say.
fn noted(host: &mut HostState, instance: &str, passed: Option<Vec<String>>) -> Vec<String> {
    passed.unwrap_or_else(|| {
        host.silent_on_devices.insert(instance.to_string());
        Vec::new()
    })
}

/// The PCI addresses on a QEMU command line.
///
/// Parsed back out rather than remembered, so a restarted agent recovers what
/// each guest holds from the machine. The form is the one `qemu_args` writes:
/// `-device vfio-pci,host=0000:41:00.0`.
fn passed_devices(command: &str) -> Vec<String> {
    command
        .split_whitespace()
        .filter_map(|word| word.strip_prefix("vfio-pci,host="))
        .map(|rest| rest.split(',').next().unwrap_or(rest).to_string())
        .collect()
}

fn cpu_arg(request: &VmRequest) -> String {
    match request.cpu_baseline {
        None => "host".to_string(),
        // `CpuLevel` prints as `x86-64-v3`, which is QEMU's name for that model
        // **where QEMU has it**. Not every build does — see `presents_levels`,
        // and the outage that taught us.
        Some(level) => format!("{level},enforce"),
    }
}

/// Whether this QEMU knows the `x86-64-vN` models a baseline is expressed in.
///
/// Asked of the binary, once, rather than assumed from the architecture. It was
/// assumed, and on Debian 13's QEMU 10 the assumption is false: it has sixty
/// versioned models and not one `x86-64-vN` among them.
///
/// What that cost, on two real machines: the console advised a baseline — "one
/// migration domain, horst loses ibrs_enhanced" — the API accepted it, the agent
/// reported presenting it, and every guest started afterwards died instantly
/// with
///
/// ```text
/// qemu-system-x86_64: unable to find CPU model 'x86-64-v1'
/// ```
///
/// An operator following the platform's own advice ended with machines that
/// would not start. A capability nobody checked is a capability the platform
/// claims on somebody else's behalf.
///
/// Missing `qemu-system-*` answers `false`, which is the closed direction: a
/// node that cannot be asked cannot be shown able.
async fn presents_levels(binary: &str) -> bool {
    let Ok(out) = tokio::process::Command::new(binary)
        .args(["-cpu", "help"])
        .output()
        .await
    else {
        return false;
    };
    levels_listed(&String::from_utf8_lossy(&out.stdout))
}

/// The reading half of [`presents_levels`], separated so it can be tested
/// against what QEMU really prints.
///
/// Every level, not merely one: a fleet baselined to a level half of it cannot
/// present is the same outage with extra steps.
fn levels_listed(listing: &str) -> bool {
    use velstra_cloud_model::cpu::CpuLevel;
    [CpuLevel::V1, CpuLevel::V2, CpuLevel::V3, CpuLevel::V4]
        .iter()
        .all(|l| listing.contains(&l.to_string()))
}

fn named_block_node_exists(listing: &Value, node: &str) -> Option<bool> {
    Some(
        listing
            .as_array()?
            .iter()
            .any(|block| block.get("node-name").and_then(Value::as_str) == Some(node)),
    )
}

fn volumes_in(devices: &[Value]) -> Vec<(String, String)> {
    devices.iter().filter_map(volume_from_block).collect()
}

/// What QEMU calls the disk this volume is, which is the name it takes limits
/// for. That is the part of a device that has the disk, and not the device:
/// "does not have a block device backend".
fn disk_of<'a>(devices: &'a [Value], volume: &str) -> Option<&'a str> {
    let is_it = |block: &&Value| volume_from_block(block).is_some_and(|(name, _)| name == volume);
    devices.iter().find(is_it)?["qdev"].as_str()
}

/// What a volume may take, out of `query-block`.
///
/// Rounded up where it is no whole number of mebibytes: this agent did not set it
/// then, and a limit that is not the wanted one must not look like it.
fn limits_in(block: &Value) -> Option<(String, Limits)> {
    let (volume, _) = volume_from_block(block)?;
    let said = |key: &str| block["inserted"][key].as_u64();
    let whole = |n: u64| u32::try_from(n).unwrap_or(u32::MAX);
    let limits = Limits {
        iops: whole(said("iops")?),
        read_mibps: whole(said("bps_rd")?.div_ceil(MIB)),
        write_mibps: whole(said("bps_wr")?.div_ceil(MIB)),
    };
    Some((volume, limits))
}

/// A disk a guest has open beside those in its `own` directory, and where QEMU
/// reads it. A volume the guest boots from has no name in the answer, one that was
/// attached has. Nothing for a disk whose place cannot be made out.
fn open_disk(block: &Value, own: &Path) -> Option<OpenDisk> {
    let place = place_of(block["inserted"]["file"].as_str()?)?;
    let volume = volume_from_block(block).map(|(volume, _)| volume);
    if volume.is_none() && Path::new(&place).starts_with(own) {
        return None;
    }
    Some(OpenDisk { volume, place })
}

/// A file name as QEMU gives it, spelled as an attachment spells a place.
///
/// A plain path where the options come to no more than that. Otherwise the
/// options, as `json:{…}`, one layer in another down to the storage itself.
fn place_of(filename: &str) -> Option<String> {
    let Some(options) = filename.strip_prefix("json:") else {
        return Some(filename.to_string());
    };
    let mut layer: Value = serde_json::from_str(options).ok()?;
    while layer["file"].is_object() {
        layer = layer["file"].take();
    }
    if layer["driver"] == "rbd" {
        let (pool, image) = (layer["pool"].as_str()?, layer["image"].as_str()?);
        return Some(format!("{}{pool}/{image}", crate::ceph_access::PREFIX));
    }
    layer["filename"].as_str().map(str::to_string)
}

fn volume_from_block(block: &serde_json::Value) -> Option<(String, String)> {
    let device = block.get("device").and_then(|v| v.as_str()).into_iter();
    let qdev = block
        .get("qdev")
        .and_then(|v| v.as_str())
        .into_iter()
        .flat_map(|path| path.split('/'));
    let node = block
        .get("inserted")
        .and_then(|i| i.get("node-name"))
        .and_then(|v| v.as_str())
        .into_iter();
    device
        .chain(qdev)
        .chain(node)
        .find_map(|id| crate::hostfs::from_qmp_id(id).map(|volume| (volume, id.to_string())))
}

/// The `-drive` the guest boots from.
///
/// Two shapes, and the difference is where the disk lives rather than what the
/// guest sees. A guest with no boot volume boots the file this agent keeps for
/// it — raw, because that is what the agent writes — and that file being on
/// this machine's filesystem is the reason such a guest cannot move.
///
/// A guest that boots from a volume boots the place the pool put it: a path for
/// a directory or LVM pool, an `rbd:` image for Ceph. The kind of storage says
/// the format; see [`disk_image::volume_format`].
fn boot_drive(request: &VmRequest, layout: &Layout) -> Result<OsString> {
    let drive = Options::qemu("");
    let Some(place) = request.boot_disk.as_deref() else {
        return drive
            .path("file", &layout.disk(&request.instance))
            .set("format", "raw")
            .set("if", "virtio")
            .done();
    };
    let drive = match crate::ceph_access::split(place) {
        Some(rbd) => drive.list(layout.ceph.drive_options(&rbd)),
        None => drive.path("file", Path::new(place)),
    };
    let format = disk_image::name(disk_image::volume_format(place));
    let drive = drive.set("format", format).set("if", "virtio");
    let Some(volume) = request.boot_volume.as_deref() else {
        return drive.done();
    };
    let (id, node) = (volume_device::device_id(volume), block_node_name(volume));
    // One string cannot be both; the node name identifies it too.
    let drive = if id == node {
        drive
    } else {
        drive.set("id", id)
    };
    drive.set("node-name", node).done()
}

/// Without a machine type it is this QEMU's own newest, which the guest then
/// reports like any other.
fn machine_arg(request: &VmRequest) -> Result<String> {
    match request.machine_type.as_deref() {
        Some(machine_type) if board_version(machine_type).is_none() => Err(HostError::failed(
            format!("{machine_type} is not a machine type guests are started with"),
        )),
        Some(machine_type) => Ok(format!("{machine_type},accel=kvm")),
        None => Ok("accel=kvm".to_string()),
    }
}

/// Out of the answers to `query-version` and to `qom-get` of the board's type,
/// which is the machine type with `-machine` behind it.
fn guest_hypervisor(version: &Value, board: &Value) -> Option<GuestHypervisor> {
    let number = |key: &str| version.get("qemu")?.get(key)?.as_u64();
    let (major, minor, micro) = (number("major")?, number("minor")?, number("micro")?);
    let machine_type = board.as_str()?.strip_suffix("-machine")?;
    Some(GuestHypervisor {
        version: format!("{major}.{minor}.{micro}"),
        machine_type: machine_type.to_string(),
    })
}

fn qemu_args(
    layout: &Layout,
    request: &VmRequest,
    monitor: &Path,
    incoming: Option<&str>,
) -> Result<Vec<OsString>> {
    let mut args: Vec<OsString> = vec![
        "-machine".into(),
        machine_arg(request)?.into(),
        // Never omitted. QEMU's x86_64 default is `qemu64`, an Opteron-G1-era
        // model without SSSE3, SSE4.1, SSE4.2 or POPCNT — below x86-64-v2,
        // which RHEL 9, CentOS Stream 9 and a growing list of distributions
        // require in order to boot at all. Leaving `-cpu` off does not mean
        // "whatever the host has"; it means a 2006 processor.
        "-cpu".into(),
        cpu_arg(request).into(),
        "-nodefaults".into(),
        "-display".into(),
        "none".into(),
        // A display adapter, even though nobody is looking at it.
        //
        // `-nodefaults` takes away every device QEMU would have added, which is
        // the right starting point — and then this one has to come back. A
        // stock cloud image's kernel command line is `console=tty0
        // console=ttyS0`: it initialises the *first* console before it can
        // write to the second, and on a machine with no display adapter it dies
        // there. What that looks like from outside is a guest that resets about
        // once a second, for ever, having printed GRUB's "Booting …" and not
        // one character of kernel output. Seven hundred and seventy-nine times,
        // in the run that found this.
        //
        // `VGA` specifically, not `virtio-gpu-pci`: the legacy console is what
        // is missing, and a virtio adapter is not one — measured, and it does
        // not boot either.
        //
        // `-display none` stays: this gives the guest an adapter, not the host
        // a window.
        "-device".into(),
        "VGA".into(),
        // Give systemd and guest agents a real local AF_VSOCK identity. Stock
        // Debian queries it during early boot; without a vsock device it logs
        // `Failed to query local AF_VSOCK CID` even though the kernel keeps
        // booting. The CID is stable across restart and migration because it is
        // derived from the resource name, and never uses the reserved 0..=2.
        "-device".into(),
        format!("vhost-vsock-pci,guest-cid={}", vsock_cid(&request.instance)).into(),
        // Where the guest's cloud-init is told to look.
        //
        // This platform serves NoCloud (`/meta-data`, `/user-data`) and EC2
        // IMDS on 169.254.169.254 — and a stock cloud image asks for neither,
        // because cloud-init does not probe. Its `ds-identify` looks the machine
        // over first, and a plain QEMU machine matches no datasource it knows,
        // so it **disables cloud-init entirely** and says nothing about it on
        // the console.
        //
        // The consequence is a guest that boots perfectly and is configured by
        // nobody: no user, no SSH key, no network, and `ssh.service` failing for
        // want of host keys cloud-init would have generated. Every guest this
        // platform ever started from a public image was that guest.
        //
        // `ds=nocloud-net;s=<url>` in the SMBIOS system serial is the fallback
        // for old requests which carry no local seed. New requests attach a
        // cidata drive below so that first-boot network config is available
        // before the guest has network access. The explicit hint is preferred
        // over the
        // alternative — claiming to be Amazon EC2 or OpenStack in DMI so that
        // ds-identify guesses right — because this platform is neither, and a
        // guest that believes it is on EC2 makes decisions on that basis.
        //
        // The trailing slash is load-bearing: cloud-init appends `meta-data` and
        // `user-data` to it.
        "-smp".into(),
        request.vcpus.to_string().into(),
        "-m".into(),
        request.memory_mib.to_string().into(),
        "-drive".into(),
        boot_drive(request, layout)?,
        "-qmp".into(),
        Options::qemu_socket(monitor)
            .set("server", "on")
            .set("wait", "off")
            .done()?,
        // A socket **and** a file, which is one chardev doing both.
        //
        // The file half is not negotiable and predates the socket: a guest that
        // cannot boot is the one that most needs to be heard and the one that
        // says the least, and with no console at all the first real image
        // started here produced not a single byte to explain itself. So
        // `logfile=` — QEMU writes everything the line carries to it whether or
        // not anybody is attached, which is what keeps the tail on the guest's
        // status honest.
        //
        // The socket half is what a console can attach to. A file cannot be
        // typed at, so until now there was no way into a guest at all: a machine
        // whose network did not come up, or whose key was not installed, could
        // be watched failing and not reached. `wait=off` because a guest must
        // never wait for somebody to look at it.
        "-chardev".into(),
        Options::qemu("socket")
            .set("id", "serial0")
            .path("path", &layout.console_socket(&request.instance))
            .set("server", "on")
            .set("wait", "off")
            .path("logfile", &layout.console(&request.instance))
            .set("logappend", "on")
            .done()?,
        "-serial".into(),
        "chardev:serial0".into(),
        // The display, reachable. `-display none` above keeps the *host*
        // windowless; this makes what the VGA adapter is showing attachable
        // over VNC's own protocol, on a unix socket beside the serial one.
        // Without it, a guest whose kernel stopped writing to ttyS0 — a panic
        // with `console=tty0` first, a graphical installer, a locked-up
        // getty — was invisible: the serial line showed the past and the
        // screen showed the truth, and nothing could reach the screen.
        "-vnc".into(),
        Options::qemu_socket(&layout.vnc_socket(&request.instance)).done()?,
    ];
    if request.cloud_init.is_none() {
        args.push("-smbios".into());
        args.push(
            format!(
                "type=1,serial=ds=nocloud-net;s=http://{}/",
                crate::metadata::ADDRESS
            )
            .into(),
        );
    }
    if request.cloud_init.is_some() {
        args.push("-drive".into());
        args.push(
            Options::qemu("")
                .path("file", &layout.dir(&request.instance).join("seed.iso"))
                .set("format", "raw")
                .set("if", "virtio")
                .set("readonly", "on")
                .done()?,
        );
    }
    // Passed-through hardware. `vfio-pci` is the only device model here:
    // whole-device passthrough is all this platform offers, and a mediated
    // device would need a `sysfsdev` this build has nothing to fill in with.
    for address in &request.devices {
        args.push("-device".into());
        args.push(Options::qemu("vfio-pci").set("host", address).done()?);
    }
    match &layout.boot {
        // `-bios`, not `-kernel`. QEMU's `-kernel` takes a Linux kernel and
        // nothing else; a firmware blob given to it boots nothing and says
        // nothing. `None` leaves QEMU its own SeaBIOS, which is what makes a
        // stock cloud image just work.
        Boot::Firmware(None) => {}
        Boot::Firmware(Some(path)) => {
            args.push("-bios".into());
            args.push(path.clone().into());
        }
        Boot::Kernel {
            kernel,
            cmdline,
            initrd,
        } => {
            args.push("-kernel".into());
            args.push(kernel.clone().into());
            if let Some(initrd) = initrd {
                args.push("-initrd".into());
                args.push(initrd.clone().into());
            }
            // Passed even when empty would be wrong, but an empty one is a
            // kernel that cannot find a root filesystem — the caller's problem
            // to notice, not this function's to paper over.
            if !cmdline.is_empty() {
                args.push("-append".into());
                args.push(cmdline.clone().into());
            }
        }
    }
    for (index, nic) in request.nics.iter().enumerate() {
        // The guest's NIC order is the order of this list, and a guest that
        // finds its addresses on the wrong NIC after a move is an outage with
        // no error message.
        args.push("-netdev".into());
        args.push(
            Options::qemu("tap")
                .set("id", format!("n{index}"))
                .set("ifname", &nic.tap)
                .set("script", "no")
                .set("downscript", "no")
                .done()?,
        );
        args.push("-device".into());
        // Stated rather than left to QEMU, which would otherwise hand every
        // guest the same default address and give the second one on a link a
        // duplicate.
        // Fabric can deliver an overlay frame through XDP devmap before the
        // host network stack completes a guest's partial L4 checksum. Keep
        // checksums and segmentation in the guest so redirected TCP packets
        // arrive at the destination with a valid checksum.
        let mut device = Options::qemu("virtio-net-pci")
            .set("netdev", format!("n{index}"))
            .set("csum", "off")
            .set("gso", "off");
        if let Some(mac) = &nic.mac {
            device = device.set("mac", mac);
        }
        args.push(device.done()?);
    }
    if let Some(dir) = &layout.migration_tls_dir {
        for (id, endpoint) in [
            ("migration-client", "client"),
            ("migration-server", "server"),
        ] {
            args.push("-object".into());
            args.push(
                Options::qemu("tls-creds-x509")
                    .set("id", id)
                    .set("endpoint", endpoint)
                    .path("dir", dir)
                    .done()?,
            );
        }
        if incoming.is_some_and(|uri| uri.starts_with("tcp:")) {
            // Require TLS from the instant QEMU binds, before its URL is
            // published to the source.
            args.push("-global".into());
            args.push("migration.tls-creds=migration-server".into());
        }
    }
    if let Some(incoming) = incoming {
        args.push("-incoming".into());
        args.push(checked_transfer_url(incoming)?.into());
    }
    Ok(args)
}

fn outgoing_tls_credentials(layout: &Layout, url: &str) -> Result<&'static str> {
    if checked_transfer_url(url)?.starts_with("tcp:") {
        hostfs::migration_tls_dir(layout)?;
        Ok("migration-client")
    } else {
        // Same-host Unix transfers must not inherit an earlier TCP transfer's
        // TLS setting from this long-lived QEMU process.
        Ok("")
    }
}

fn vsock_cid(instance: &str) -> u32 {
    let hash = instance.bytes().fold(2_166_136_261u32, |hash, byte| {
        (hash ^ u32::from(byte)).wrapping_mul(16_777_619)
    });
    3 + hash % (u32::MAX - 3)
}

/// What to set before a transfer starts.
///
/// `downtime-limit` is the pause the guest may take at the end, in
/// milliseconds — the same number Cloud Hypervisor calls `downtime_ms`, which
/// is why the model carries one field and not two.
fn migrate_parameters(transfer: &Transfer) -> Result<Vec<(&'static str, u64)>> {
    if transfer.mode == MigrationMode::Reboot {
        return Err(HostError::failed(
            "a reboot migration is not a transfer; it is a stop here and a start there",
        ));
    }
    if transfer.connections > 1 && transfer.url.starts_with("unix:") {
        return Err(HostError::failed(
            "more than one connection is unsupported over a unix socket",
        ));
    }
    let mut parameters = vec![("downtime-limit", u64::from(transfer.downtime_ms))];
    if transfer.connections > 1 {
        parameters.push(("multifd-channels", u64::from(transfer.connections)));
    }
    Ok(parameters)
}

/// One line of QMP: the answer, or nothing if it was an event.
fn qmp_reply(line: &str) -> Result<Option<Value>> {
    let line = line.trim();
    if line.is_empty() {
        return Ok(None);
    }
    let value: Value = serde_json::from_str(line).map_err(|e| {
        HostError::failed(format!("the monitor sent something that is not QMP: {e}"))
    })?;
    if value.get("event").is_some() || value.get("QMP").is_some() {
        return Ok(None);
    }
    if let Some(error) = value.get("error") {
        let description = error
            .get("desc")
            .and_then(|d| d.as_str())
            .unwrap_or("the monitor refused");
        return Err(HostError::failed(description));
    }
    Ok(value.get("return").cloned().or(Some(Value::Null)))
}

/// QEMU's run states, mapped to the three words a status may use.
fn state_of(run_state: &str) -> InstanceState {
    match run_state {
        "running" => InstanceState::Running,
        // Everything here is a machine that exists and is not executing. None
        // of them is a transition, because a status that means "in progress"
        // outlives whatever wrote it.
        "paused" | "prelaunch" | "suspended" | "shutdown" | "postmigrate" | "finish-migrate"
        | "save-vm" | "restore-vm" | "watchdog" | "debug" => InstanceState::Stopped,
        // `inmigrate` never reaches here — it is a receiver, not a guest.
        _ => InstanceState::Failed,
    }
}

/// Whether a `query-migrate` status means a transfer is still under way.
fn still_going(status: &str) -> bool {
    matches!(
        status,
        "setup" | "active" | "postcopy-active" | "postcopy-paused" | "device" | "cancelling"
    )
}

/// How far an incoming transfer has got, from the destination's
/// `query-migrate`. No answer reads as a guest on its way in: that is the
/// reading under which nobody ends this process.
fn receiver_phase(answer: Option<&Value>) -> ReceiverPhase {
    let Some(answer) = answer else {
        return ReceiverPhase::Receiving;
    };
    match answer.get("status").and_then(Value::as_str) {
        // An empty answer until somebody connects.
        None | Some("none" | "setup") => ReceiverPhase::Waiting,
        Some("failed" | "cancelled" | "cancelling") => ReceiverPhase::Failed,
        Some(_) => ReceiverPhase::Receiving,
    }
}

fn migration_failure(answer: &Value) -> Option<String> {
    (answer.get("status").and_then(Value::as_str) == Some("failed")).then(|| {
        format!(
            "The migration failed: {}",
            answer
                .get("error-desc")
                .and_then(Value::as_str)
                .unwrap_or("QEMU did not provide a reason")
        )
    })
}

/// What `query-migrate` says has moved, in MiB. Zero when it says nothing,
/// which is what a destination usually says.
fn transferred_mib(answer: &Value) -> u64 {
    answer
        .get("ram")
        .and_then(|ram| ram.get("transferred"))
        .and_then(|bytes| bytes.as_u64())
        .unwrap_or(0)
        / (1024 * 1024)
}

/// QMP's `block_set_io_throttle`, from what the attachment says.
///
/// Mebibytes become bytes per second, because that is the unit QEMU takes and
/// the platform's is the one a person reads. Zero stays zero, which QEMU also
/// reads as unlimited — so the two vocabularies agree without a special case.
///
/// Every field is sent: one that is missing means unlimited, so a partial message
/// would clear what it does not mention.
fn throttle_args(id: &str, limits: Limits) -> serde_json::Value {
    let mib = |n: u32| u64::from(n) * MIB;
    json!({
        "id": id,
        "bps": 0,
        "bps_rd": mib(limits.read_mibps),
        "bps_wr": mib(limits.write_mibps),
        "iops": u64::from(limits.iops),
        "iops_rd": 0,
        "iops_wr": 0,
    })
}

/// What a receiver is started with on top of what describes its guest: the
/// volumes that were attached to it while it ran.
///
/// QEMU opens every disk of a receiver without the right to write, and takes that
/// right once the guest is there and its source has given it up.
fn receiver_args(layout: &Layout, volumes: &[Arriving]) -> Result<Vec<OsString>> {
    let mut args: Vec<OsString> = vec![
        "-name".into(),
        Options::qemu("")
            .set("guest", received_for(volumes))
            .done()?,
    ];
    for volume in volumes {
        let Arriving {
            volume,
            at,
            device_options,
            ..
        } = volume;
        let storage = volume_device::storage(&layout.ceph, volume, at, device_options)?;
        args.extend(["-blockdev".into(), storage.to_string().into()]);
        let device = volume_device::device(volume, device_options)?;
        args.extend(["-device".into(), device.to_string().into()]);
    }
    Ok(args)
}

/// Which attachments a receiver was started for. It carries that itself, as its
/// name, which a guest does not see: an agent that was replaced can ask it.
fn received_for(volumes: &[Arriving]) -> String {
    let names: BTreeMap<&str, &str> = volumes
        .iter()
        .map(|v| (v.volume.as_str(), v.attachment.as_str()))
        .collect();
    json!({ "volumes": names }).to_string()
}

/// The same read back, from `query-name`. A receiver of an agent that did not give
/// it a name was started for none.
fn started_for(answer: &Value) -> Option<BTreeMap<String, String>> {
    let Some(name) = answer["name"].as_str() else {
        return Some(BTreeMap::new());
    };
    let said: Value = serde_json::from_str(name).ok()?;
    serde_json::from_value(said["volumes"].clone()).ok()
}

/// The volumes among these disks that were attached while the guest ran, or given
/// to its receiver for that. One the guest boots from has no id.
fn attached_in(devices: &[Value]) -> impl Iterator<Item = (String, &Value)> {
    devices.iter().filter_map(|block| {
        let (volume, _) = volume_from_block(block)?;
        let its = volume_device::storage_path_of(&volume);
        (block["qdev"].as_str() == Some(its.as_str())).then_some((volume, block))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_receiver_says_how_far_it_has_got() {
        let phase = |answer| receiver_phase(Some(&answer));
        assert_eq!(phase(json!({})), ReceiverPhase::Waiting);
        assert_eq!(phase(json!({"status": "setup"})), ReceiverPhase::Waiting);
        assert_eq!(phase(json!({"status": "active"})), ReceiverPhase::Receiving);
        assert_eq!(phase(json!({"status": "device"})), ReceiverPhase::Receiving);
        assert_eq!(
            phase(json!({"status": "completed"})),
            ReceiverPhase::Receiving,
            "everything has arrived and the guest does not run yet"
        );
        assert_eq!(phase(json!({"status": "failed"})), ReceiverPhase::Failed);
        assert_eq!(receiver_phase(None), ReceiverPhase::Receiving);
    }
    use crate::host::Nic;

    #[test]
    fn a_detached_device_can_still_have_a_live_block_node() {
        let volume = "projects/p1/volumes/data";
        let node = block_node_name(volume);
        let listing = json!([
            {"node-name": "root"},
            {"node-name": node, "file": "rbd:pool/data"}
        ]);
        assert_eq!(named_block_node_exists(&listing, &node), Some(true));
        assert_eq!(
            named_block_node_exists(&json!([{"node-name": "root"}]), &node),
            Some(false)
        );
        assert_eq!(named_block_node_exists(&json!({"return": []}), &node), None);
    }

    fn qemu_args(
        l: &Layout,
        r: &VmRequest,
        monitor: &Path,
        incoming: Option<&str>,
    ) -> Vec<OsString> {
        super::qemu_args(l, r, monitor, incoming).unwrap()
    }

    fn layout() -> Layout {
        Layout {
            run_dir: PathBuf::from("/var/lib/velstra/instances"),
            binary: "qemu-system-x86_64".to_string(),
            migration_address: Some("10.0.0.2".to_string()),
            ..Default::default()
        }
    }

    fn request() -> VmRequest {
        VmRequest {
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
        }
    }

    fn words(args: &[OsString]) -> Vec<String> {
        args.iter()
            .map(|a| a.to_string_lossy().to_string())
            .collect()
    }

    /// The settings an argument has, by name, as QEMU takes it apart.
    fn names(word: &str) -> Vec<String> {
        word.replace(",,", "")
            .split(',')
            .map(|part| part.split('=').next().unwrap().to_string())
            .collect()
    }

    #[test]
    fn a_guest_is_started_with_the_machine_type_it_was_given() {
        let machine = |machine_type: Option<&str>| {
            let request = VmRequest {
                machine_type: machine_type.map(str::to_string),
                ..request()
            };
            super::qemu_args(&layout(), &request, Path::new("/q"), None)
                .map(|args| words(&args)[1].clone())
        };
        assert_eq!(
            machine(Some("pc-i440fx-10.0")).unwrap(),
            "pc-i440fx-10.0,accel=kvm"
        );
        assert_eq!(machine(None).unwrap(), "accel=kvm");
        for other in ["q35", "pc-i440fx-10.0,kernel-irqchip=off", ""] {
            assert!(machine(Some(other)).is_err(), "{other}");
        }
    }

    #[test]
    fn a_running_guest_says_its_release_and_its_machine_type() {
        let version = json!({
            "qemu": { "major": 10, "minor": 0, "micro": 13 },
            "package": "Debian 1:10.0.13+ds-0+deb13u1",
        });
        let of = |board: Value| guest_hypervisor(&version, &board);
        let told = of(json!("pc-i440fx-10.0-machine")).unwrap();
        assert_eq!(told.version, "10.0.13");
        assert_eq!(told.machine_type, "pc-i440fx-10.0");
        assert_eq!(of(json!(null)), None);
        assert_eq!(
            guest_hypervisor(&json!({}), &json!("pc-i440fx-10.0-machine")),
            None
        );
    }

    #[test]
    fn no_value_of_a_guest_adds_an_option() {
        let monitor = Path::new("/run/qmp.sock");
        let mut usual = request();
        usual.devices = vec!["0000:01:00.0".into()];
        usual.boot_disk = Some("/dev/vg/usual".into());
        usual.boot_volume = Some("projects/p1/volumes/usual".into());
        let shape = |args: Vec<OsString>| -> Vec<Vec<String>> {
            // What begins with a value has no name to compare.
            let named = |word: &String| !word.starts_with("unix:") && !word.starts_with('/');
            let lists = words(&args).into_iter().filter(named);
            // `id` beside `node-name` depends on how long a name is.
            let given = |word: String| names(&word).into_iter().filter(|n| n != "id").collect();
            lists.map(given).collect()
        };
        let expected = shape(qemu_args(&layout(), &usual, monitor, None));
        let mut said = 0;
        for (what, request) in crate::options::unusual_requests(&usual) {
            let Ok(args) = super::qemu_args(&layout(), &request, monitor, None) else {
                continue;
            };
            said += 1;
            assert_eq!(shape(args), expected, "{what}");
        }
        assert!(said > 0, "nothing was let through, so nothing was compared");
    }

    #[test]
    fn a_guest_is_not_sent_to_anything_but_a_node() {
        for url in ["exec:true", "file:/a", "tcp:h:1,k=v", "fd:3"] {
            assert!(outgoing_tls_credentials(&layout(), url).is_err(), "{url}");
            let args = super::qemu_args(&layout(), &request(), Path::new("/q"), Some(url));
            assert!(args.is_err(), "{url}");
        }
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

    /// A monitor that says what is asked of `says`, and refuses everything else.
    async fn a_monitor(listener: tokio::net::UnixListener, says: Vec<(&'static str, Value)>) {
        while let Ok((stream, _)) = listener.accept().await {
            let (read, mut write) = stream.into_split();
            let mut lines = BufReader::new(read).lines();
            let _ = ask(&mut write, &json!({ "QMP": {} })).await;
            while let Ok(Some(line)) = lines.next_line().await {
                let asked: Value = serde_json::from_str(&line).unwrap();
                let its = says.iter().find(|(what, _)| asked["execute"] == *what);
                let answer = match its {
                    Some((_, answer)) => json!({ "return": answer }),
                    None => json!({ "error": { "class": "GenericError", "desc": "no" } }),
                };
                let _ = ask(&mut write, &answer).await;
            }
        }
    }

    /// Having no disk of another place and not saying so are two answers.
    #[tokio::test]
    async fn a_guest_that_does_not_name_its_disks_is_noted() {
        const GUEST: &str = "projects/p1/instances/i1";
        for (index, answers) in [true, false].into_iter().enumerate() {
            let run_dir = std::env::temp_dir().join(format!("qd-{}-{index}", std::process::id()));
            let mut its = layout();
            its.run_dir = run_dir.clone();
            its.sockets_dir = Some(run_dir.join("s"));
            let vmm = QemuVmm::new(its);
            let socket = vmm.monitor(GUEST);
            std::fs::create_dir_all(socket.parent().unwrap()).unwrap();
            std::fs::create_dir_all(vmm.layout.dir(GUEST)).unwrap();
            let mut says = vec![
                ("qmp_capabilities", json!({})),
                ("query-status", json!({ "status": "running" })),
            ];
            if answers {
                says.push(("query-block", json!([])));
            }
            let listener = tokio::net::UnixListener::bind(&socket).unwrap();
            let server = tokio::spawn(a_monitor(listener, says));

            let host = vmm.observe().await.unwrap();
            assert!(host.vms.contains_key(GUEST), "{:?}", host.vms);
            assert_eq!(host.silent_on_disks.contains(GUEST), !answers);
            server.abort();
            std::fs::remove_dir_all(run_dir).unwrap();
        }
    }

    /// Something that runs in this unit of the user's own systemd with the words of a
    /// guest that was given a device, until the test is over.
    struct Unit(String);

    impl Unit {
        fn run(unit: &str, address: &str) -> Option<Self> {
            let device = format!("vfio-pci,host={address}");
            let script = ["sh", "-c", "sleep 60", "sh", "-device", &device];
            let started = std::process::Command::new("systemd-run")
                .args(["--user", "--quiet", "--collect", "--unit", unit])
                .args(script)
                .status();
            started
                .is_ok_and(|s| s.success())
                .then(|| Self(unit.into()))
        }
    }

    impl Drop for Unit {
        fn drop(&mut self) {
            let _ = std::process::Command::new("systemctl")
                .args(["--user", "stop", &self.0])
                .status();
        }
    }

    /// A VMM shows its guest a while after its unit has begun, and one that hangs shows
    /// it no more. Both hold what they were started with.
    #[tokio::test]
    async fn a_vmm_that_says_nothing_holds_its_devices_until_its_unit_is_over() {
        const ADDRESS: &str = "0000:41:00.0";
        for (nth, leaves) in ["nothing", "directory", "socket"].into_iter().enumerate() {
            for prefix in UNIT_PREFIXES {
                let root = tempfile::tempdir().unwrap();
                let vmm = QemuVmm::new(Layout {
                    run_dir: root.path().join("disks"),
                    image_dir: root.path().join("images"),
                    incoming_dir: root.path().join("images/incoming"),
                    sockets_dir: Some(root.path().join("s")),
                    scope: hostfs::Scope::User,
                    ..layout()
                });
                let guest = format!("projects/p1/instances/held-{}-{nth}", std::process::id());
                let unit = format!("{prefix}{}", hostfs::unit_slug(&guest));
                let Some(running) = Unit::run(&unit, ADDRESS) else {
                    eprintln!("skipped: needs a systemd of the user");
                    return;
                };
                if leaves != "nothing" {
                    std::fs::create_dir_all(vmm.layout.dir(&guest)).unwrap();
                }
                if leaves == "socket" {
                    let socket = vmm.layout.socket(&guest, MONITOR);
                    std::fs::create_dir_all(socket.parent().unwrap()).unwrap();
                    std::fs::write(socket, b"").unwrap();
                }
                let host = vmm.observe().await.unwrap();
                assert_eq!(host.devices_of(&guest), [ADDRESS], "{prefix}, {leaves}");
                assert!(!host.is_silent_on_devices(&guest), "{prefix}, {leaves}");

                drop(running);
                let host = vmm.observe().await.unwrap();
                assert!(host.devices_of(&guest).is_empty(), "{prefix}, {leaves}");
                assert!(!host.is_silent_on_devices(&guest), "{prefix}, {leaves}");
            }
        }
    }

    #[tokio::test]
    async fn an_unresponsive_monitor_cannot_stop_the_agent_pass() {
        let dir = std::env::temp_dir().join(format!("qmp-stuck-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("qmp.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let server = tokio::spawn(async move {
            let (_stream, _) = listener.accept().await.unwrap();
            std::future::pending::<()>().await;
        });
        let vmm = QemuVmm::new(layout());

        let started = std::time::Instant::now();
        let error = vmm
            .qmp_at_with_timeout(
                &socket,
                "query-status",
                json!({}),
                std::time::Duration::from_millis(50),
            )
            .await
            .unwrap_err();
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
        assert!(error.to_string().contains("did not answer"), "{error}");
        server.abort();
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// **A guest that boots from a volume boots that volume, not a local file.**
    ///
    /// The whole point of booting from a volume is that the root disk is not on
    /// the machine's own filesystem — which is what ties every other guest to
    /// the machine it was made on, because moving a guest does not move its
    /// disk. A command line that named `root.raw` anyway would hand somebody an
    /// empty local disk with their volume alongside it as a second drive.
    #[test]
    fn boot_volume_keeps_its_observable_resource_identity() {
        let mut wants = request();
        wants.boot_disk = Some("rbd:tenant-volumes/projects~p1~volumes~root".into());
        wants.boot_volume = Some("projects/p1/volumes/root".into());
        let drive = boot_drive(&wants, &layout())
            .unwrap()
            .to_string_lossy()
            .into_owned();
        assert!(drive.contains("node-name=projects_p1_volumes_root"));
        assert_eq!(
            crate::hostfs::from_qmp_id("projects_p1_volumes_root").as_deref(),
            Some("projects/p1/volumes/root")
        );
    }

    /// Named as QEMU 7.2 and 10.0 name them, which is the same: a volume the guest boots
    /// from, one with a name too long for a node name, and one that was attached.
    #[test]
    fn every_volume_has_a_disk_that_takes_limits_and_says_which_it_has() {
        let block = |device: &str, qdev: &str, node: &str, iops: u64, read: u64| {
            json!({ "device": device, "qdev": format!("/machine/{qdev}/virtio-backend"),
                "inserted": { "node-name": node, "bps": 0, "bps_rd": read, "bps_wr": 0,
                    "iops": iops, "iops_rd": 0, "iops_wr": 0 } })
        };
        let devices = [
            block("virtio0", "peripheral-anon/device[0]", "#block112", 5, 0),
            block(
                "virtio1",
                "peripheral-anon/device[1]",
                "projects_p1_volumes_boot",
                0,
                0,
            ),
            block(
                "projects_p1_volumes_long",
                "peripheral-anon/device[2]",
                "vabc",
                72,
                MIB,
            ),
            block(
                "",
                "peripheral/projects_p1_volumes_data",
                "vdef",
                73,
                MIB + 1,
            ),
        ];
        let disk = |volume| disk_of(&devices, volume);
        let anon = |n| format!("/machine/peripheral-anon/device[{n}]/virtio-backend");
        assert_eq!(disk("projects/p1/volumes/boot"), Some(anon(1).as_str()));
        assert_eq!(disk("projects/p1/volumes/long"), Some(anon(2).as_str()));
        assert_eq!(
            disk("projects/p1/volumes/data"),
            Some("/machine/peripheral/projects_p1_volumes_data/virtio-backend")
        );
        assert_eq!(disk("projects/p1/volumes/other"), None);

        let limits = |iops, read_mibps| Limits {
            iops,
            read_mibps,
            write_mibps: 0,
        };
        let said: Vec<_> = devices.iter().filter_map(limits_in).collect();
        let wanted = [
            ("projects/p1/volumes/boot", limits(0, 0)),
            ("projects/p1/volumes/long", limits(72, 1)),
            // Not one MiB per second, so not what was asked for.
            ("projects/p1/volumes/data", limits(73, 2)),
        ];
        assert_eq!(said, wanted.map(|(volume, it)| (volume.to_string(), it)));

        let sent = throttle_args("disk", limits(77, 3));
        assert_eq!((&sent["id"], &sent["iops"]), (&json!("disk"), &json!(77)));
        assert_eq!(
            (&sent["bps_rd"], &sent["bps_wr"]),
            (&json!(3 * MIB), &json!(0))
        );
    }

    /// QEMU keeps drive ids and node names in one namespace and refuses to
    /// start when one string is both. The node name alone is enough to know the
    /// volume by.
    #[test]
    fn a_boot_drive_never_has_one_name_twice() {
        let drive = |volume: &str| {
            let mut wants = request();
            wants.boot_disk = Some("/srv/pool/root.qcow2".into());
            wants.boot_volume = Some(volume.into());
            boot_drive(&wants, &layout())
                .unwrap()
                .to_string_lossy()
                .into_owned()
        };
        let short = drive("projects/p1/volumes/root");
        assert!(
            short.contains("node-name=projects_p1_volumes_root"),
            "{short}"
        );
        assert!(!short.contains(",id="), "{short}");
        let found = volume_from_block(&json!({
            "device": "virtio0",
            "inserted": {"node-name": "projects_p1_volumes_root"}
        }));
        assert_eq!(found.unwrap().0, "projects/p1/volumes/root");

        let long = drive("projects/long-project-name/volumes/a-long-root-volume-name");
        let id = "id=projects_long-project-name_volumes_a-long-root-volume-name,";
        assert!(long.contains(id), "{long}");
    }

    #[test]
    fn a_guest_with_a_boot_volume_boots_it() {
        let mut wants = request();
        wants.boot_disk = Some("/var/lib/velstra/pool/root-1.qcow2".into());
        let args = words(&qemu_args(
            &layout(),
            &wants,
            Path::new("/run/qmp.sock"),
            None,
        ));
        let drive = args
            .windows(2)
            .find(|w| w[0] == "-drive")
            .map(|w| w[1].clone())
            .expect("a guest with no drive at all");
        assert!(
            drive.contains("/var/lib/velstra/pool/root-1.qcow2"),
            "{drive}"
        );
        assert!(!drive.contains("root.raw"), "{drive}");
        // A directory pool writes qcow2, and opening one as raw hands the guest
        // the image header as its first sector.
        assert!(drive.contains("format=qcow2"), "{drive}");

        // Ceph names itself, and the drive says so rather than treating the
        // URI as a filename — as the fields QEMU's schema names, so that a
        // guest starting and a disk being plugged into a running one say the
        // same thing.
        let mut on_ceph = request();
        on_ceph.boot_disk = Some("rbd:velstra-volumes/root-1".into());
        let mut with_ceph = layout();
        with_ceph.ceph = crate::ceph_access::CephAccess {
            conf: Some("/var/lib/velstra/ceph/ceph.conf".into()),
            user: Some("velstra".into()),
        };
        let args = words(&qemu_args(
            &with_ceph,
            &on_ceph,
            Path::new("/run/qmp.sock"),
            None,
        ));
        let drive = args
            .windows(2)
            .find(|w| w[0] == "-drive")
            .map(|w| w[1].clone())
            .expect("a guest with no drive at all");
        assert!(drive.contains("file.driver=rbd"), "{drive}");
        assert!(drive.contains("file.pool=velstra-volumes"), "{drive}");
        assert!(drive.contains("file.image=root-1"), "{drive}");
        // The two the node was configured with. Without them QEMU reads
        // /etc/ceph/ceph.conf, which on the sealed appliance is a read-only
        // verity store nobody can put a file on.
        assert!(
            drive.contains("file.conf=/var/lib/velstra/ceph/ceph.conf"),
            "{drive}"
        );
        assert!(drive.contains("file.user=velstra"), "{drive}");
        // The pool must never travel inside the image name: `pool` is not
        // optional in QEMU's schema.
        assert!(
            !drive.contains("file.image=velstra-volumes/root-1"),
            "{drive}"
        );
        assert!(drive.contains("format=raw"), "{drive}");

        // And a guest without one is unchanged: the file this agent keeps.
        let args = words(&qemu_args(
            &layout(),
            &request(),
            Path::new("/run/qmp.sock"),
            None,
        ));
        let drive = args
            .windows(2)
            .find(|w| w[0] == "-drive")
            .map(|w| w[1].clone())
            .expect("a guest with no drive at all");
        assert!(drive.contains("root.raw"), "{drive}");
    }

    /// Every guest gets a display adapter, and it is not decoration.
    ///
    /// A stock cloud image boots with `console=tty0 console=ttyS0` and
    /// initialises the first before it can write to the second. On a machine
    /// with no display adapter the kernel dies there — and because it dies
    /// before the serial console exists, the only evidence is GRUB's "Booting
    /// …" repeating about once a second with no kernel output ever. Seven
    /// hundred and seventy-nine times, in the run that found this. Every guest
    /// this platform started from a public image did that.
    #[test]
    fn a_guest_is_given_a_display_adapter_even_though_nobody_looks_at_it() {
        let args = words(&qemu_args(
            &layout(),
            &request(),
            Path::new("/run/qmp.sock"),
            None,
        ));
        assert!(
            args.windows(2).any(|w| w[0] == "-device" && w[1] == "VGA"),
            "no display adapter: every stock cloud image resets for ever\n{args:?}"
        );
        // And the host still opens no window: the adapter is for the guest's
        // kernel, not for anybody to look at.
        assert!(
            args.windows(2)
                .any(|w| w[0] == "-display" && w[1] == "none"),
            "{args:?}"
        );
    }

    /// The guest is told where its configuration is, or nothing configures it.
    ///
    /// cloud-init does not probe: `ds-identify` looks the machine over, finds
    /// nothing it recognises on a plain QEMU machine, and switches cloud-init
    /// off — silently, with not one line on the console. The guest then boots to
    /// a login prompt with no user, no SSH key, no network configuration and a
    /// failed `ssh.service`, and this platform's metadata service, sitting
    /// there answering, is asked nothing by anybody.
    #[test]
    fn a_guest_is_told_where_its_metadata_is_or_cloud_init_never_runs() {
        let args = words(&qemu_args(
            &layout(),
            &request(),
            Path::new("/run/qmp.sock"),
            None,
        ));
        let hint = args
            .windows(2)
            .find(|w| w[0] == "-smbios")
            .map(|w| w[1].clone())
            .unwrap_or_else(|| panic!("no datasource hint at all: {args:?}"));
        // The serial, because that is the field ds-identify reads.
        assert!(hint.starts_with("type=1,serial=ds=nocloud-net;"), "{hint}");
        // The address the DHCP responder hands out, from the same constant, so
        // the two cannot drift apart.
        assert!(
            hint.contains(&crate::metadata::ADDRESS.to_string()),
            "{hint}"
        );
        // The trailing slash is load-bearing: cloud-init appends `meta-data`
        // and `user-data` to it, and without it they land a directory up.
        assert!(hint.ends_with('/'), "{hint}");
    }

    #[test]
    fn first_boot_networking_arrives_on_a_local_seed_drive() {
        let layout = layout();
        let mut request = request();
        request.cloud_init = Some(crate::host::CloudInitSeed {
            meta_data: "instance-id: i1\n".into(),
            user_data: String::new(),
            network_config: "version: 2\n".into(),
        });
        let args = words(&qemu_args(
            &layout,
            &request,
            Path::new("/run/qmp.sock"),
            None,
        ));
        let drive = args
            .windows(2)
            .find(|words| words[0] == "-drive" && words[1].contains("seed.iso"))
            .map(|words| words[1].clone())
            .expect("a seed drive");
        assert!(drive.contains("seed.iso"), "{drive}");
        assert!(drive.contains("readonly=on"), "{drive}");
        assert!(drive.contains("if=virtio"), "{drive}");
        let root = args
            .windows(2)
            .position(|words| words[0] == "-drive" && words[1].contains("root.raw"))
            .expect("root drive");
        let seed = args
            .windows(2)
            .position(|words| words[0] == "-drive" && words[1].contains("seed.iso"))
            .expect("seed drive");
        assert!(root < seed, "root disk must remain the first virtio disk");
        assert!(
            !args.iter().any(|word| word == "-smbios"),
            "the remote datasource must not override the local seed: {args:?}"
        );
        assert!(args.windows(2).any(|words| {
            words[0] == "-device" && words[1].starts_with("vhost-vsock-pci,guest-cid=")
        }));
    }

    /// The console is a socket now, and the log did not stop being a log.
    ///
    /// Both halves are load-bearing and they pull in opposite directions. A
    /// socket is the only thing that can be typed at — with a file, a guest
    /// whose network never came up or whose key was never installed could be
    /// watched failing and not reached. But a socket nobody has attached to
    /// carries nothing, and the guest that most needs to be heard is exactly the
    /// one nobody is watching yet. `logfile=` is what makes it both.
    #[test]
    fn the_guests_serial_line_can_be_attached_to_and_is_recorded_regardless() {
        let layout = layout();
        let request = request();
        let args = words(&qemu_args(
            &layout,
            &request,
            Path::new("/run/qmp.sock"),
            None,
        ));
        let chardev = args
            .windows(2)
            .find(|w| w[0] == "-chardev")
            .map(|w| w[1].clone())
            .unwrap_or_else(|| panic!("no serial chardev: {args:?}"));

        let socket = layout.console_socket(&request.instance);
        assert!(
            chardev.contains(&format!("path={}", socket.display())),
            "{chardev}"
        );
        // Never waiting: a guest must not be held at the door because nobody is
        // looking at it yet.
        assert!(chardev.contains("wait=off"), "{chardev}");

        let log = layout.console(&request.instance);
        assert!(
            chardev.contains(&format!("logfile={}", log.display())),
            "a socket alone loses everything said before anybody attached: {chardev}"
        );
        assert!(
            chardev.contains("logappend=on"),
            "a restart must not truncate what the last boot said: {chardev}"
        );

        // And the line is that chardev, not a second one.
        assert!(
            args.windows(2)
                .any(|w| w[0] == "-serial" && w[1] == "chardev:serial0"),
            "{args:?}"
        );
    }

    #[test]
    fn a_receiving_guest_is_the_same_machine_as_a_booting_one_plus_incoming() {
        // The property that makes a migration work at all: the destination's
        // command line has to describe the same machine, or the guest resumes
        // into devices that are not there.
        let booting = words(&qemu_args(
            &layout(),
            &request(),
            Path::new("/run/qmp.sock"),
            None,
        ));
        let receiving = words(&qemu_args(
            &layout(),
            &request(),
            Path::new("/run/qmp.sock"),
            Some("tcp:10.0.0.2:4900"),
        ));
        assert_eq!(receiving[..booting.len()], booting[..]);
        assert_eq!(
            &receiving[booting.len()..],
            &["-incoming", "tcp:10.0.0.2:4900"]
        );

        // Two taps, in the order the instance declares its ports.
        let nets: Vec<&String> = booting.iter().filter(|a| a.starts_with("tap,")).collect();
        assert_eq!(nets.len(), 2);
        assert!(nets[0].contains("id=n0,ifname=vt-a"), "{nets:?}");
        assert!(nets[1].contains("id=n1,ifname=vt-b"), "{nets:?}");
        assert!(booting.contains(&"8192".to_string()));
    }

    #[test]
    fn network_migration_requires_mutual_tls_from_receiver_start() {
        let mut secure = layout();
        secure.migration_tls_dir = Some(PathBuf::from("/etc/velstra/migration"));
        let args = words(&qemu_args(
            &secure,
            &request(),
            Path::new("/run/qmp.sock"),
            Some("tcp:10.0.0.2:4900"),
        ));
        assert!(
            args.iter()
                .any(|arg| arg == "migration.tls-creds=migration-server")
        );
        assert!(args.iter().any(|arg| arg
            == "tls-creds-x509,id=migration-server,endpoint=server,dir=/etc/velstra/migration"));
        assert!(args.iter().any(|arg| arg
            == "tls-creds-x509,id=migration-client,endpoint=client,dir=/etc/velstra/migration"));
        assert_eq!(
            outgoing_tls_credentials(&secure, "tcp:10.0.0.2:4900").unwrap(),
            "migration-client"
        );
        assert_eq!(
            outgoing_tls_credentials(&secure, "unix:/run/migrate.sock").unwrap(),
            ""
        );
        assert!(outgoing_tls_credentials(&layout(), "tcp:10.0.0.2:4900").is_err());
    }

    /// A guest is never started on QEMU's default CPU.
    ///
    /// The regression this pins is a real one this code shipped with: no
    /// `-cpu` at all, which is not "whatever the host has" but `qemu64` — an
    /// Opteron-G1-era model below x86-64-v2. RHEL 9 and CentOS Stream 9 need
    /// v2 to boot, so those images simply did not run here.
    #[test]
    fn a_guest_is_never_left_on_qemus_2006_default_cpu() {
        let args = words(&qemu_args(
            &layout(),
            &request(),
            Path::new("/run/qmp.sock"),
            None,
        ));
        let at = args
            .iter()
            .position(|a| a == "-cpu")
            .expect("no -cpu given");
        assert_eq!(args[at + 1], "host");
    }

    /// A declared baseline reaches the command line, with `enforce`.
    ///
    /// `enforce` is the whole difference between a baseline and a hope:
    /// without it QEMU silently drops features the host cannot provide, the
    /// guest runs with less than was promised, and the platform goes on
    /// believing a migration to a matching node is safe.
    #[test]
    fn a_baseline_is_passed_to_qemu_and_enforced() {
        let mut r = request();
        r.cpu_baseline = Some(velstra_cloud_model::cpu::CpuLevel::V3);
        let args = words(&qemu_args(&layout(), &r, Path::new("/run/qmp.sock"), None));
        let at = args
            .iter()
            .position(|a| a == "-cpu")
            .expect("no -cpu given");
        assert_eq!(args[at + 1], "x86-64-v3,enforce");
    }

    /// A passed-through device reaches the command line, and reads back off it.
    ///
    /// The round trip is the point: the agent remembers nothing, so which
    /// guest holds which device has to be recoverable from the machine. If
    /// these two ever disagree, a restarted agent offers a device a running
    /// guest is already using — and two guests with the same GPU is a host
    /// that does not survive it.
    #[test]
    fn a_passed_device_reaches_qemu_and_reads_back_off_its_command_line() {
        let mut r = request();
        r.devices = vec!["0000:41:00.0".into(), "0000:81:00.0".into()];
        let args = words(&qemu_args(&layout(), &r, Path::new("/run/qmp.sock"), None));

        let passed: Vec<&String> = args.iter().filter(|a| a.starts_with("vfio-pci,")).collect();
        assert_eq!(passed.len(), 2, "{args:?}");
        assert_eq!(passed[0], "vfio-pci,host=0000:41:00.0");
        assert_eq!(passed[1], "vfio-pci,host=0000:81:00.0");

        // And back out of a command line shaped like the one systemd reports.
        assert_eq!(passed_devices(&args.join(" ")), r.devices);
    }

    /// A guest with no devices produces no `-device` at all.
    ///
    /// Not cosmetic: an empty `-device` argument is one QEMU refuses, and a
    /// guest that will not start for a feature it never asked for is the worst
    /// kind of regression.
    #[test]
    fn a_guest_without_devices_gets_no_vfio_arguments() {
        let args = words(&qemu_args(
            &layout(),
            &request(),
            Path::new("/run/qmp.sock"),
            None,
        ));
        assert!(!args.iter().any(|a| a.contains("vfio-pci")), "{args:?}");
        assert!(passed_devices(&args.join(" ")).is_empty());
    }

    #[test]
    fn guest_nics_complete_checksums_before_fabric_redirects_them() {
        let args = words(&qemu_args(
            &layout(),
            &request(),
            Path::new("/run/qmp.sock"),
            None,
        ));
        let nics: Vec<_> = args
            .windows(2)
            .filter(|words| words[0] == "-device" && words[1].starts_with("virtio-net-pci,"))
            .map(|words| words[1].as_str())
            .collect();
        assert!(!nics.is_empty());
        assert!(nics.iter().all(|nic| nic.contains(",csum=off,gso=off")));
    }

    /// Reading devices off a command line ignores everything that is not one.
    #[test]
    fn reading_devices_back_ignores_the_rest_of_the_command_line() {
        let command = "/usr/bin/qemu-system-x86_64 -cpu host -device vfio-pci,host=0000:41:00.0 \
                       -device virtio-net-pci,netdev=n0 -m 8192";
        assert_eq!(passed_devices(command), ["0000:41:00.0"]);
        assert!(passed_devices("").is_empty());
    }

    #[test]
    fn a_reply_is_told_apart_from_the_events_that_arrive_around_it() {
        assert_eq!(
            qmp_reply(r#"{"QMP":{"version":{"qemu":{"major":8}}}}"#).unwrap(),
            None,
            "the greeting was read as an answer"
        );
        assert_eq!(
            qmp_reply(r#"{"event":"STOP","timestamp":{"seconds":1}}"#).unwrap(),
            None,
            "an event was read as an answer"
        );
        assert_eq!(
            qmp_reply(r#"{"return":{"status":"running"}}"#)
                .unwrap()
                .unwrap()["status"],
            "running"
        );
        // An error carries the sentence an operator will read on the object.
        let err = qmp_reply(r#"{"error":{"class":"GenericError","desc":"Migration is disabled"}}"#)
            .unwrap_err();
        assert!(err.to_string().contains("Migration is disabled"), "{err}");
        assert!(qmp_reply("not json").is_err());
    }

    #[test]
    fn what_the_guest_is_doing_is_one_of_three_words_and_never_a_transition() {
        assert_eq!(state_of("running"), InstanceState::Running);
        assert_eq!(state_of("paused"), InstanceState::Stopped);
        assert_eq!(state_of("finish-migrate"), InstanceState::Stopped);
        assert_eq!(state_of("guest-panicked"), InstanceState::Failed);
        assert_eq!(state_of("io-error"), InstanceState::Failed);
    }

    #[test]
    fn a_transfer_that_is_still_going_is_not_started_again() {
        // This is what stops a pass from issuing a second `migrate` on top of
        // the first every time it comes round while a large guest copies.
        assert!(still_going("active"));
        assert!(still_going("postcopy-active"));
        assert!(!still_going("completed"));
        assert!(!still_going("failed"));
        assert!(!still_going("cancelled"));
    }

    #[test]
    fn an_asynchronous_transfer_failure_preserves_the_monitor_reason() {
        let failed = json!({"status":"failed", "error-desc":"No TLS credentials with id 'migration-client'"});
        assert!(
            migration_failure(&failed)
                .unwrap()
                .contains("No TLS credentials")
        );
        assert!(migration_failure(&json!({"status":"active"})).is_none());
        assert!(migration_failure(&json!({"status":"completed"})).is_none());
        assert!(
            migration_failure(&json!({"status":"failed"}))
                .unwrap()
                .contains("did not provide a reason")
        );
    }

    #[tokio::test]
    async fn migration_credentials_can_be_added_to_an_existing_guest_once() {
        let dir = std::env::temp_dir().join(format!("qmp-runtime-tls-{}", std::process::id()));
        let mut config = layout();
        config.run_dir = dir.clone();
        config.migration_tls_dir = Some(PathBuf::from("/etc/velstra/migration"));
        let vmm = QemuVmm::new(config);
        std::fs::create_dir_all(vmm.layout.dir("projects/p1/instances/i1")).unwrap();
        let listener =
            tokio::net::UnixListener::bind(vmm.monitor("projects/p1/instances/i1")).unwrap();
        let server = tokio::spawn(async move {
            let mut added = false;
            for _ in 0..3 {
                let (stream, _) = listener.accept().await.unwrap();
                let (read, mut write) = stream.into_split();
                let mut lines = BufReader::new(read).lines();
                write.write_all(b"{\"QMP\":{}}\n").await.unwrap();
                lines.next_line().await.unwrap();
                write.write_all(b"{\"return\":{}}\n").await.unwrap();
                let command: Value =
                    serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                let reply = match command["execute"].as_str().unwrap() {
                    "qom-list" => {
                        assert_eq!(command["arguments"]["path"], "/objects");
                        if added {
                            json!([{ "name":"migration-client", "type":"child<tls-creds-x509>" }])
                        } else {
                            json!([])
                        }
                    }
                    "object-add" => {
                        assert!(!added, "an existing credential must not be recreated");
                        assert_eq!(command["arguments"]["qom-type"], "tls-creds-x509");
                        assert_eq!(command["arguments"]["id"], "migration-client");
                        assert_eq!(command["arguments"]["endpoint"], "client");
                        assert_eq!(command["arguments"]["verify-peer"], true);
                        assert_eq!(command["arguments"]["dir"], "/etc/velstra/migration");
                        added = true;
                        json!({})
                    }
                    other => panic!("unexpected QMP command {other}"),
                };
                write
                    .write_all(format!("{}\n", json!({"return":reply})).as_bytes())
                    .await
                    .unwrap();
            }
            assert!(added);
        });
        vmm.ensure_outgoing_tls("projects/p1/instances/i1")
            .await
            .unwrap();
        vmm.ensure_outgoing_tls("projects/p1/instances/i1")
            .await
            .unwrap();
        server.await.unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn progress_is_whatever_the_monitor_says_and_zero_when_it_says_nothing() {
        let answer: Value =
            serde_json::from_str(r#"{"status":"active","ram":{"transferred":1073741824}}"#)
                .unwrap();
        assert_eq!(transferred_mib(&answer), 1024);
        let quiet: Value = serde_json::from_str(r#"{"status":"setup"}"#).unwrap();
        assert_eq!(transferred_mib(&quiet), 0, "progress was invented");
    }

    #[test]
    fn the_pause_the_guest_may_take_is_passed_through_and_the_rest_is_refused() {
        assert_eq!(
            migrate_parameters(&transfer("tcp:10.0.0.2:4900")).unwrap(),
            vec![("downtime-limit", 300)]
        );

        let mut parallel = transfer("tcp:10.0.0.2:4900");
        parallel.connections = 4;
        assert_eq!(
            migrate_parameters(&parallel).unwrap(),
            vec![("downtime-limit", 300), ("multifd-channels", 4)]
        );

        // The combination both VMMs document as unsupported.
        let mut local = transfer("unix:/tmp/migrate.sock");
        local.connections = 4;
        assert!(
            migrate_parameters(&local)
                .unwrap_err()
                .to_string()
                .contains("unix socket")
        );

        let mut reboot = transfer("tcp:10.0.0.2:4900");
        reboot.mode = MigrationMode::Reboot;
        assert!(
            migrate_parameters(&reboot)
                .unwrap_err()
                .to_string()
                .contains("stop here and a start there")
        );
    }

    /// On storage that machines share, the directories of all their guests are
    /// here. The ones this machine has nothing else of are the others'.
    #[test]
    fn a_directory_without_a_socket_or_a_unit_is_another_machines_guest() {
        let root = std::env::temp_dir().join(format!("velstra-whose-{}", std::process::id()));
        let vmm = QemuVmm::new(Layout {
            run_dir: root.join("shared"),
            sockets_dir: Some(root.join("guests")),
            ..Default::default()
        });
        let guest = "projects/p1/instances/i1";
        std::fs::create_dir_all(vmm.layout.dir(guest)).unwrap();
        // What lies in the directory they share says nothing about this machine.
        std::fs::write(vmm.layout.dir(guest).join(MONITOR), b"").unwrap();

        let none = BTreeSet::new();
        assert!(vmm.is_elsewhere(guest, Some(&none)));
        // Not being able to ask systemd is not an answer.
        assert!(!vmm.is_elsewhere(guest, None));
        for unit in [vmm.unit(guest), vmm.incoming_unit(guest)] {
            assert!(!vmm.is_elsewhere(guest, Some(&BTreeSet::from([unit]))));
        }
        vmm.layout.make_sockets_dir(guest).unwrap();
        std::fs::write(vmm.layout.socket(guest, INCOMING_MONITOR), b"").unwrap();
        assert!(!vmm.is_elsewhere(guest, Some(&none)));
        std::fs::remove_dir_all(root).unwrap();
    }

    /// Two machines share the directories of their guests. The end of a receiver
    /// on one of them takes nothing the other one listens on.
    #[test]
    fn the_end_of_a_receiver_leaves_another_machines_sockets_alone() {
        let root = tempfile::tempdir().unwrap();
        let on = |machine: &str| {
            QemuVmm::new(Layout {
                run_dir: root.path().join("shared"),
                sockets_dir: Some(root.path().join(machine)),
                ..Default::default()
            })
        };
        let (here, there) = (on("here"), on("there"));
        let guest = "projects/p1/instances/i1";
        let shared = here.layout.dir(guest);
        std::fs::create_dir_all(&shared).unwrap();
        let mut others = Vec::new();
        for name in [INCOMING_MONITOR, MIGRATE] {
            others.push(shared.join(name));
            others.push(there.layout.socket(guest, name));
        }
        let own = [INCOMING_MONITOR, MIGRATE].map(|name| here.layout.socket(guest, name));
        for vmm in [&here, &there] {
            vmm.layout.make_sockets_dir(guest).unwrap();
        }
        for socket in others.iter().chain(&own) {
            std::fs::write(socket, b"").unwrap();
        }

        here.forget_receiver_sockets(guest);

        assert!(own.iter().all(|socket| !socket.exists()));
        assert!(others.iter().all(|socket| socket.exists()), "{others:?}");
    }

    /// A kill leaves nothing for the next observation to find.
    ///
    /// `observe` reads the presence of `qmp.sock` as "a VMM was asked for
    /// here", and a socket file outlives the process that listened on it. So a
    /// kill that stopped the process and left the socket was not terminal: the
    /// agent's orphan sweep saw the guest again on the next pass, killed it
    /// again, and said so in the log — 1055 times an hour for twelve days on a
    /// live node, about a VMM that had been dead since August.
    ///
    /// The disk and the console log stay. This is a stop, not a delete, and
    /// what is removed is the one thing that is not data.
    #[tokio::test]
    async fn a_kill_takes_the_monitor_socket_with_it() {
        let run = std::env::temp_dir().join(format!("velstra-kill-{}", std::process::id()));
        let vmm = QemuVmm::new(Layout {
            run_dir: run.clone(),
            binary: "qemu-system-x86_64".to_string(),
            // The user manager, so the `systemctl stop` inside `kill` answers
            // at once. Asked of the system manager as an ordinary user it waits
            // on a polkit prompt nobody is there to answer, which is twenty-five
            // seconds of a test suite spent proving nothing.
            scope: crate::hostfs::Scope::User,
            ..Default::default()
        });
        let instance = "projects/p1/instances/orphan";
        let dir = vmm.layout.dir(instance);
        std::fs::create_dir_all(&dir).expect("a guest directory");
        // A plain file: `observe` asks whether the path exists, which is
        // exactly the mistake a dead VMM's leftovers make.
        let sockets = [MONITOR, INCOMING_MONITOR].map(|name| vmm.layout.socket(instance, name));
        for socket in &sockets {
            std::fs::write(socket, b"").expect("a stale monitor");
        }
        std::fs::write(dir.join("root.raw"), b"disk").expect("a root disk");
        std::fs::write(dir.join("console.log"), b"last words").expect("a console log");

        let killed = vmm.kill(instance).await;
        if hostfs::known_units(vmm.layout.scope, &UNIT_PREFIXES)
            .await
            .is_none()
        {
            // Nobody here can say that the VMM has ended, so nothing is taken
            // for the leftovers of one that has.
            assert!(killed.is_err() && sockets.iter().all(|socket| socket.exists()));
            let _ = std::fs::remove_dir_all(&run);
            return;
        }
        killed.expect("killing an orphan");

        assert!(
            sockets.iter().all(|socket| !socket.exists()),
            "the sockets outlived the kill, so the next pass observes the guest again"
        );
        assert!(
            dir.join("root.raw").exists() && dir.join("console.log").exists(),
            "a stop is not a delete: the disk and what it last said have to stay"
        );
        let _ = std::fs::remove_dir_all(&run);
    }
}

#[cfg(test)]
mod what_query_block_really_answers {
    /// Recorded from a live guest on 2026-08-29, holding one attached volume
    /// beside its root disk. Kept verbatim: the shape is the whole lesson.
    const ANSWER: &str = r##"[
      { "device": "virtio0",
        "qdev": "/machine/peripheral-anon/device[2]/virtio-backend",
        "type": "unknown",
        "inserted": { "node-name": "#block156",
                      "file": "/var/lib/velstra/instances/projects~p1~instances~m/root.raw" } },
      { "device": "",
        "qdev": "/machine/peripheral/projects_p1_volumes_data/virtio-backend",
        "type": "unknown",
        "inserted": { "node-name": "projects_p1_volumes_data",
                      "file": "/var/lib/velstra/pool/projects~p1~volumes~data.qcow2" } }
    ]"##;

    /// The three ways a place comes back, one per kind of pool.
    #[test]
    fn an_open_disk_is_said_with_its_place() {
        let answer: serde_json::Value = serde_json::from_str(ANSWER).unwrap();
        let open: Vec<_> = answer.as_array().unwrap().iter().collect();
        let own = std::path::Path::new("/var/lib/velstra/instances/projects~p1~instances~m");
        assert_eq!(super::open_disk(open[0], own), None, "the agent's own file");
        // What another guest boots from, and a volume this one boots from.
        let elsewhere = super::open_disk(open[0], &own.with_extension("2")).unwrap();
        assert_eq!(elsewhere.volume, None);
        assert_eq!(elsewhere.place, own.join("root.raw").to_string_lossy());
        let named = |file: &str| {
            let mut block = open[1].clone();
            block["inserted"]["file"] = file.into();
            super::open_disk(&block, own).map(|disk| {
                assert_eq!(disk.volume.as_deref(), Some("projects/p1/volumes/data"));
                disk.place
            })
        };
        for (file, place) in [
            ("/srv/pool/a.qcow2", Some("/srv/pool/a.qcow2")),
            (
                r#"json:{"driver":"raw","file":{"driver":"host_device","filename":"/dev/vg/lv"}}"#,
                Some("/dev/vg/lv"),
            ),
            (
                r#"json:{"driver":"raw","file":{"pool":"vols","image":"p~v","conf":"/etc/c","driver":"rbd","user":"u"}}"#,
                Some("rbd:vols/p~v"),
            ),
            ("json:{", None),
            (r#"json:{"driver":"null-co"}"#, None),
        ] {
            assert_eq!(named(file).as_deref(), place, "{file}");
        }
    }

    fn volumes(answer: &serde_json::Value) -> Vec<(String, String)> {
        answer
            .as_array()
            .unwrap()
            .iter()
            .filter_map(super::volume_from_block)
            .collect()
    }

    /// A block node name is state QEMU already holds for a running guest: a
    /// different digest encoding after a dependency update would orphan every
    /// long-named volume attached before it. Pin one known name.
    #[test]
    fn long_volume_block_node_names_are_pinned() {
        assert_eq!(
            super::block_node_name("projects/long-project-name/volumes/a-long-root-volume-name"),
            "v1685ba57d2d08100adda4bade1cf70"
        );
    }

    #[test]
    fn long_volume_names_keep_their_identity_with_short_block_nodes() {
        let name = "projects/long-project-name/volumes/a-long-root-volume-name";
        let id = crate::hostfs::qmp_id(name);
        let node = super::block_node_name(name);
        assert_eq!(node.len(), 31);
        assert_ne!(node, super::block_node_name(&format!("{name}-other")));
        for block in [
            serde_json::json!({"device": id, "inserted": {"node-name": node}}),
            serde_json::json!({"device": "", "qdev": format!("/machine/peripheral/{id}/virtio-backend"), "inserted": {"node-name": node}}),
        ] {
            assert_eq!(
                super::volume_from_block(&block),
                Some((name.into(), id.clone()))
            );
        }
    }

    #[test]
    fn the_id_is_in_inserted_node_name_and_not_in_qdev() {
        let answer: serde_json::Value = serde_json::from_str(ANSWER).unwrap();
        let open = volumes(&answer);
        assert_eq!(
            open,
            vec![(
                "projects/p1/volumes/data".to_string(),
                "projects_p1_volumes_data".to_string()
            )],
            "the attached volume was not recognised"
        );
    }

    #[test]
    fn the_root_disk_is_not_reported_as_a_volume() {
        // `#block156` is QEMU's own name for a node nobody named. Read as a
        // volume it would have the node report one the cell never made.
        let answer: serde_json::Value = serde_json::from_str(ANSWER).unwrap();
        assert!(
            !volumes(&answer)
                .iter()
                .any(|(v, _)| v.contains("block") || v.contains("root")),
            "the root disk was claimed as a volume"
        );
    }

    #[test]
    fn reading_qdev_instead_finds_nothing_which_is_the_bug_this_replaced() {
        let answer: serde_json::Value = serde_json::from_str(ANSWER).unwrap();
        let by_qdev: Vec<_> = answer
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|d| {
                let id = d.get("qdev").and_then(|v| v.as_str())?;
                crate::hostfs::from_qmp_id(id)
            })
            .collect();
        assert!(
            by_qdev.is_empty(),
            "if qdev parsed, this test is asserting the wrong thing"
        );
    }
}

#[cfg(test)]
mod what_this_qemu_can_actually_present {
    use super::*;

    /// What Debian 13's QEMU 10 really prints, trimmed. Recorded from the
    /// machine the outage happened on.
    const DEBIAN_13: &str = "\
Available CPUs:
  486                   (alias configured by machine type)
  486-v1
  Broadwell-IBRS        (alias of Broadwell-v3)
  Broadwell-noTSX       (alias of Broadwell-v2)
  Broadwell-v2          Intel Core Processor (Broadwell, no TSX)
  base                  base CPU model type with no features enabled
  qemu64                (alias configured by machine type)
  qemu64-v1             QEMU Virtual CPU version 2.5+
";

    /// A build that does carry them.
    const WITH_LEVELS: &str = "\
Available CPUs:
  qemu64                (alias configured by machine type)
  x86-64-v1             x86-64 baseline
  x86-64-v2             x86-64 level 2
  x86-64-v3             x86-64 level 3
  x86-64-v4             x86-64 level 4
";

    #[test]
    fn a_qemu_without_the_level_models_says_so() {
        // The whole of the outage in one assertion. The platform assumed that
        // x86_64 meant "can be baselined", the console advised one, the API took
        // it, the agent reported presenting it — and every guest started
        // afterwards died with `unable to find CPU model 'x86-64-v1'`.
        //
        // Sixty versioned models in that listing and not one `x86-64-vN`.
        assert!(!levels_listed(DEBIAN_13));
    }

    #[test]
    fn a_qemu_with_them_says_so_too() {
        assert!(levels_listed(WITH_LEVELS));
    }

    #[test]
    fn half_of_them_is_not_enough() {
        // A fleet baselined to a level half of it cannot present is the same
        // outage with extra steps — and harder to see, because the machines that
        // can present it work.
        let partial = WITH_LEVELS.replace("  x86-64-v4             x86-64 level 4\n", "");
        assert!(!levels_listed(&partial));
    }

    #[test]
    fn nothing_at_all_is_not_a_capability() {
        // A binary that could not be asked cannot be shown able. The closed
        // direction, like everywhere else a capability is claimed.
        assert!(!levels_listed(""));
    }
}

/// `query-blockstats`, added up.
///
/// Every entry, including the ones QEMU named for itself: the root disk is a
/// disk this guest is using, and leaving it out would answer "no disk traffic"
/// about a guest that does nothing but write to it. The parent-device entries
/// QEMU nests under `parent` are deliberately *not* walked — they are the same
/// bytes counted a second time at a lower layer.
///
/// A missing field is nothing rather than a refusal: this is a number for a
/// graph, and a graph with one gap is better than a pass that reported nothing
/// because one device answered oddly.
pub fn disk_traffic_of(answer: &Value) -> crate::host::DiskTraffic {
    let mut out = crate::host::DiskTraffic::default();
    let Some(devices) = answer.as_array() else {
        return out;
    };
    for device in devices {
        let Some(stats) = device.get("stats") else {
            continue;
        };
        let number = |key: &str| stats.get(key).and_then(Value::as_u64).unwrap_or(0);
        out.read_bytes = out.read_bytes.saturating_add(number("rd_bytes"));
        out.write_bytes = out.write_bytes.saturating_add(number("wr_bytes"));
        out.read_ops = out.read_ops.saturating_add(number("rd_operations"));
        out.write_ops = out.write_ops.saturating_add(number("wr_operations"));
    }
    out
}

#[cfg(test)]
mod block_stats_tests {
    use super::*;

    /// A real `query-blockstats` answer, trimmed to the fields that are read.
    /// Two devices — the root disk QEMU named for itself and a volume this
    /// platform named — and the answer is their sum.
    #[test]
    fn every_disk_a_guest_holds_is_counted_once() {
        let answer = json!([
            {
                "device": "",
                "node-name": "#block156",
                "stats": {
                    "rd_bytes": 1_048_576u64,
                    "wr_bytes": 4_194_304u64,
                    "rd_operations": 64u64,
                    "wr_operations": 128u64
                },
                // The same bytes again, one layer down. Walking this would
                // double every number.
                "parent": {
                    "stats": {
                        "rd_bytes": 1_048_576u64,
                        "wr_bytes": 4_194_304u64,
                        "rd_operations": 64u64,
                        "wr_operations": 128u64
                    }
                }
            },
            {
                "device": "",
                "node-name": "projects_p1_volumes_data",
                "stats": {
                    "rd_bytes": 2_000u64,
                    "wr_bytes": 3_000u64,
                    "rd_operations": 2u64,
                    "wr_operations": 3u64
                }
            }
        ]);
        let seen = disk_traffic_of(&answer);
        assert_eq!(seen.read_bytes, 1_050_576);
        assert_eq!(seen.write_bytes, 4_197_304);
        assert_eq!(seen.read_ops, 66);
        assert_eq!(seen.write_ops, 131);
    }

    /// An answer that is not a list, or a device with no stats, is nothing
    /// rather than a panic: this is a number for a graph.
    #[test]
    fn an_odd_answer_reads_as_nothing() {
        assert_eq!(
            disk_traffic_of(&json!({"error": "no"})),
            crate::host::DiskTraffic::default()
        );
        assert_eq!(
            disk_traffic_of(&json!([{"device": "x"}])),
            crate::host::DiskTraffic::default()
        );
    }
}
