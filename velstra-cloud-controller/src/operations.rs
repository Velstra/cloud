//! AIP-151 operations, computed until they finish.
//!
//! A pending operation's `done` is derived on every pass from the object it points at:
//! has the target caught up with the generation this operation was created for,
//! and what does the target say about itself now. Once finished, its outcome
//! is retained: a later request on that target cannot rewrite history. This
//! avoids the failure this design is built against —
//! an operation that says `false` forever because whatever was going to mark it
//! done died first — cannot happen. The worst a crash costs is one pass of
//! latency.
//!
//! The target is read as bytes and peeked at through the two fields every
//! resource has. One code path serves every kind of target, and adding a
//! resource type does not mean touching this file.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex},
    time::Duration,
};

use serde::Deserialize;
use tracing::debug;
use velstra_cloud_model::{
    Condition, ConditionStatus,
    meta::{ResourceName, Timestamp, condition, set_condition},
    reconcile::{TargetView, operation_condition, operation_progress},
    resources::{Operation, OperationSpec, OperationStatus, PortSpec, PortStatus},
    security::group_condition,
    unread::Told,
};
use velstra_cloud_store::{Expect, Store, TypedStore, cell_prefix, key_for};

use crate::{Related, Result, runner::Reconciler, status::StatusWriter};

/// How long a finished operation is kept.
///
/// A day: long enough that a client polling one, or a person reading a console
/// after a night's sleep, still finds it; short enough that a busy cell's
/// records do not outweigh the objects they are about.
const DEFAULT_RETENTION: Duration = Duration::from_secs(24 * 60 * 60);

pub struct OperationsController {
    store: Arc<dyn Store>,
    status: StatusWriter<OperationSpec, OperationStatus>,
    cell: String,
    /// Target name to the operations waiting on it, learned as operations are
    /// reconciled. Only ever an optimisation: an operation missing from here is
    /// found by the resync, one interval later.
    watching: Arc<Mutex<BTreeMap<String, BTreeSet<String>>>>,
    retention: Duration,
}

impl OperationsController {
    pub fn new(
        store: Arc<dyn Store>,
        status: StatusWriter<OperationSpec, OperationStatus>,
        cell: &str,
    ) -> Self {
        Self {
            store,
            status,
            cell: cell.to_string(),
            watching: Arc::new(Mutex::new(BTreeMap::new())),
            retention: DEFAULT_RETENTION,
        }
    }

    /// How long a finished operation is kept before it is removed.
    ///
    /// Nothing removed them at all, and an operation is created by every write
    /// this API serves — so the collection grew without bound, in the one store
    /// whose capacity is what bounds a cell. A record nobody can ever read again
    /// is not an audit trail, it is ballast.
    pub fn keeping_for(mut self, retention: Duration) -> Self {
        self.retention = retention;
        self
    }

