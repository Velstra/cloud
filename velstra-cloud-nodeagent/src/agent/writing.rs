//! What a node says, and to whom.
//!
//! Two things live here, and they are the same thing seen twice: the status a
//! node writes about the objects it holds, and the status it writes about
//! itself. Both go through the store's ownership gate, and both treat a refusal
//! as information rather than as an error to swallow — a node that is not
//! allowed to report is a node whose objects are quietly going stale, and that
//! has to be visible.

use std::{collections::BTreeMap, sync::atomic::Ordering};

use serde::{Serialize, de::DeserializeOwned};
use velstra_cloud_model::{
    meta::{Condition, ConditionStatus, set_condition},
    resources::{Assigned, Instance, Observed, Port, Resource},
};
use velstra_cloud_store::{StoreError, TypedStore, typed::TypedError};

use super::{Agent, Pass, known::CELL_READ, reading::CellView};
use crate::{
    clock::{self, Moment},
    guests,
    host::HostState,
    progress,
};

impl Agent {
    // ---- the node's own object ------------------------------------------

    /// Which directory the guests are in, for a node that says that it shares it. Asked
    /// every time, because the storage may come off.
    async fn shared_state_id(&self, is_shared: bool) -> String {
        if !is_shared {
            return String::new();
        }
        self.vmm.state_dir_id().await.unwrap_or_else(|e| {
            tracing::warn!(error = %e, "no guest can be moved from here or to here for now");
            String::new()
        })
    }

