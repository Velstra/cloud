//! The number that says whether a cluster is healthy.
//!
//! Not instrumentation. In a system where every object carries what was asked
//! for and what is, "how many objects disagree with themselves, and for how
//! long" is the only question worth asking about the whole platform at once —
//! and it is answerable without a console, an incident, or somebody who knows
//! which log to read.
//!
//! Two series, both computed by scanning:
//!
//! ```text
//! objects_with_spec_status_mismatch{type,reason}   how many
//! spec_status_divergence_age_seconds{type,reason}  and the oldest of them
//! ```
//!
//! The age is deliberately the *oldest* rather than an average: a hundred
//! objects converging normally and one that has been stuck since Tuesday are
//! the same average and very different clusters.

use std::sync::Arc;

use serde::{Serialize, de::DeserializeOwned};
use velstra_cloud_model::{
    meta::Timestamp,
    reconcile::{DivergenceReason, divergence},
    resources::Observed,
    unread::Unread,
};
use velstra_cloud_store::{Store, TypedStore};

use crate::{Metrics, Result};

/// One object that is not where it should be.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Divergent {
    pub name: String,
    pub reason: DivergenceReason,
    pub age_seconds: u64,
    /// Whether the object carries any condition at all. See
    /// [`velstra_cloud_model::reconcile::Divergence::explained`] — an alert
    /// that tells somebody to read an explanation has to know there is one.
    pub explained: bool,
}

/// One object that is stored and that this build cannot read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unreadable {
    pub kind: &'static str,
    pub name: String,
}

/// What one look at a collection found.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Scanned {
    pub divergent: Vec<Divergent>,
    pub unreadable: Vec<Unreadable>,
}

pub const UNREADABLE: &str = "objects_unreadable";
pub const MISMATCH: &str = "objects_with_spec_status_mismatch";
pub const AGE: &str = "spec_status_divergence_age_seconds";

/// Scan one collection, publish its two series, and return what diverged.
///
/// Returning the list as well as counting it is the point: a count tells an
/// operator that something is wrong, and the list tells them which object,
/// without a second query against a different system.
pub async fn scan<S, T>(
    kind: &'static str,
    store: &TypedStore<S, T>,
    metrics: &Metrics,
    now: Timestamp,
) -> Result<Scanned>
where
    S: Serialize + DeserializeOwned + PartialEq + Send + Sync,
    T: Serialize + DeserializeOwned + PartialEq + Observed + Send + Sync,
{
    let read = store.list_accounted().await?;
    let unreadable = unreadable(kind, &read.unreadable, metrics);
    let mut found = Vec::new();
    for object in read.objects {
        if let Some(d) = divergence(&object) {
            found.push(Divergent {
                name: object.meta.name.to_string(),
                reason: d.reason,
                age_seconds: d.since.age(now).as_secs(),
                explained: d.explained,
            });
        }
    }

    // Every reason this kind used to report is dropped first, so a count that
    // went to zero reads as zero rather than as the last number anybody saw.
    metrics.clear(MISMATCH, &[("type", kind)]);
    metrics.clear(AGE, &[("type", kind)]);
    for reason in [
        DivergenceReason::Unconverged,
        DivergenceReason::NotReady,
        DivergenceReason::Unreported,
        DivergenceReason::DeletionBlocked,
    ] {
        let matching: Vec<&Divergent> = found.iter().filter(|d| d.reason == reason).collect();
        if matching.is_empty() {
            continue;
        }
        let labels = [("type", kind), ("reason", reason.label())];
        metrics.set(MISMATCH, &labels, matching.len() as f64);
        metrics.set(
            AGE,
            &labels,
            matching.iter().map(|d| d.age_seconds).max().unwrap_or(0) as f64,
        );
    }
    Ok(Scanned {
        divergent: found,
        unreadable,
    })
}