    /// What the target looks like, in the two fields any resource has.
    async fn look_at(&self, target: &str) -> Result<TargetView> {
        let Ok(name) = ResourceName::parse(target) else {
            // A target that is not a resource name can never resolve, and
            // saying so beats waiting for it forever.
            return Ok(TargetView::Gone);
        };
        let key = key_for(&self.cell, name.collection(), target);
        let Some(entry) = self.store.get(&key).await? else {
            return Ok(TargetView::Gone);
        };
        // There, and not readable: the operation waits. "Gone" would have
        // finished it with an answer about an object that is still in the store.
        let peek = serde_json::from_slice::<Peek>(&entry.value).map_err(|error| {
            velstra_cloud_store::typed::TypedError::Corrupt {
                kind: "object",
                source: error,
            }
        })?;
        let kind = name.collection();
        let computed;
        let ready = if kind == "security-groups" {
            let ports: TypedStore<PortSpec, PortStatus> =
                TypedStore::new(self.store.clone(), &self.cell, "ports");
            let ports = ports.list_accounted().await?;
            // A port nobody can read may be in this group, and then nobody can
            // say that it has the rules.
            let unread: Vec<_> = ports
                .unreadable
                .iter()
                .filter(|port| match port.texts("spec/security_groups") {
                    Told::Is(groups) => groups.contains(&target),
                    Told::Nothing => false,
                    Told::Unknown => port.is_beside(target),
                })
                .collect();
            let naming: Vec<_> = ports
                .objects
                .iter()
                .filter(|port| {
                    port.spec
                        .security_groups
                        .iter()
                        .any(|group| group == target)
                })
                .collect();
            let referenced = naming.len() + unread.len();
            let carried: Vec<_> = naming
                .into_iter()
                .filter(|port| port.status.node.is_some())
                .map(|port| {
                    (
                        port.meta.name.to_string(),
                        port.status.programmed
                            && port.status.observed_generation >= port.meta.generation,
                    )
                })
                .collect();
            let silent: Vec<&str> = unread
                .iter()
                .filter(|port| port.text("status/node") != Told::Nothing)
                .map(|port| port.name.as_str())
                .collect();
            computed = if silent.is_empty() {
                group_condition(peek.meta.generation, &carried, referenced)
            } else {
                Condition::new(
                    "Applied",
                    ConditionStatus::Unknown,
                    "PortUnreadable",
                    &format!(
                        "{} may be in this group and cannot be read",
                        silent.join(", ")
                    ),
                    peek.meta.generation,
                )
            };
            Some(&computed)
        } else {
            condition(&peek.status.conditions, operation_condition(kind))
        };
        // Nothing holds it, so nothing will report on it — the same answer the
        // model gives for a kind nobody reports on, reached one object at a
        // time because for a port it depends on whether it is in use. Left out,
        // an operation that created a spare port never finished: found on a real
        // cell, on the first two entries of its attention list.
        if name.collection() == "ports" && peek.spec.node.as_deref().unwrap_or_default().is_empty()
        {
            return Ok(TargetView::Unwatched);
        }
        Ok(TargetView::Present {
            observed_generation: if kind == "security-groups"
                && ready.is_some_and(|condition| condition.status == ConditionStatus::True)
            {
                peek.meta.generation
            } else {
                peek.status.observed_generation
            },
            condition_generation: ready
                .map(|condition| condition.observed_generation)
                .unwrap_or(peek.status.observed_generation),
            ready: ready
                .map(|c| c.status)
                .unwrap_or(if peek.status.observed_generation > 0 {
                    ConditionStatus::True
                } else {
                    ConditionStatus::Unknown
                }),
            reason: ready.map(|c| c.reason.clone()).unwrap_or_default(),
            message: ready.map(|c| c.message.clone()).unwrap_or_default(),
        })
    }
}

/// Every resource, seen through the fields that are the same on all of them.
#[derive(Deserialize)]
struct Peek {
    meta: PeekMeta,
    status: PeekStatus,
    /// Enough of the spec to answer "is anybody going to report on this".
    ///
    /// A port is assigned to a node by the port controller once a guest that
    /// names it runs there; until then no agent has it and none will report. The
    /// status alone cannot say that — it looks exactly like an object nobody has
    /// got to yet — so the one field that distinguishes them is read here.
    #[serde(default)]
    spec: PeekSpec,
}

#[derive(Default, Deserialize)]
struct PeekMeta {
    #[serde(default)]
    generation: u64,
}

#[derive(Default, Deserialize)]
struct PeekSpec {
    /// `Option`, because on an instance this field *is* one and arrives as
    /// `null` — and a `String` here made the whole peek fail to deserialise,
    /// which `look_at` reads as "the object is gone". An operation about a
    /// perfectly healthy instance then reported that its target no longer
    /// existed.
    #[serde(default)]
    node: Option<String>,
}

#[derive(Default, Deserialize)]
struct PeekStatus {
    /// Both defaulted, and for the reason the note on [`PeekSpec::node`] gives
    /// one field above: a peek that fails to deserialise is read as "the object
    /// is gone", so a missing field is not a blank — it is an operation
    /// reporting that a perfectly healthy object no longer exists.
    ///
    /// A freshly made user is the case. Its status is `{"lastLogin": 0,
    /// "observedGeneration": 0}` and carries no `conditions` at all, because
    /// nothing reports on a user and nothing ever will — so the very first
    /// thing an administrator saw after creating an account was its own
    /// history saying `create … users/x no longer exists`. With the field
    /// defaulted the peek succeeds, the target reads as present, and
    /// `operation_progress` reaches the branch that has always known what to
    /// do with a kind nobody reports on.
    #[serde(default)]
    observed_generation: u64,
    #[serde(default)]
    conditions: Vec<Condition>,
}