    /// Report capacity and a heartbeat on this node's own object.
    ///
    /// `allocated` is counted from the instances this node holds rather than
    /// tracked as a running total, for the same reason quota is counted: a
    /// total that is incremented and decremented drifts, and a count of what
    /// exists cannot.
    ///
    /// A node is its own owner: [`NodeStatus::self_owned`] returns `true`, and
    /// the typed store treats a self-owned object as owned by the id in its own
    /// name (see `velstra-cloud-store` `typed.rs`), so
    /// [`velstra_cloud_model::access::judge`] permits this agent's write to its
    /// own node object. Nothing assigns a hypervisor to a hypervisor.
    ///
    /// How this write is judged depends on the mode. In the direct-store default
    /// the writer identity is **self-declared** and the agent holds a cell
    /// operator token — a trust limit, not a boundary. In `--api` mode the report
    /// goes through [`crate::sink::StatusSink`] as this node's own token, and the
    /// API authenticates it and refuses anything that is not this node's. See
    /// `docs/rest-contract.md`, "Node agents, and the two ways they write".
    pub(super) async fn node_pass(
        &self,
        mine: &[&Instance],
        cell: &CellView,
        host: &HostState,
        pass: &mut Pass,
    ) {
        progress::step("reporting on this node");
        let stored = match self.own_node().await {
            Ok(Some(node)) => node,
            // A node that was never registered is not this agent's to invent.
            Ok(None) => return,
            Err(e) => {
                tracing::error!(error = %e, "could not read this node's own object");
                pass.failures += 1;
                return;
            }
        };
        let capacity = match self.vmm.capacity().await {
            Ok(capacity) => capacity,
            Err(e) => {
                tracing::error!(error = %e, "could not read this machine's capacity");
                pass.failures += 1;
                return;
            }
        };

        let allocated = super::room::taken(cell, &self.config.node, host, mine);

        // Remembered while this agent can still read anything. The moment
        // fencing matters is the moment it cannot, so a deadline it would have
        // to fetch is a deadline it will never get.
        self.look_back(Ok(Some(&stored)));

        // The heartbeat moves only when it is old enough to matter.
        //
        // It used to move on every pass — and a pass is woken by watch events,
        // including the event this very write produces. The agent woke on its
        // own echo, ran a pass, wrote a fresh heartbeat, woke again: eight
        // store writes a second on an idle two-node cell, which is the traffic
        // that filled etcd's quota and took the control plane down. Found by
        // watching the store, not the code.
        //
        // Ten seconds is far below anything that reads it: fencing deadlines
        // are minutes, the console prints ages in seconds. When anything
        // *else* in the status changed, the report carries a fresh heartbeat
        // with it for free.
        //
        // Also when the stored one is from the future: this clock was put back.
        let sent = Moment::now();
        let now = clock::time_of_day();
        let heartbeat_due = now.0.abs_diff(stored.status.last_heartbeat.0) >= 10_000;

        let mut next = stored.clone();
        next.status.observed_generation = stored.meta.generation;
        next.status.capacity = capacity;
        // Free-memory readings jitter by a few MiB between any two looks at
        // /proc, and on a machine that also runs the control plane they never
        // repeat — so "did anything change" was answered yes on every pass,
        // and the equality skip below never fired. They are telemetry, not
        // facts a controller acts on to the MiB: a movement smaller than this
        // carries the stored figure forward and lets the heartbeat cadence
        // publish the fresh one.
        const MIB_WORTH_REPORTING: u64 = 256;
        if !heartbeat_due {
            let close = |a: u64, b: u64| a.abs_diff(b) < MIB_WORTH_REPORTING;
            if close(
                next.status.capacity.memory_mib,
                stored.status.capacity.memory_mib,
            ) {
                next.status.capacity.memory_mib = stored.status.capacity.memory_mib;
            }
            if next.status.capacity.numa_free_mib.len()
                == stored.status.capacity.numa_free_mib.len()
                && next
                    .status
                    .capacity
                    .numa_free_mib
                    .iter()
                    .zip(&stored.status.capacity.numa_free_mib)
                    .all(|(a, b)| close(*a, *b))
            {
                next.status.capacity.numa_free_mib = stored.status.capacity.numa_free_mib.clone();
            }
        }
        next.status.allocated = allocated;
        next.status.agent_version = self.config.agent_version.clone();
        next.status.console_endpoint = self.config.console_endpoint.clone();
        // Reported like everything else about this machine, so a controller
        // deciding whether a guest can move reads a fact rather than a
        // configuration file it has no access to.
        next.status.shared_state =
            self.config.shared_state && self.returned.may_say_that_it_shares();
        next.status.shared_state_id = self.shared_state_id(next.status.shared_state).await;
        next.status.local_migration_targets = self
            .config
            .disk_transfer
            .as_ref()
            .map(|c| c.peers.keys().cloned().collect())
            .unwrap_or_default();
        next.status.last_heartbeat = if heartbeat_due {
            now
        } else {
            stored.status.last_heartbeat
        };
        // What this machine holds, so that anybody who needs to know which
        // nodes have an image can work it out from these reports rather than
        // from a shared list every node would have to write into.
        next.status.images = host.images.iter().cloned().collect();
        next.status.vmm = self.vmm.vmm_name().to_string();
        next.status.hypervisor = host.hypervisor.clone();
        // What carries this node's guests' traffic. `local-network` rather
        // than `tap` when this node also holds the segments' gateways: from a
        // guest's point of view those are two different machines, and only one
        // of them is a way out.
        next.status.console_tls = self.config.console_tls;
        // What this node is answering for right now, read off the listeners it
        // is actually holding rather than off the plan it made — the same rule
        // every other field here follows.
        next.status.balancers = {
            let held = self.balancing.lock().expect("the map is never poisoned");
            let mut names: Vec<String> =
                held.values().map(|r| r.service.balancer.clone()).collect();
            names.sort();
            names.dedup();
            names
        };
        next.status.datapath = match self.datapath.datapath_name() {
            "tap" if self.localnet.is_some() => {
                velstra_cloud_model::reconcile::LOCAL_NETWORK_DATAPATH.to_string()
            }
            other => other.to_string(),
        };
        next.status.host_networks = self.networks_seen();
        next.status.old_disks = self.old_disks_seen();
        next.status.reached_at = self.config.reached_at.clone();
        next.status.fetching = host.fetching.iter().cloned().collect();
        // The disks this machine has, and what each is doing. Reported for the
        // same reason the images are: nobody else can see them, and the console
        // offers them for a Ceph OSD from this list. Which of them may be
        // *chosen* is `ceph::may_consume`, never this list on its own — the list
        // says what is there and the rule says what is safe.
        next.status.devices = host.devices.clone();
        next.status.ceph = host.ceph.clone();
        // What this machine's processor is, and what it presents. The
        // baseline was already applied by `Agent::present_baseline`, in one
        // place, so this and every guest's recorded CPU cannot disagree.
        next.status.cpu = host.cpu.clone();
        // The hardware this machine has, with this node's guests already
        // marked on it by `hardware`.
        next.status.pci_devices = host.pci_devices.clone();
        next.status.installed = host.installed.clone();
        // What this machine is wanted to run, when that is not what it runs:
        // fetched, verified and applied by the machine itself, and reported
        // as it goes. See `update`.
        if let Some(condition) = self.updater.consider(
            stored.spec.wanted.as_ref(),
            &host.installed,
            self.cell.clone(),
            stored.meta.generation,
        ) {
            set_condition(&mut next.status.conditions, condition);
        }
        set_condition(
            &mut next.status.conditions,
            Condition::new(
                "Ready",
                ConditionStatus::True,
                "Ready",
                "the agent is running and answering",
                stored.meta.generation,
            ),
        );

        self.say_what_cannot_be_read(&mut next);
        self.returned.say(&mut next);
        self.returned.say_whether_they_can_be_ended(&mut next);
        self.say_what_is_not_filtered(&mut next);
        cell.misplaced.say_on_node(&mut next);

        // Beside `Ready` and not instead of it: this agent is answering and the
        // guests it has keep running, and `Ready` is what recovery reads before
        // it moves them somewhere else.
        let (status, reason, message) = match self.vmm.refuses_to_start().await {
            None => (
                ConditionStatus::True,
                "Supported",
                "this node's hypervisor may start guests".to_string(),
            ),
            Some(why) => (ConditionStatus::False, "HypervisorRefused", why),
        };
        set_condition(
            &mut next.status.conditions,
            Condition::new(
                velstra_cloud_model::resources::GUESTS_CAN_START,
                status,
                reason,
                &message,
                stored.meta.generation,
            ),
        );

        // Nothing changed, nothing written — through either door. The direct
        // store path had this via `reporting::report`; the sink path posted
        // every pass regardless, and an unconditional write per pass is half
        // of the echo loop the heartbeat note above describes.
        if next.status == stored.status {
            return;
        }
        // `--api`: the report goes through the API as this node's own token; the
        // once-only warning below is the same one, moved onto the sink's refusal.
        if let Some(sink) = &self.sink {
            use crate::sink::SinkOutcome;
            let value = serde_json::to_value(&next).expect("a node always serialises");
            match sink.write_status("nodes", &value, &self.writer).await {
                SinkOutcome::Wrote => {
                    pass.reports += 1;
                    self.heard(&next, heartbeat_due.then_some(sent));
                }
                SinkOutcome::Conflict => pass.conflicts += 1,
                SinkOutcome::Refused(_) => {
                    pass.refused += 1;
                    self.warn_about_node_once();
                }
                SinkOutcome::Failed(why) => {
                    tracing::warn!(error = %why, "could not report this node's status");
                    pass.failures += 1;
                }
            }
            return;
        }
        if let Err(e) = self.nodes.update(&next, &self.writer).await {
            match e {
                TypedError::Store(StoreError::Conflict { .. }) => pass.conflicts += 1,
                TypedError::Refused(_) => {
                    pass.refused += 1;
                    self.warn_about_node_once();
                }
                other => {
                    tracing::warn!(error = %other, "could not report this node's status");
                    pass.failures += 1;
                }
            }
        } else {
            pass.reports += 1;
            // The watchdog's only input. Set where the write actually
            // succeeded rather than where it was attempted: an agent that is
            // shouting into a dead store has *not* reported, and treating the
            // attempt as success is how a partitioned node keeps its guests
            // running past the moment somebody else is told they stopped.
            self.heard(&next, heartbeat_due.then_some(sent));
        }
    }

