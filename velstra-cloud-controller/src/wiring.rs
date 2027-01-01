//! Every controller a cell runs, wired once.
//!
//! Two processes start the controllers: the controller binary, behind a leader
//! election, and the development cell, in-process beside the API and a fake
//! node. They used to wire them separately, and the two lists drifted: the dev
//! cell ran seven of twenty, so a maintenance window drained nothing, a
//! migration never moved, and the seeded network sat "unreported" for ever —
//! on the path that is supposed to be how somebody first meets the platform.
//!
//! [`every_controller`] is the one list. Each entry is a named future that runs
//! that controller's reconcile loop for as long as `loops.leader` says so; the
//! caller spawns them however it likes — a `JoinSet` behind an election, or
//! plain `tokio::spawn` with a leader that is always true.

use std::{future::Future, pin::Pin, sync::Arc};

use tokio::sync::watch;
use tracing::{error, warn};
use velstra_cloud_model::{
    ceph::{CephClusterSpec, CephClusterStatus},
    loadbalancer::{LoadBalancerSpec, LoadBalancerStatus},
    meta::Timestamp,
    migration::{MigrationSpec, MigrationStatus},
    resources::{
        AttachmentSpec, AttachmentStatus, FloatingIpSpec, FloatingIpStatus, InstanceSpec,
        InstanceStatus, NetworkSpec, NetworkStatus, NodeSpec, NodeStatus, OperationSpec,
        OperationStatus, PoolSpec, PoolStatus, PortSpec, PortStatus, ProjectSpec, ProjectStatus,
        RouterSpec, RouterStatus, SnapshotSpec, SnapshotStatus, SubnetSpec, SubnetStatus,
        VolumeSpec, VolumeStatus,
    },
};
use velstra_cloud_store::{Cached, Store, TypedStore, prefix_for};

use crate::{
    LoopConfig, Metrics, address::AddressController, attachment::AttachmentController,
    backup::BackupController, ceph::CephController, disk::DiskController, drift,
    floating_ip::FloatingIpController, instance::InstanceController,
    load_balancer::LoadBalancerController, migration::MigrationController,
    network::NetworkController, operations::OperationsController, port::PortController,
    quota::QuotaController, router::RouterController, run_when_leading, scheduler::Scheduler,
    snapshot::SnapshotController, status::StatusWriter, volume::VolumeController,
};

const ALERT_SCAN_COMPLETE: &str = "alert_drift_scan_complete";

/// Missing observations cannot establish recovery. Keep the previous complete
/// notification state until every scanned collection can be observed again.
fn complete_alert_scan<E: std::fmt::Display>(
    scans: impl IntoIterator<Item = Result<drift::Scanned, E>>,
    metrics: &Metrics,
) -> Option<drift::Scanned> {
    let mut complete = true;
    let mut all = drift::Scanned::default();
    for scan in scans {
        match scan {
            Ok(found) => {
                all.divergent.extend(found.divergent);
                all.unreadable.extend(found.unreadable);
            }
            Err(error) => {
                complete = false;
                error!(%error, "drift scan failed; retaining the previous complete alert state");
            }
        }
    }
    metrics.set(ALERT_SCAN_COMPLETE, &[], if complete { 1.0 } else { 0.0 });
    complete.then_some(all)
}

/// The cell the controllers work for.
pub struct Cell {
    pub store: Arc<dyn Store>,
    pub region: String,
    pub cell: String,
    /// The fabric's northbound endpoint, when this cell has one; the network,
    /// router, floating-IP and load-balancer controllers program it.
    pub fabric: Option<String>,
    /// Where releases are kept on this machine: what the release controller
    /// fetches into, and what the API beside it serves from.
    pub releases_dir: std::path::PathBuf,
    /// The node this control plane is, if it was told. A rollout does it
    /// last, because the controller's own reboot ends the pass.
    pub node: Option<String>,
    /// How the images of the cell are read, to verify them.
    pub images: crate::image::HttpVerifier,
}

/// How every loop runs: its pacing, where its numbers go, when it stops, and
/// whether this process is the one that should be acting at all.
pub struct Loops {
    pub config: LoopConfig,
    pub metrics: Metrics,
    pub shutdown: watch::Receiver<bool>,
    pub leader: watch::Receiver<bool>,
    /// Who is told when the cell is not doing its job, and at what thresholds.
    /// The default tells nobody and still moves the gauge.
    pub alerts: crate::alerts::Config,
}