/// What cannot be read in the collections [`scan`] is not asked about: nothing
/// converges in most of them, and an object there holds others up all the same.
pub async fn unreadable_elsewhere(
    store: &Arc<dyn Store>,
    cell: &str,
    metrics: &Metrics,
) -> Vec<Result<Scanned>> {
    use velstra_cloud_model::{
        backup::{BackupScheduleSpec, BackupScheduleStatus},
        images::{ImageSourceSpec, ImageSourceStatus},
        maintenance::{MaintenanceWindowSpec, MaintenanceWindowStatus},
        pci::DeviceClassSpec,
        release::{ReleaseSpec, ReleaseStatus},
        resources::{
            DeviceClassStatus, ImageSpec, ImageStatus, NodeSpec, NodeStatus, PoolSpec, PoolStatus,
            SubnetSpec, SubnetStatus,
        },
        rollout::{RolloutSpec, RolloutStatus},
        security::{SecurityGroupSpec, SecurityGroupStatus},
    };
    macro_rules! look {
        ($($kind:literal: $spec:ty, $status:ty;)*) => {
            vec![$(
                unreadable_in(
                    $kind,
                    &TypedStore::<$spec, $status>::new(store.clone(), cell, $kind),
                    metrics,
                )
                .await
            ),*]
        };
    }
    look! {
        "nodes": NodeSpec, NodeStatus;
        "pools": PoolSpec, PoolStatus;
        "subnets": SubnetSpec, SubnetStatus;
        "security-groups": SecurityGroupSpec, SecurityGroupStatus;
        "images": ImageSpec, ImageStatus;
        "image-sources": ImageSourceSpec, ImageSourceStatus;
        "device-classes": DeviceClassSpec, DeviceClassStatus;
        "maintenance-windows": MaintenanceWindowSpec, MaintenanceWindowStatus;
        "backup-schedules": BackupScheduleSpec, BackupScheduleStatus;
        "releases": ReleaseSpec, ReleaseStatus;
        "rollouts": RolloutSpec, RolloutStatus;
    }
}

/// Only what cannot be read, in one collection.
async fn unreadable_in<S, T>(
    kind: &'static str,
    store: &TypedStore<S, T>,
    metrics: &Metrics,
) -> Result<Scanned>
where
    S: Serialize + DeserializeOwned + PartialEq + Send + Sync,
    T: Serialize + DeserializeOwned + PartialEq + Observed + Send + Sync,
{
    let read = store.list_accounted().await?;
    Ok(Scanned {
        divergent: Vec::new(),
        unreadable: unreadable(kind, &read.unreadable, metrics),
    })
}