    /// Note that this agent was heard from, and as of when: just before the
    /// heartbeat was sent that the store has now taken, and not at the moment it
    /// answered.
    ///
    /// The control plane waits from the time in that heartbeat before it lets a
    /// guest be started elsewhere (see [`velstra_cloud_model::ha`]). Counted from
    /// any later moment, the node's deadline would come after the one the cell
    /// counts. `None` for a report that has left the heartbeat as it was.
    pub(super) fn heard(&self, node: &velstra_cloud_model::resources::Node, sent: Option<Moment>) {
        if let Some(sent) = sent {
            self.lease.heard_at(sent);
        }
        self.returned.was_heard(node.status.last_heartbeat, sent);
        let is_shared = node.status.shared_state || self.config.shared_state;
        self.returned.has_said_whether_it_shares(is_shared);
    }

    /// Warn, once per process, that this node cannot write its own status — a
    /// disagreement about who this node is that would otherwise repeat every
    /// resync and bury everything else.
    fn warn_about_node_once(&self) {
        if !self.warned_about_node.swap(true, Ordering::Relaxed) {
            tracing::warn!(
                node = %self.config.node,
                "this node may not write its own status; the scheduler is reading \
                 stale capacity and no heartbeat is arriving"
            );
        }
    }

    /// This node's own object, read from wherever this agent reads the cell.
    ///
    /// Through the store directly in the default mode, and through the API in
    /// `--api` mode — where a keyed store read would hit an empty local store and
    /// this node would look unregistered to itself. The API hands a node the
    /// whole node list (it reads it for Ceph anyway), so its own object is in
    /// there; a linear scan for one's own name is cheap and happens once a pass.
    pub(super) async fn own_node(
        &self,
    ) -> crate::host::Result<Option<velstra_cloud_model::resources::Node>> {
        if self.sink.is_some() {
            // Its own object, by name. Listing the cell to find one row in it is
            // a read of every machine, on every pass, by every machine — and it
            // is the *wrong* read as well as an expensive one: what this agent
            // is entitled to is its own node, and asking for the collection made
            // the entitlement depend on a collection-wide rule.
            return self.cell.node(&self.config.node).await;
        }
        let name = format!("nodes/{}", self.config.node);
        self.nodes
            .get(&name)
            .await
            .map_err(|e| crate::host::HostError::failed(e.to_string()))
    }