impl Loops {
    /// Loops for a process with no election in front of it: it leads
    /// unconditionally, which is what a single-process cell wants.
    pub fn unelected(
        config: LoopConfig,
        metrics: Metrics,
        shutdown: watch::Receiver<bool>,
    ) -> Self {
        let (always, leader) = watch::channel(true);
        // The sender is kept alive for the life of the process; dropping it
        // would close the channel and every loop would read "not leading".
        std::mem::forget(always);
        Self {
            config,
            metrics,
            shutdown,
            leader,
            alerts: crate::alerts::Config::default(),
        }
    }
}

/// One controller's loop, ready to be spawned.
pub type Loop = Pin<Box<dyn Future<Output = ()> + Send + 'static>>;

/// Every controller the cell runs, by name, as a future each.
///
/// The image-source loop is the one that can be missing: it needs an HTTPS
/// client, and a process without one says so rather than failing to start.
pub fn every_controller(cell: &Cell, loops: &Loops) -> Vec<(&'static str, Loop)> {
    let store = cell.store.clone();
    let id = cell.cell.as_str();
    let config = loops.config;
    let metrics = loops.metrics.clone();

    let instances: TypedStore<InstanceSpec, InstanceStatus> =
        TypedStore::new(store.clone(), id, "instances");
    let nodes: TypedStore<NodeSpec, NodeStatus> = TypedStore::new(store.clone(), id, "nodes");
    let ceph_clusters: TypedStore<CephClusterSpec, CephClusterStatus> =
        TypedStore::new(store.clone(), id, "ceph-clusters");
    let volumes: TypedStore<VolumeSpec, VolumeStatus> =
        TypedStore::new(store.clone(), id, "volumes");
    let attachments: TypedStore<AttachmentSpec, AttachmentStatus> =
        TypedStore::new(store.clone(), id, "attachments");
    let projects: TypedStore<ProjectSpec, ProjectStatus> =
        TypedStore::new(store.clone(), id, "projects");
    let operations: TypedStore<OperationSpec, OperationStatus> =
        TypedStore::new(store.clone(), id, "operations");
    let migrations: TypedStore<MigrationSpec, MigrationStatus> =
        TypedStore::new(store.clone(), id, "migrations");
    let device_classes: TypedStore<
        velstra_cloud_model::pci::DeviceClassSpec,
        velstra_cloud_model::resources::DeviceClassStatus,
    > = TypedStore::new(store.clone(), id, "device-classes");
    let maintenance_windows: TypedStore<
        velstra_cloud_model::maintenance::MaintenanceWindowSpec,
        velstra_cloud_model::maintenance::MaintenanceWindowStatus,
    > = TypedStore::new(store.clone(), id, "maintenance-windows");
    let snapshots: TypedStore<SnapshotSpec, SnapshotStatus> =
        TypedStore::new(store.clone(), id, "snapshots");
    let backups: TypedStore<
        velstra_cloud_model::backup::BackupSpec,
        velstra_cloud_model::backup::BackupStatus,
    > = TypedStore::new(store.clone(), id, "backups");
    let backup_schedules: TypedStore<
        velstra_cloud_model::backup::BackupScheduleSpec,
        velstra_cloud_model::backup::BackupScheduleStatus,
    > = TypedStore::new(store.clone(), id, "backup-schedules");
    let ports: TypedStore<PortSpec, PortStatus> = TypedStore::new(store.clone(), id, "ports");
    let subnets: TypedStore<SubnetSpec, SubnetStatus> =
        TypedStore::new(store.clone(), id, "subnets");
    let networks: TypedStore<NetworkSpec, NetworkStatus> =
        TypedStore::new(store.clone(), id, "networks");
    let routers: TypedStore<RouterSpec, RouterStatus> =
        TypedStore::new(store.clone(), id, "routers");
    let floating_ips: TypedStore<FloatingIpSpec, FloatingIpStatus> =
        TypedStore::new(store.clone(), id, "floatingips");
    let load_balancers: TypedStore<LoadBalancerSpec, LoadBalancerStatus> =
        TypedStore::new(store.clone(), id, "load-balancers");

    let mut out: Vec<(&'static str, Loop)> = Vec::new();
    // One shape for every loop: the reconciler, the collection it watches, and
    // the process-wide plumbing.
    macro_rules! spawn {
        ($name:literal, $reconciler:expr, $watched:expr) => {
            out.push((
                $name,
                Box::pin(run_when_leading(
                    Arc::new($reconciler),
                    $watched,
                    store.clone(),
                    config,
                    metrics.clone(),
                    loops.shutdown.clone(),
                    loops.leader.clone(),
                )),
            ));
        };
    }

    spawn!(
        "scheduler",
        Scheduler::new(
            instances.clone(),
            nodes.clone(),
            StatusWriter::new(store.clone(), id, "instances", "scheduler"),
            id,
        )
        .with_device_classes(device_classes.clone())
        .with_maintenance(maintenance_windows.clone()),
        instances.clone()
    );
    spawn!(
        "address",
        AddressController::new(
            ports.clone(),
            subnets.clone(),
            floating_ips.clone(),
            load_balancers.clone(),
            StatusWriter::new(store.clone(), id, "ports", "address"),
            id,
        ),
        ports.clone()
    );
    spawn!(
        "port",
        PortController::new(
            ports.clone(),
            Cached::start(
                instances.clone(),
                store.clone(),
                prefix_for(id, "instances")
            ),
            instances.clone(),
            id,
        ),
        ports.clone()
    );
    spawn!(
        "instance",
        InstanceController::new(instances.clone()),
        instances.clone()
    );
    spawn!(
        "disk",
        DiskController::new(attachments.clone(), instances.clone()).with_nodes(nodes.clone()),
        instances.clone()
    );
    let pools: TypedStore<PoolSpec, PoolStatus> = TypedStore::new(store.clone(), id, "pools");
    spawn!(
        "attachment",
        AttachmentController::new(attachments.clone(), volumes.clone())
            .with_pools(pools.clone())
            .with_guests(instances.clone(), nodes.clone())
            .with_operations(
                operations.clone(),
                StatusWriter::new(store.clone(), id, "operations", "attachment"),
            ),
        attachments.clone()
    );
    spawn!(
        "quota",
        QuotaController::new(
            Cached::start(
                instances.clone(),
                store.clone(),
                prefix_for(id, "instances")
            ),
            Cached::start(volumes.clone(), store.clone(), prefix_for(id, "volumes")),
            Cached::start(
                floating_ips.clone(),
                store.clone(),
                prefix_for(id, "floatingips"),
            ),
            Cached::start(
                load_balancers.clone(),
                store.clone(),
                prefix_for(id, "load-balancers"),
            ),
            Cached::start(
                TypedStore::new(store.clone(), id, "snapshots"),
                store.clone(),
                prefix_for(id, "snapshots"),
            ),
            Cached::start(
                TypedStore::new(store.clone(), id, "backups"),
                store.clone(),
                prefix_for(id, "backups"),
            ),
            StatusWriter::new(store.clone(), id, "projects", "quota"),
            id,
        )
        .recording_usage(store.clone()),
        projects.clone()
    );
    match crate::imagesource::OverHttps::new() {
        Ok(fetch) => {
            spawn!(
                "image-source",
                crate::imagesource::ImageSourceController::new(
                    TypedStore::new(store.clone(), id, "images"),
                    TypedStore::new(store.clone(), id, "instances"),
                    TypedStore::new(store.clone(), id, "volumes"),
                    StatusWriter::new(store.clone(), id, "image-sources", "images"),
                    Arc::new(fetch),
                    &cell.region,
                    id,
                ),
                TypedStore::new(store.clone(), id, "image-sources")
            );
        }
        Err(why) => warn!(
            error = %why,
            "no image-source loop: this cell will not rotate images by itself"
        ),
    }
    spawn!(
        "image",
        crate::image::ImageController::new(
            StatusWriter::new(store.clone(), id, "images", "image-verifier"),
            Arc::new(cell.images.clone()),
            TypedStore::new(store.clone(), id, "captures"),
            TypedStore::new(store.clone(), id, "backup-targets"),
        ),
        TypedStore::new(store.clone(), id, "images")
    );
    spawn!(
        "operations",
        OperationsController::new(
            store.clone(),
            StatusWriter::new(store.clone(), id, "operations", "operations"),
            id,
        ),
        operations.clone()
    );
    spawn!(
        "migration",
        MigrationController::new(instances.clone(), migrations.clone(), nodes.clone(), id),
        migrations.clone()
    );
    spawn!(
        "volume",
        VolumeController::new(volumes.clone(), snapshots.clone(), id),
        volumes.clone()
    );
    spawn!(
        "network",
        NetworkController::new(store.clone(), id, subnets.clone(), cell.fabric.clone()),
        networks.clone()
    );
    spawn!(
        "router",
        RouterController::new(store.clone(), id, networks.clone(), cell.fabric.clone()),
        routers.clone()
    );
    spawn!(
        "ceph",
        CephController::new(store.clone(), id, nodes.clone()),
        ceph_clusters.clone()
    );
    spawn!(
        "floating-ip",
        FloatingIpController::new(
            store.clone(),
            id,
            floating_ips.clone(),
            subnets.clone(),
            ports.clone(),
            load_balancers.clone(),
            cell.fabric.clone(),
        ),
        floating_ips.clone()
    );
    spawn!(
        "load-balancer",
        LoadBalancerController::new(
            store.clone(),
            id,
            load_balancers.clone(),
            networks.clone(),
            subnets.clone(),
            ports.clone(),
            nodes.clone(),
            floating_ips.clone(),
            cell.fabric.clone(),
        ),
        load_balancers.clone()
    );
    spawn!(
        "snapshot",
        SnapshotController::new(snapshots.clone()),
        snapshots.clone()
    );
    // The guard on a backup's bytes. Without it, expiring a record left the
    // file on the target for ever.
    spawn!(
        "backup",
        BackupController::new(backups.clone()),
        backups.clone()
    );
    spawn!(
        "snapshot-schedule",
        crate::snapshot_schedule::SnapshotScheduleController::new(
            snapshots.clone(),
            volumes.clone(),
            StatusWriter::new(store.clone(), id, "snapshot-schedules", "snapshot-schedule")
        ),
        TypedStore::new(store.clone(), id, "snapshot-schedules")
    );
    // Unanswered announcements, retired so the list an operator reads is what
    // is actually waiting for them. It writes down what the clock already
    // decided; the claim door does its own arithmetic and does not consult
    // this phase. See `enrollment`.
    spawn!(
        "enrollment",
        crate::enrollment::EnrollmentController::new(
            TypedStore::new(store.clone(), id, "enrollments"),
            nodes.clone(),
        ),
        TypedStore::new(store.clone(), id, "enrollments")
    );
    // Releases: the channel read, the files brought here and verified. Over
    // an HTTP client of its own, plus `file://` for a directory somebody
    // carried in.
    match crate::release::OverHttp::new() {
        Ok(fetch) => {
            spawn!(
                "release",
                crate::release::ReleaseController::new(
                    StatusWriter::new(store.clone(), id, "releases", "release"),
                    Arc::new(fetch),
                    cell.releases_dir.clone(),
                ),
                TypedStore::new(store.clone(), id, "releases")
            );
        }
        Err(why) => warn!(%why, "no HTTP client, so no release is fetched on this cell"),
    }
    // Rollouts: the plan is the model's; this walks the nodes as it says.
    spawn!(
        "rollout",
        crate::rollout::RolloutController::new(
            nodes.clone(),
            instances.clone(),
            TypedStore::new(store.clone(), id, "releases"),
            StatusWriter::new(store.clone(), id, "rollouts", "rollout"),
            cell.node.clone(),
            id,
        ),
        TypedStore::new(store.clone(), id, "rollouts")
    );
    spawn!(
        "capture",
        crate::capture::CaptureController::new(
            TypedStore::new(store.clone(), id, "images"),
            TypedStore::new(store.clone(), id, "backup-targets"),
        ),
        TypedStore::new(store.clone(), id, "captures")
    );
    spawn!(
        "evacuation",
        crate::evacuation::EvacuationController::new(
            instances.clone(),
            nodes.clone(),
            migrations.clone(),
        )
        .with_maintenance(maintenance_windows.clone()),
        nodes.clone()
    );
    spawn!(
        "recovery",
        crate::recovery::RecoveryController::new(
            instances.clone(),
            nodes.clone(),
            migrations.clone(),
        ),
        instances.clone()
    );
    spawn!(
        "backup-schedule",
        crate::backup_schedule::BackupScheduleController::new(
            backups.clone(),
            volumes.clone(),
            StatusWriter::new(store.clone(), id, "backup-schedules", "backup-schedule")
        ),
        backup_schedules.clone()
    );

    // Not a reconciler: the drift scan reads every collection on a timer and
    // publishes how far behind each one is — and, on the same pass, the alerts
    // are judged over what it found plus the machines, pools and projects.
    // One pass, because "what is stuck" is a question the scan has just
    // answered and asking the store twice would be two answers.
    let scan_metrics = metrics.clone();
    let mut scan_shutdown = loops.shutdown.clone();
    let mut leading = loops.leader.clone();
    let mut notifier = crate::alerts::Notifier::new(loops.alerts.clone(), id, metrics.clone());
    let scanned_nodes = nodes.clone();
    let scanned_projects = projects.clone();
    // Read here rather than through the quota controller: by the time this
    // task runs, that controller belongs to the runner.
    // The operator's own statement that a machine is out on purpose. Read on
    // the alert pass so that declared work does not page anybody.
    let alert_windows: TypedStore<
        velstra_cloud_model::maintenance::MaintenanceWindowSpec,
        velstra_cloud_model::maintenance::MaintenanceWindowStatus,
    > = TypedStore::new(store.clone(), id, "maintenance-windows");
    let usage_records: TypedStore<
        velstra_cloud_model::usage::UsageRecordSpec,
        velstra_cloud_model::usage::UsageRecordStatus,
    > = TypedStore::new(store.clone(), id, "usage");
    let scanned_networks = networks.clone();
    let scanned_ports = ports.clone();
    let scanned_routers = routers.clone();
    let scanned_fips = floating_ips.clone();
    let scanned_lbs = load_balancers.clone();
    let scanned_ceph = ceph_clusters.clone();
    // The copies and the places they go. Without these a backup that fails
    // every night — no room, no target, a snapshot that will not take — says
    // so only on its own object, which nobody reads until they need it.
    let scanned_backups = backups.clone();
    let backup_targets: TypedStore<
        velstra_cloud_model::backup::BackupTargetSpec,
        velstra_cloud_model::backup::BackupTargetStatus,
    > = TypedStore::new(store.clone(), id, "backup-targets");
    let scanned_targets = backup_targets.clone();
    let scanned_attachments = attachments.clone();
    let (scanned_store, scanned_cell) = (store.clone(), id.to_string());
    out.push((
        "drift",
        Box::pin(async move {
            let mut every = tokio::time::interval(config.resync);
            loop {
                tokio::select! {
                    _ = scan_shutdown.changed() => if *scan_shutdown.borrow() { return },
                    _ = every.tick() => {
                        let now = Timestamp::now();
                        let scans = [
                            drift::scan("instances", &instances, &scan_metrics, now).await,
                            drift::scan("attachments", &attachments, &scan_metrics, now).await,
                            drift::scan("projects", &projects, &scan_metrics, now).await,
                            drift::scan("operations", &operations, &scan_metrics, now).await,
                            drift::scan("migrations", &migrations, &scan_metrics, now).await,
                            drift::scan("volumes", &volumes, &scan_metrics, now).await,
                            drift::scan("snapshots", &snapshots, &scan_metrics, now).await,
                            // The network's own objects. Without these, every
                            // networking failure was invisible until a
                            // customer complained: a network stuck
                            // unmirrorable, a port the datapath refused, a
                            // floating IP that never landed.
                            drift::scan("networks", &scanned_networks, &scan_metrics, now).await,
                            drift::scan("ports", &scanned_ports, &scan_metrics, now).await,
                            drift::scan("routers", &scanned_routers, &scan_metrics, now).await,
                            drift::scan("floatingips", &scanned_fips, &scan_metrics, now).await,
                            drift::scan("load-balancers", &scanned_lbs, &scan_metrics, now).await,
                            drift::scan("backups", &scanned_backups, &scan_metrics, now).await,
                            drift::scan("backup-targets", &scanned_targets, &scan_metrics, now)
                                .await,
                            // And the cluster the volumes live on.
                            drift::scan("ceph-clusters", &scanned_ceph, &scan_metrics, now).await,
                        ];
                        let rest =
                            drift::unreadable_elsewhere(&scanned_store, &scanned_cell, &scan_metrics)
                                .await;
                        let scans = scans.into_iter().chain(rest);
                        let Some(scanned) = complete_alert_scan(scans, &scan_metrics) else {
                            continue;
                        };
                        let listed = tokio::try_join!(
                            scanned_nodes.list(),
                            instances.list(),
                            scanned_ports.list(),
                            pools.list(),
                            scanned_projects.list_accounted(),
                            scanned_ceph.list(),
                            backup_targets.list(),
                            scanned_attachments.list(),
                        );
                        match listed {
                            Ok((nodes, guests, ports, pools, projects, ceph, targets, attachments)) => {
                                // A read that fails means no window is
                                // honoured this pass, which is the safe
                                // direction: a missed suppression is a page
                                // somebody can ignore, and an invented one is
                                // a real outage nobody hears about.
                                let windows: Vec<_> = alert_windows
                                    .list()
                                    .await
                                    .unwrap_or_default()
                                    .iter()
                                    .map(crate::scheduler::window_view)
                                    .collect();
                                let mut alerts = crate::alerts::evaluate(
                                    &nodes,
                                    &pools,
                                    &projects.objects,
                                    &ceph,
                                    &targets,
                                    &scanned.divergent,
                                    &windows,
                                    notifier.rules(),
                                    now,
                                );
                                alerts.extend(crate::alerts::for_unreadable(&scanned.unreadable));
                                alerts.extend(crate::alerts::for_volumes_attached_twice(
                                    &attachments,
                                ));
                                alerts.extend(crate::alerts::for_refused_networks(&guests, &ports));
                                // A lost lease won back before this pass reads
                                // `true` both times; only the change says that
                                // this process stood down in between.
                                if leading.has_changed().unwrap_or(false) {
                                    notifier.leadership_changed();
                                }
                                // Every process judges; only the leader tells anybody.
                                let deliver = *leading.borrow_and_update();
                                notifier.observe(alerts, deliver).await;
                                // The same list, put to a second use: readings
                                // of projects that are gone. The leader only —
                                // this deletes, and every process doing it
                                // would be three deletes racing for one row.
                                if deliver {
                                    crate::quota::sweep_orphaned_usage(&usage_records, &projects)
                                        .await;
                                }
                            }
                            Err(error) => error!(%error, "alert pass could not list the cell"),
                        }
                    }
                }
            }
        }),
    ));
    out
}

#[cfg(test)]
mod alert_scan_tests {
    use super::*;
    use crate::alerts::{Alert, Config, Notifier};

    #[tokio::test]
    async fn failed_collection_scan_cannot_send_a_false_recovery() {
        let metrics = Metrics::new();
        let mut notifier = Notifier::new(
            Config {
                targets: Default::default(),
                rules: Default::default(),
            },
            "cell",
            metrics.clone(),
        );
        let alert = Alert {
            rule: "stuck",
            subject: "projects/p/attachments/a".into(),
            message: "not reconciled".into(),
        };
        assert_eq!(
            notifier
                .observe(vec![alert.clone()], false)
                .await
                .fired
                .len(),
            1
        );
        let scans: [Result<drift::Scanned, &str>; 3] = [
            Ok(Default::default()),
            Err("attachment store read failed"),
            Ok(Default::default()),
        ];
        assert!(
            complete_alert_scan(scans, &metrics).is_none(),
            "incomplete observation must not reach notifier.observe"
        );
        assert_eq!(metrics.get(ALERT_SCAN_COMPLETE, &[]), Some(0.0));
        // The old active observation remains active, not re-fired or resolved.
        let unchanged = notifier.observe(vec![alert], false).await;
        assert!(unchanged.fired.is_empty());
        assert!(unchanged.resolved.is_empty());
        let healthy: [Result<drift::Scanned, &str>; 2] =
            [Ok(Default::default()), Ok(Default::default())];
        assert!(complete_alert_scan(healthy, &metrics).is_some());
        assert_eq!(metrics.get(ALERT_SCAN_COMPLETE, &[]), Some(1.0));
        let recovery = notifier.observe(Vec::new(), false).await;
        assert_eq!(recovery.resolved.len(), 1);
        assert!(
            notifier
                .observe(Vec::new(), false)
                .await
                .resolved
                .is_empty()
        );
    }
}