impl Reconciler for OperationsController {
    type Spec = OperationSpec;
    type Status = OperationStatus;

    fn name(&self) -> &'static str {
        "operations"
    }

    fn related(&self) -> Vec<Related> {
        let watching = self.watching.clone();
        // Every resource can be an operation target. A collection allowlist
        // silently leaves newer kinds waiting for the periodic resync.
        vec![Related::named(
            cell_prefix(&self.cell),
            move |target: &str| {
                watching
                    .lock()
                    .unwrap()
                    .get(target)
                    .map(|ops| ops.iter().cloned().collect())
                    .unwrap_or_default()
            },
        )]
    }

    async fn reconcile(&self, name: &str, object: Option<&Operation>) -> Result<()> {
        let Some(operation) = object else {
            self.watching.lock().unwrap().values_mut().for_each(|ops| {
                ops.remove(name);
            });
            return Ok(());
        };

        let progress = if operation.status.done {
            // A completed request is history. Recomputing it against a later
            // generation could reopen it or replace its outcome with the
            // result of an unrelated update to the same target.
            velstra_cloud_model::reconcile::OperationProgress {
                done: true,
                error: operation.status.error.clone(),
            }
        } else {
            // Register before reading: a target may finish during this pass.
            // Its event must queue another pass even before our status write.
            self.watching
                .lock()
                .unwrap()
                .entry(operation.spec.target.clone())
                .or_default()
                .insert(name.to_string());
            let target = self.look_at(&operation.spec.target).await?;
            operation_progress(&operation.spec, &target)
        };

        let mut next = operation.clone();
        next.status.done = progress.done;
        next.status.error = progress.error.clone();
        next.status.observed_generation = operation.meta.generation;
        // Stamped once, when it first computes as finished. Re-stamping it on
        // every pass would make an operation's own timestamp move under a
        // client that is polling it.
        if progress.done && next.status.finished_at.is_none() {
            next.status.finished_at = Some(Timestamp::now());
        }
        set_condition(
            &mut next.status.conditions,
            progress.ready_condition(operation.meta.generation),
        );
        self.status.write(operation, &next).await?;

        // Old enough to go. Measured from when it *finished*, not from when it
        // was made: an operation that took an hour is readable for the whole
        // retention after it ended rather than for whatever was left of it.
        if let Some(finished) = next.status.finished_at
            // `>=`, not `>`: a retention of nothing means "as soon as it has
            // finished", and with `>` the two would differ only when the pass
            // that finishes it and the pass that removes it land in the same
            // millisecond — which is a flake, not a policy.
            && Timestamp::now().0.saturating_sub(finished.0) >= self.retention.as_millis() as u64
        {
            // Best effort, and deliberately: a delete that loses a race with
            // another pass has already had the effect it wanted. What must not
            // happen is the pass failing over it and the operation's *target*
            // going unreconciled.
            let key = key_for(&self.cell, "operations", name);
            if let Err(error) = self.store.delete(&key, Expect::Any).await {
                debug!(operation = name, %error, "could not prune a finished operation");
            }
            self.watching.lock().unwrap().values_mut().for_each(|ops| {
                ops.remove(name);
            });
            return Ok(());
        }

        let mut watching = self.watching.lock().unwrap();
        if progress.done {
            // Nothing more can change about it, so stop waking it.
            if let Some(ops) = watching.get_mut(&operation.spec.target) {
                ops.remove(name);
            }
        } else {
            watching
                .entry(operation.spec.target.clone())
                .or_default()
                .insert(name.to_string());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use velstra_cloud_model::{
        meta::{Meta, Placement},
        resources::{InstanceSpec, InstanceState, InstanceStatus, Resource},
        security::{SecurityGroupSpec, SecurityGroupStatus},
    };
    use velstra_cloud_store::{MemoryStore, TypedStore};

    use super::*;

    struct Fixture {
        raw: Arc<MemoryStore>,
        operations: TypedStore<OperationSpec, OperationStatus>,
        instances: TypedStore<InstanceSpec, InstanceStatus>,
        groups: TypedStore<SecurityGroupSpec, SecurityGroupStatus>,
    }

    fn fixture() -> (Fixture, OperationsController) {
        let raw = Arc::new(MemoryStore::new());
        let f = Fixture {
            operations: TypedStore::new(raw.clone(), "cell-1", "operations"),
            instances: TypedStore::new(raw.clone(), "cell-1", "instances"),
            groups: TypedStore::new(raw.clone(), "cell-1", "security-groups"),
            raw: raw.clone(),
        };
        let controller = OperationsController::new(
            raw.clone(),
            StatusWriter::new(raw, "cell-1", "operations", "operations"),
            "cell-1",
        );
        (f, controller)
    }

    impl Fixture {
        async fn operation(&self, verb: &str, generation: u64) -> Operation {
            let op = Resource::new(
                Meta::new(
                    ResourceName::parse("projects/p1/operations/op-7").unwrap(),
                    Placement::new("eu", "cell-1"),
                ),
                OperationSpec {
                    target: "projects/p1/instances/i1".into(),
                    target_generation: generation,
                    verb: verb.into(),
                    requested_by: "someone".into(),
                },
                OperationStatus::default(),
            );
            self.operations
                .create(
                    &op,
                    &velstra_cloud_model::access::Writer::controller("operations"),
                )
                .await
                .unwrap();
            self.reload().await
        }

        async fn instance(&self, observed: u64, ready: Option<Condition>) {
            let mut i = Resource::new(
                Meta::new(
                    ResourceName::parse("projects/p1/instances/i1").unwrap(),
                    Placement::new("eu", "cell-1"),
                ),
                InstanceSpec::default(),
                InstanceStatus {
                    running_size: None,
                    hypervisor: None,
                    console_tail: String::new(),
                    console_bytes: 0,
                    devices: Vec::new(),
                    cpu: None,
                    observed_generation: observed,
                    state: InstanceState::Running,
                    // Owned from the start, because a status is only ever
                    // written by the agent that owns the object.
                    node: Some("node-a".into()),
                    ..Default::default()
                },
            );
            if let Some(c) = ready {
                set_condition(&mut i.status.conditions, c);
            }
            self.instances
                .create(
                    &i,
                    &velstra_cloud_model::access::Writer::controller("operations"),
                )
                .await
                .unwrap();
        }

        async fn reload(&self) -> Operation {
            self.operations
                .get("projects/p1/operations/op-7")
                .await
                .unwrap()
                .unwrap()
        }
    }

    #[tokio::test]
    async fn every_target_kind_finishes_without_waiting_for_resync() {
        use serde_json::json;

        use crate::{LoopConfig, Metrics, runner};

        for kind in ["backups", "snapshots", "routers", "future-resources"] {
            let (f, controller) = fixture();
            let target = format!("projects/p1/{kind}/copy");
            let key = key_for("cell-1", kind, &target);
            let mut source = json!({
                "meta": {"generation": 1},
                "status": {"observed_generation": 0, "conditions": []}
            });
            f.raw
                .put(&key, serde_json::to_vec(&source).unwrap(), Expect::Absent)
                .await
                .unwrap();
            let mut op = f.operation("create", 1).await;
            op.spec.target = target.clone();
            f.raw
                .put(
                    &key_for("cell-1", "operations", &op.meta.name.to_string()),
                    serde_json::to_vec(&op).unwrap(),
                    Expect::Revision(op.meta.revision),
                )
                .await
                .unwrap();
            let controller = Arc::new(controller);
            let (stop, rx) = tokio::sync::watch::channel(false);
            let running = tokio::spawn(runner::run(
                controller.clone(),
                f.operations.clone(),
                f.raw.clone(),
                LoopConfig {
                    resync: Duration::from_secs(300),
                    ..Default::default()
                },
                Metrics::new(),
                rx,
            ));
            tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    if !f.reload().await.status.conditions.is_empty() {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .unwrap();
            // Let the controller's own initial status event settle first.
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert!(!f.reload().await.status.done);
            source["status"] = json!({"observed_generation": 1,
                "conditions": [Condition::new(operation_condition(kind), ConditionStatus::False,
                    "TargetUnusable", "backup destination is unavailable", 1)]});
            f.raw
                .put(&key, serde_json::to_vec(&source).unwrap(), Expect::Any)
                .await
                .unwrap();
            let outcome = tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    let finished = f.reload().await;
                    if finished.status.done {
                        break finished;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await;
            stop.send(true).unwrap();
            running.await.unwrap();
            let finished = outcome.unwrap_or_else(|_| panic!("{kind} waited for resync"));
            let related = controller.related();
            assert_eq!(related.len(), 1);
            assert!(!key_for("cell-10", kind, &target).starts_with(&related[0].prefix));
            assert_eq!(
                (related[0].wake)(crate::runner::Changed {
                    name: "projects/p2/backups/unrelated",
                    value: None,
                }),
                crate::runner::Wake::These(vec![])
            );

            assert!(finished.status.finished_at.is_some());
            assert!(
                finished
                    .status
                    .error
                    .as_ref()
                    .unwrap()
                    .contains("TargetUnusable")
            );
            assert_eq!(
                condition(&finished.status.conditions, "Ready")
                    .unwrap()
                    .status,
                ConditionStatus::False
            );
            assert_eq!(
                (related[0].wake)(crate::runner::Changed {
                    name: &target,
                    value: None,
                }),
                crate::runner::Wake::These(vec![])
            );
        }
    }

    #[tokio::test]
    async fn an_operation_follows_its_target_and_never_leads_it() {
        let (f, controller) = fixture();
        f.instance(0, None).await;
        let op = f.operation("create", 1).await;
        controller
            .reconcile("projects/p1/operations/op-7", Some(&op))
            .await
            .unwrap();
        assert!(
            !f.reload().await.status.done,
            "done before the node said anything"
        );

        // The instance catches up and reports.
        let mut i = f
            .instances
            .get("projects/p1/instances/i1")
            .await
            .unwrap()
            .unwrap();
        i.status.observed_generation = 1;
        set_condition(&mut i.status.conditions, Condition::ready(1));
        f.instances
            .update(&i, &velstra_cloud_model::access::Writer::agent("node-a"))
            .await
            .unwrap();

        let op = f.reload().await;
        controller
            .reconcile("projects/p1/operations/op-7", Some(&op))
            .await
            .unwrap();
        let done = f.reload().await;
        assert!(done.status.done);
        assert!(done.status.error.is_none());
        assert!(done.status.finished_at.is_some());
    }

    #[tokio::test]
    async fn a_create_waits_through_a_transient_stopped_report() {
        let (f, controller) = fixture();
        f.instance(
            1,
            Some(Condition::new(
                "Ready",
                ConditionStatus::Unknown,
                "Starting",
                "the node is applying the requested power state",
                1,
            )),
        )
        .await;
        let op = f.operation("create", 1).await;
        controller
            .reconcile("projects/p1/operations/op-7", Some(&op))
            .await
            .unwrap();
        let waiting = f.reload().await;
        assert!(!waiting.status.done);
        assert!(waiting.status.error.is_none());

        let mut instance = f
            .instances
            .get("projects/p1/instances/i1")
            .await
            .unwrap()
            .unwrap();
        set_condition(&mut instance.status.conditions, Condition::ready(1));
        f.instances
            .update(
                &instance,
                &velstra_cloud_model::access::Writer::agent("node-a"),
            )
            .await
            .unwrap();
        controller
            .reconcile("projects/p1/operations/op-7", Some(&waiting))
            .await
            .unwrap();
        let done = f.reload().await;
        assert!(done.status.done);
        assert!(done.status.error.is_none());
    }

    #[tokio::test]
    async fn a_finished_operation_keeps_the_time_it_finished() {
        let (f, controller) = fixture();
        f.instance(1, Some(Condition::ready(1))).await;
        let op = f.operation("create", 1).await;
        controller
            .reconcile("projects/p1/operations/op-7", Some(&op))
            .await
            .unwrap();
        let first = f.reload().await;

        let revision = f.raw.revision().await.unwrap();
        controller
            .reconcile("projects/p1/operations/op-7", Some(&first))
            .await
            .unwrap();
        assert_eq!(
            f.raw.revision().await.unwrap(),
            revision,
            "a finished operation was rewritten, moving the timestamp a client is polling"
        );
        assert_eq!(
            f.reload().await.status.finished_at,
            first.status.finished_at
        );
    }

    #[tokio::test]
    async fn a_finished_operation_does_not_reopen_after_a_later_target_update() {
        let (f, controller) = fixture();
        f.instance(1, Some(Condition::ready(1))).await;
        let op = f.operation("create", 1).await;
        controller
            .reconcile("projects/p1/operations/op-7", Some(&op))
            .await
            .unwrap();
        let finished = f.reload().await;
        assert!(finished.status.done);

        let mut target = f
            .instances
            .get("projects/p1/instances/i1")
            .await
            .unwrap()
            .unwrap();
        target.meta.generation = 2;
        target.status.observed_generation = 1;
        set_condition(
            &mut target.status.conditions,
            Condition::new(
                "Ready",
                ConditionStatus::Unknown,
                "Updating",
                "a later request is pending",
                2,
            ),
        );
        f.raw
            .put(
                &key_for("cell-1", "instances", "projects/p1/instances/i1"),
                serde_json::to_vec(&target).unwrap(),
                Expect::Revision(target.meta.revision),
            )
            .await
            .unwrap();

        controller
            .reconcile("projects/p1/operations/op-7", Some(&finished))
            .await
            .unwrap();
        let still_finished = f.reload().await;
        assert!(still_finished.status.done, "a finished operation reopened");
        assert_eq!(
            still_finished.status.finished_at,
            finished.status.finished_at
        );
    }

    #[tokio::test]
    async fn an_operation_carries_its_targets_failure() {
        let (f, controller) = fixture();
        f.instance(
            1,
            Some(Condition::new(
                "Ready",
                ConditionStatus::False,
                "NoValidHost",
                "node-a: draining",
                1,
            )),
        )
        .await;
        let op = f.operation("create", 1).await;
        controller
            .reconcile("projects/p1/operations/op-7", Some(&op))
            .await
            .unwrap();

        let done = f.reload().await;
        assert!(done.status.done, "a client would poll this forever");
        assert_eq!(
            done.status.error.as_deref(),
            Some("NoValidHost: node-a: draining")
        );
    }

    #[tokio::test]
    async fn a_controller_refusal_finishes_before_a_node_reports() {
        let (f, controller) = fixture();
        f.instance(
            0,
            Some(Condition::new(
                "Ready",
                ConditionStatus::False,
                "NoValidHost",
                "no node has enough memory",
                1,
            )),
        )
        .await;
        let op = f.operation("create", 1).await;
        controller
            .reconcile("projects/p1/operations/op-7", Some(&op))
            .await
            .unwrap();

        let done = f.reload().await;
        assert!(done.status.done);
        assert_eq!(
            done.status.error.as_deref(),
            Some("NoValidHost: no node has enough memory")
        );
        assert!(done.status.finished_at.is_some());
    }

    #[tokio::test]
    async fn a_delete_finishes_when_the_object_is_gone() {
        let (f, controller) = fixture();
        let op = f.operation("delete", 1).await;
        controller
            .reconcile("projects/p1/operations/op-7", Some(&op))
            .await
            .unwrap();
        let done = f.reload().await;
        assert!(done.status.done);
        assert!(done.status.error.is_none());
    }

    #[tokio::test]
    async fn a_security_group_operation_uses_its_computed_applied_state() {
        let (f, controller) = fixture();
        let group = Resource::new(
            Meta::new(
                ResourceName::parse("projects/p1/security-groups/web").unwrap(),
                Placement::new("eu", "cell-1"),
            ),
            SecurityGroupSpec::default(),
            SecurityGroupStatus::default(),
        );
        f.groups
            .create(
                &group,
                &velstra_cloud_model::access::Writer::controller("operations"),
            )
            .await
            .unwrap();
        let op = Resource::new(
            Meta::new(
                ResourceName::parse("projects/p1/operations/op-group").unwrap(),
                Placement::new("eu", "cell-1"),
            ),
            OperationSpec {
                target: group.meta.name.to_string(),
                target_generation: group.meta.generation,
                verb: "create".into(),
                requested_by: "someone".into(),
            },
            OperationStatus::default(),
        );
        f.operations
            .create(
                &op,
                &velstra_cloud_model::access::Writer::controller("operations"),
            )
            .await
            .unwrap();
        let op = f
            .operations
            .get("projects/p1/operations/op-group")
            .await
            .unwrap()
            .unwrap();

        controller
            .reconcile("projects/p1/operations/op-group", Some(&op))
            .await
            .unwrap();
        let done = f
            .operations
            .get("projects/p1/operations/op-group")
            .await
            .unwrap()
            .unwrap();
        assert!(
            done.status.done,
            "an unreferenced group is already in force"
        );
        assert!(done.status.error.is_none());
    }

    #[tokio::test]
    async fn a_target_that_vanished_ends_the_operation_rather_than_hanging() {
        let (f, controller) = fixture();
        let op = f.operation("create", 1).await;
        controller
            .reconcile("projects/p1/operations/op-7", Some(&op))
            .await
            .unwrap();
        let done = f.reload().await;
        assert!(done.status.done);
        assert!(done.status.error.is_some());
    }

    // ---- retention -------------------------------------------------------

    /// The same world, with a retention this test chooses. A retention of
    /// nothing takes the same code path a day would.
    fn keeping(f: &Fixture, retention: Duration) -> OperationsController {
        OperationsController::new(
            f.raw.clone(),
            StatusWriter::new(f.raw.clone(), "cell-1", "operations", "operations"),
            "cell-1",
        )
        .keeping_for(retention)
    }

    const OP: &str = "projects/p1/operations/op-7";

    /// A finished operation older than the retention is removed.
    ///
    /// Nothing removed them at all before this. An operation is created by
    /// every write the API serves, so the collection grew without bound — in
    /// the one store whose capacity is what bounds a cell.
    #[tokio::test]
    async fn a_finished_operation_is_eventually_removed() {
        let (f, _) = fixture();
        let controller = keeping(&f, Duration::from_millis(0));
        f.instance(1, Some(Condition::ready(1))).await;
        let op = f.operation("create", 1).await;

        // One pass: it computes as finished, is stamped, and is already past a
        // retention of nothing — so it goes in the same pass. That is the same
        // code path a day-old operation takes, without a day.
        controller.reconcile(OP, Some(&op)).await.unwrap();
        assert!(
            f.operations.get(OP).await.unwrap().is_none(),
            "a finished operation past its retention is still here"
        );
    }

    /// One that has not finished is never removed, however old it is.
    ///
    /// The retention is measured from when an operation *ended*. Removing an
    /// unfinished one would delete the only record of work still going on.
    #[tokio::test]
    async fn an_unfinished_operation_is_kept_however_old() {
        let (f, _) = fixture();
        let controller = keeping(&f, Duration::from_millis(0));
        f.instance(1, Some(Condition::ready(1))).await;
        // Generation 5, which the instance at generation 1 has not caught up to.
        let op = f.operation("create", 5).await;

        controller.reconcile(OP, Some(&op)).await.unwrap();
        let stored = f.operations.get(OP).await.unwrap().expect("still here");
        assert!(
            !stored.status.done,
            "the fixture is wrong: this operation should not be finished"
        );
        controller.reconcile(OP, Some(&stored)).await.unwrap();
        assert!(
            f.operations.get(OP).await.unwrap().is_some(),
            "an operation still working was removed"
        );
    }

    /// Within the retention it is still readable — that is what a retention is.
    #[tokio::test]
    async fn a_freshly_finished_operation_is_still_readable() {
        let (f, _) = fixture();
        let controller = keeping(&f, Duration::from_secs(3600));
        f.instance(1, Some(Condition::ready(1))).await;
        let op = f.operation("create", 1).await;

        controller.reconcile(OP, Some(&op)).await.unwrap();
        let stored = f.operations.get(OP).await.unwrap().expect("still here");
        controller.reconcile(OP, Some(&stored)).await.unwrap();
        assert!(
            f.operations.get(OP).await.unwrap().is_some(),
            "an operation was removed inside its retention, so a client polling it sees a 404"
        );
    }
}