    // ---- what this node tells its guests ----------------------------------

    /// Rebuild what the metadata service and the DHCP responder answer from.
    ///
    /// Built fresh from the objects this node holds, so an address that moved
    /// away stops resolving here on the same pass. An entry that outlived its
    /// guest would hand the next tenant of that address somebody else's keys.
    ///
    /// From what this pass read, and nothing asked for again: a second read
    /// would be a second chance to fail.
    pub(super) fn refresh_guests(
        &self,
        mine: &[&Instance],
        taps: &BTreeMap<String, String>,
        cell: &CellView,
    ) {
        let ports = &cell.ports;
        // The public addresses this node's ports hold: a routed address is
        // configured *by the guest*, and this is where a guest is told what it
        // has.
        let public = guests::public_addresses(&cell.floating(), self.delivers_public());
        // A port the local datapath refused a segment is not a wire this node
        // answers on. Left in, its address would be one the tenant already on
        // that range also holds, and two guests on one address is answered
        // for neither — so the guest already here would lose its metadata to
        // the one that was turned away. A segment left standing is still a
        // wire, and is answered exactly as it was.
        let refused: std::collections::BTreeSet<String> = self
            .range_in_use
            .lock()
            .expect("the map is never poisoned")
            .iter()
            .filter(|(_, in_use)| !in_use.standing)
            .map(|(port, _)| port.clone())
            .collect();
        let carried: BTreeMap<String, Port>;
        let ports = if refused.is_empty() {
            ports
        } else {
            carried = ports
                .iter()
                .filter(|(name, _)| !refused.contains(name.as_str()))
                .map(|(name, port)| (name.clone(), port.clone()))
                .collect();
            &carried
        };
        let mut guests = guests::derive(
            mine,
            ports,
            &cell.subnets,
            &cell.network_objects,
            taps,
            &public,
        );
        let gateways = self.localnet.as_ref().map(|l| l.gateways_in_force());
        let gateways = gateways.unwrap_or_default();
        for nic in guests.iter_mut().flat_map(|g| &mut g.interfaces) {
            nic.gateway_until_then = gateways.get(&nic.subnet).copied();
        }
        self.guests.replace(guests);
    }