fn unreadable(kind: &'static str, unread: &[Unread], metrics: &Metrics) -> Vec<Unreadable> {
    metrics.clear(UNREADABLE, &[("type", kind)]);
    if !unread.is_empty() {
        metrics.set(UNREADABLE, &[("type", kind)], unread.len() as f64);
    }
    unread
        .iter()
        .map(|object| Unreadable {
            kind,
            name: object.name.clone(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use velstra_cloud_model::{
        Condition, ConditionStatus,
        meta::{Meta, Placement, ResourceName, set_condition},
        resources::{InstanceSpec, InstanceStatus, Resource},
    };
    use velstra_cloud_store::MemoryStore;

    use super::*;

    type Instances = TypedStore<InstanceSpec, InstanceStatus>;

    async fn store() -> Instances {
        TypedStore::new(Arc::new(MemoryStore::new()), "cell-1", "instances")
    }

    async fn put(
        store: &Instances,
        id: &str,
        build: impl FnOnce(&mut Resource<InstanceSpec, InstanceStatus>),
    ) {
        let mut i = Resource::new(
            Meta::new(
                ResourceName::parse(&format!("projects/p1/instances/{id}")).unwrap(),
                Placement::new("eu", "cell-1"),
            ),
            InstanceSpec::default(),
            InstanceStatus::default(),
        );
        i.meta.created_at = Timestamp(0);
        build(&mut i);
        store
            .create(
                &i,
                &velstra_cloud_model::access::Writer::controller("drift"),
            )
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_settled_cluster_reports_nothing_at_all() {
        let store = store().await;
        put(&store, "i1", |i| {
            i.status.observed_generation = i.meta.generation;
            set_condition(&mut i.status.conditions, Condition::ready(1));
        })
        .await;

        let metrics = Metrics::new();
        let found = scan("instances", &store, &metrics, Timestamp(10_000))
            .await
            .unwrap()
            .divergent;
        assert!(found.is_empty());
        assert_eq!(
            metrics.render(),
            "",
            "a healthy cluster still published drift"
        );
    }

    #[tokio::test]
    async fn what_cannot_be_read_is_counted_and_named_until_it_can() {
        use velstra_cloud_store::{Expect, key_for};
        let raw = Arc::new(MemoryStore::new());
        let store: Instances = TypedStore::new(raw.clone(), "cell-1", "instances");
        let name = "projects/p1/instances/i1";
        let key = key_for("cell-1", "instances", name);
        let revision = raw.put(&key, b"{}".to_vec(), Expect::Absent).await.unwrap();
        let metrics = Metrics::new();
        let now = Timestamp(10_000);
        let found = scan("instances", &store, &metrics, now).await.unwrap();
        let named = Unreadable {
            kind: "instances",
            name: name.into(),
        };
        assert_eq!(found.unreadable, [named]);
        assert_eq!(metrics.get(UNREADABLE, &[("type", "instances")]), Some(1.0));

        // One in a collection nothing converges in is found as well.
        let subnet = key_for("cell-1", "subnets", "projects/p1/subnets/s1");
        let shared: Arc<dyn Store> = raw.clone();
        shared
            .put(&subnet, b"{}".to_vec(), Expect::Absent)
            .await
            .unwrap();
        let elsewhere = unreadable_elsewhere(&shared, "cell-1", &metrics).await;
        let names: Vec<String> = elsewhere
            .into_iter()
            .flat_map(|found| found.unwrap().unreadable)
            .map(|object| object.name)
            .collect();
        assert_eq!(names, ["projects/p1/subnets/s1"]);
        metrics.clear(UNREADABLE, &[("type", "subnets")]);

        raw.delete(&key, Expect::Revision(revision)).await.unwrap();
        let found = scan("instances", &store, &metrics, now).await.unwrap();
        assert_eq!(found, Scanned::default());
        assert_eq!(metrics.render(), "");
    }

    #[tokio::test]
    async fn each_kind_of_divergence_is_counted_and_dated() {
        let store = store().await;
        put(&store, "behind", |i| {
            i.meta.generation = 3;
            i.status.observed_generation = 1;
            set_condition(
                &mut i.status.conditions,
                Condition::new("Ready", ConditionStatus::True, "Ready", "", 1),
            );
            i.status.conditions[0].last_transition = Timestamp(1_000);
        })
        .await;
        put(&store, "broken", |i| {
            i.status.observed_generation = i.meta.generation;
            set_condition(
                &mut i.status.conditions,
                Condition::new("Ready", ConditionStatus::False, "VmFailed", "exited", 1),
            );
            i.status.conditions[0].last_transition = Timestamp(50_000);
        })
        .await;
        put(&store, "quiet", |i| {
            i.status.observed_generation = i.meta.generation;
        })
        .await;

        let metrics = Metrics::new();
        let found = scan("instances", &store, &metrics, Timestamp(100_000))
            .await
            .unwrap()
            .divergent;
        assert_eq!(found.len(), 3);

        let labels = |reason: &'static str| [("type", "instances"), ("reason", reason)];
        assert_eq!(metrics.get(MISMATCH, &labels("Unconverged")), Some(1.0));
        assert_eq!(metrics.get(AGE, &labels("Unconverged")), Some(99.0));
        assert_eq!(metrics.get(MISMATCH, &labels("NotReady")), Some(1.0));
        assert_eq!(metrics.get(AGE, &labels("NotReady")), Some(50.0));
        assert_eq!(
            metrics.get(MISMATCH, &labels("Unreported")),
            Some(1.0),
            "an object nothing has ever said anything about is not healthy"
        );
    }

    #[tokio::test]
    async fn the_age_is_the_oldest_and_not_the_average() {
        // A hundred objects converging normally and one stuck since Tuesday
        // must not average into a number nobody pages on.
        let store = store().await;
        for (id, at) in [("new", 90_000u64), ("ancient", 1_000)] {
            put(&store, id, |i| {
                i.meta.generation = 2;
                i.status.observed_generation = 1;
                set_condition(&mut i.status.conditions, Condition::ready(1));
                i.status.conditions[0].last_transition = Timestamp(at);
            })
            .await;
        }
        let metrics = Metrics::new();
        scan("instances", &store, &metrics, Timestamp(100_000))
            .await
            .unwrap();
        assert_eq!(
            metrics.get(AGE, &[("type", "instances"), ("reason", "Unconverged")]),
            Some(99.0)
        );
    }

    #[tokio::test]
    async fn a_divergence_that_healed_stops_being_reported() {
        let store = store().await;
        put(&store, "i1", |i| {
            i.meta.generation = 2;
            i.status.observed_generation = 1;
        })
        .await;
        let metrics = Metrics::new();
        scan("instances", &store, &metrics, Timestamp(1_000))
            .await
            .unwrap();
        assert!(
            metrics
                .get(
                    MISMATCH,
                    &[("type", "instances"), ("reason", "Unconverged")]
                )
                .is_some()
        );

        let stored = store
            .get("projects/p1/instances/i1")
            .await
            .unwrap()
            .unwrap();
        store
            .delete(
                "projects/p1/instances/i1",
                stored.meta.revision,
                &velstra_cloud_model::access::Writer::controller("drift"),
            )
            .await
            .unwrap();

        scan("instances", &store, &metrics, Timestamp(2_000))
            .await
            .unwrap();
        assert_eq!(
            metrics.get(
                MISMATCH,
                &[("type", "instances"), ("reason", "Unconverged")]
            ),
            None,
            "the dashboard still shows a divergence that healed"
        );
    }
}