    /// Put on the node whether it can read the cell — once there was a time it
    /// could not, and from then on both ways.
    pub(super) fn say_what_cannot_be_read(&self, node: &mut velstra_cloud_model::resources::Node) {
        let generation = node.meta.generation;
        let said_before = node.status.conditions.iter().any(|c| c.kind == CELL_READ);
        let condition = match self.known.reads.trouble(generation) {
            Some(trouble) => trouble,
            None if said_before => Condition::new(
                CELL_READ,
                ConditionStatus::True,
                "Answered",
                "this node can read the cell",
                generation,
            ),
            None => return,
        };
        set_condition(&mut node.status.conditions, condition);
    }

    // ---- writing ---------------------------------------------------------

    /// Report the observed status. See [`crate::reporting::report`].
    ///
    /// In `--api` mode the write goes through the sink — the API, as this node's
    /// own token — instead of the store; the two are the same report with the
    /// ownership rule enforced in a different place. An unchanged status writes
    /// nothing either way, which is what keeps a converged agent quiet.
    pub(super) async fn report<S, T>(
        &self,
        store: &TypedStore<S, T>,
        stored: &Resource<S, T>,
        next: Resource<S, T>,
        pass: &mut Pass,
    ) where
        S: Serialize + DeserializeOwned + PartialEq + Assigned + Send + Sync,
        T: Serialize + DeserializeOwned + PartialEq + Observed + Send + Sync,
    {
        if self.sink.is_some() {
            if next.status == stored.status {
                return;
            }
            self.write_through_sink(store.kind(), &next, pass).await;
            return;
        }
        crate::reporting::report(store, None, stored, next, &self.writer, pass).await;
    }

    /// Say "this is mine now". See [`crate::reporting::claim`].
    pub(super) async fn claim<S, T>(
        &self,
        store: &TypedStore<S, T>,
        stored: &Resource<S, T>,
        take_ownership: impl FnOnce(&mut T),
        pass: &mut Pass,
    ) where
        S: Serialize + DeserializeOwned + PartialEq + Clone + Assigned + Send + Sync,
        T: Serialize + DeserializeOwned + PartialEq + Observed + Clone + Send + Sync,
    {
        if self.sink.is_some() {
            let mut next = stored.clone();
            take_ownership(&mut next.status);
            self.write_through_sink(store.kind(), &next, pass).await;
            return;
        }
        crate::reporting::claim(store, None, stored, take_ownership, &self.writer, pass).await;
    }

    /// Send one report through the sink and count what the far end made of it.
    ///
    /// The mapping from [`crate::sink::SinkOutcome`] to the pass counters is the
    /// same one [`crate::reporting::report`] applies to a direct-store write, so
    /// a `--api` agent and a direct one report the same shape of pass — a refusal
    /// is a refusal whichever wrote it.
    pub(super) async fn write_through_sink<S, T>(
        &self,
        kind: &str,
        next: &Resource<S, T>,
        pass: &mut Pass,
    ) where
        S: Serialize,
        T: Serialize,
    {
        use crate::sink::SinkOutcome;
        let Some(sink) = &self.sink else {
            return;
        };
        let value = serde_json::to_value(next).expect("a resource always serialises");
        match sink.write_status(kind, &value, &self.writer).await {
            SinkOutcome::Wrote => pass.reports += 1,
            SinkOutcome::Conflict => pass.conflicts += 1,
            SinkOutcome::Refused(why) => {
                tracing::warn!(%kind, %why, "the API refused this agent's report");
                pass.refused += 1;
            }
            SinkOutcome::Failed(why) => {
                tracing::warn!(%kind, %why, "could not report status through the API");
                pass.failures += 1;
            }
        }
    }
}
