//! The controller half of the finalizer dance.
//!
//! Two writes, in a fixed order, and the order is the safety property: the
//! guard goes on before any node can be told to open the volume, and the object
//! goes away only once every holder has said it has let go. Everything between
//! those two moments is the node's business, decided by
//! [`velstra_cloud_model::reconcile::reconcile_attachment`].
//!
//! What this prevents is one thing, and it is the thing that eats data: two
//! nodes with one RBD image open. A `spec` field saying "detached" cannot
//! express "asked to let go, has not yet"; a finalizer can, and it is the node
//! itself that removes it.

use tracing::{info, warn};
use velstra_cloud_model::{
    access::Writer,
    meta::{ConditionStatus, Timestamp, condition, set_condition},
    reach,
    reconcile::{FinalizerStep, OperationProgress, finalizer_step},
    references::stranger_in,
    resources::{
        Attachment, AttachmentSpec, AttachmentStatus, HELD_BY, InstanceSpec, InstanceStatus,
        MINTED_FOR, NODE_RELEASE_FINALIZER, NodeSpec, NodeStatus, OperationSpec, OperationStatus,
        Volume, holds,
    },
    unread::{Told, Unread},
};
use velstra_cloud_store::{Accounted, TypedStore};

use crate::{Error, Result, disk::is_off, runner::Reconciler, status::StatusWriter};

pub struct AttachmentController {
    attachments: TypedStore<AttachmentSpec, AttachmentStatus>,
    /// Read for one field — `status.at`, where the pool put the bytes — which is
    /// mirrored onto the attachment because a node is not told about volumes.
    volumes: TypedStore<
        velstra_cloud_model::resources::VolumeSpec,
        velstra_cloud_model::resources::VolumeStatus,
    >,
    /// Read for one field too — `spec.volumeCeiling`, the most any one volume
    /// in a pool may take — for the same reason and by the same route.
    pools: Option<
        TypedStore<
            velstra_cloud_model::resources::PoolSpec,
            velstra_cloud_model::resources::PoolStatus,
        >,
    >,
    /// Read for a node that will never say that it has let go.
    guests: Option<Guests>,
    /// Where whoever asked for an attachment reads why it is not there any more.
    asked: Option<Asked>,
}

struct Asked {
    operations: TypedStore<OperationSpec, OperationStatus>,
    status: StatusWriter<OperationSpec, OperationStatus>,
}

struct Guests {
    instances: TypedStore<InstanceSpec, InstanceStatus>,
    nodes: TypedStore<NodeSpec, NodeStatus>,
}

impl AttachmentController {
    pub fn new(
        attachments: TypedStore<AttachmentSpec, AttachmentStatus>,
        volumes: TypedStore<
            velstra_cloud_model::resources::VolumeSpec,
            velstra_cloud_model::resources::VolumeStatus,
        >,
    ) -> Self {
        Self {
            attachments,
            volumes,
            pools: None,
            guests: None,
            asked: None,
        }
    }

    /// Without them an attachment on its way out waits for its node, whatever has
    /// become of that.
    pub fn with_guests(
        mut self,
        instances: TypedStore<InstanceSpec, InstanceStatus>,
        nodes: TypedStore<NodeSpec, NodeStatus>,
    ) -> Self {
        self.guests = Some(Guests { instances, nodes });
        self
    }

    /// Where to say why an attachment that somebody made is not there any more.
    pub fn with_operations(
        mut self,
        operations: TypedStore<OperationSpec, OperationStatus>,
        status: StatusWriter<OperationSpec, OperationStatus>,
    ) -> Self {
        self.asked = Some(Asked { operations, status });
        self
    }

    /// End the operation that made this attachment with the reason why it goes. The
    /// object itself cannot say it. No guest is named: it may be anybody's.
    async fn say_why_it_goes(&self, attachment: &Attachment) -> Result<()> {
        let Some(Asked { operations, status }) = &self.asked else {
            return Ok(());
        };
        // Its guest says it for one that was made for a list.
        if attachment.meta.labels.contains_key(MINTED_FOR) {
            return Ok(());
        }
        let name = attachment.meta.name.to_string();
        let open = operations.list().await?;
        let open = open
            .iter()
            .filter(|o| !o.status.done && o.spec.target == name);
        for operation in open {
            let why = format!(
                "InUse: {} is in use, so this attachment was removed again. Attach the volume \
                 once it is free",
                attachment.spec.volume
            );
            let said = OperationProgress {
                done: true,
                error: Some(why),
            };
            let mut next = operation.clone();
            let generation = operation.meta.generation;
            set_condition(
                &mut next.status.conditions,
                said.ready_condition(generation),
            );
            next.status.done = said.done;
            next.status.error = said.error;
            next.status.observed_generation = generation;
            next.status.finished_at = Some(Timestamp::now());
            status.write(operation, &next).await?;
        }
        Ok(())
    }

    /// Whether the guest is gone and the node that would have to answer is confirmed
    /// to be off.
    ///
    /// While the guest is there, its attachments go where it goes, and the node that
    /// has it closes the volume: see [`crate::disk`]. That a node is silent is no
    /// answer.
    async fn nobody_has_it_any_more(&self, attachment: &Attachment) -> Result<bool> {
        let Some(Guests { instances, nodes }) = &self.guests else {
            return Ok(false);
        };
        if instances.exists(&attachment.spec.instance).await? {
            return Ok(false);
        }
        let holder = attachment.status.node.as_deref();
        is_off(nodes, holder.unwrap_or(&attachment.spec.node)).await
    }

    /// Where the ceiling comes from.
    ///
    /// Optional so every existing caller and test keeps working: without it a
    /// volume's own limits are mirrored unchanged, which is what a cell with
    /// no ceilings does anyway.
    pub fn with_pools(
        mut self,
        pools: TypedStore<
            velstra_cloud_model::resources::PoolSpec,
            velstra_cloud_model::resources::PoolStatus,
        >,
    ) -> Self {
        self.pools = Some(pools);
        self
    }

    /// Copy `volume.status.at` onto the attachment, when it has changed.
    ///
    /// Returns whether it wrote, so the finalizer dance below is not run on a
    /// pass that has already written.
    ///
    /// Why this and not a read on the node: a node agent is told about the
    /// collections it is assigned, and volumes are a *pool's*. Widening that so
    /// a node could read every project's volumes to learn one string would be a
    /// large hole for a small fact. The fact comes to the node instead, on an
    /// object it already holds — the same move the node field itself makes.
    ///
    /// Only the attachment that holds the volume gets it. See [`Self::holder_of`].
    async fn mirror_the_place(&self, attachment: &Attachment) -> Result<bool> {
        // What is behind the volume of somebody else is not for this node.
        if attachment.meta.is_deleting() || stranger_in(attachment).is_some() {
            return Ok(false);
        }
        let volume = self.volumes.get(&attachment.spec.volume).await?;
        let holder = match &volume {
            Some(volume) => self.holder_of(volume, attachment).await?,
            None => None,
        };
        if let Some(holder) = &holder {
            let name = attachment.meta.name.to_string();
            if attachment.spec.at.is_empty() {
                // No node was ever told where the volume is, and only this controller
                // tells it: the revision says that it has not in the meantime.
                self.say_why_it_goes(attachment).await?;
                let who = Writer::controller("attachment");
                let revision = attachment.meta.revision;
                self.attachments.delete(&name, revision, &who).await?;
                info!(attachment = name, %holder, "another attachment has the volume");
                return Ok(true);
            }
            // Both may be open, so none is taken from its guest. An alert names them.
            warn!(attachment = name, %holder, "two attachments have one volume");
        }
        let at = volume
            .as_ref()
            .and_then(|v| v.status.at.clone())
            .unwrap_or_default();
        // The same move as `at`, and it has to happen here for the same
        // reason: the node is told about neither the volume nor its pool, and
        // both are needed to know what this disk may take. While the pools
        // cannot be read the disk keeps the limits it has: a ceiling nobody can
        // read is neither a reason to throttle somebody to zero nor one to take
        // the throttle off.
        //
        // The same for which node alone reaches the pool.
        let its = &attachment.spec;
        let (limits, only_on) = match (&self.pools, volume.as_ref()) {
            (Some(pools), Some(volume)) => {
                let pools = pools.list_accounted().await?;
                // Either spelling: a volume's `spec.pool` is a bare id when a
                // person wrote one and a full name when the API settled it,
                // and the volume controller reads it both ways for the same
                // reason. A lookup that only knew one of them would silently
                // find no ceiling — which reads exactly like a cell that has
                // none.
                let asked = volume.spec.pool.trim();
                let limits = match ceiling_of(&pools, asked) {
                    Ok(ceiling) => {
                        velstra_cloud_model::throttle::effective(volume.spec.limits, ceiling)
                    }
                    // A disk that is open keeps the limits it has. One that is
                    // not opened yet has none to keep, and waits for its own
                    // pool — not for anybody else's.
                    Err(_) if !its.at.is_empty() => its.limits,
                    Err(pool) => {
                        return Err(Error::Refused(format!(
                            "{pool} cannot be read, so it is not known what this disk may take"
                        )));
                    }
                };
                let only_on = match reach::only_on(asked, crate::scheduler::read(&pools)) {
                    Ok(only_on) => only_on,
                    Err(_) if !its.at.is_empty() => its.only_on.clone(),
                    Err(pool) => {
                        return Err(Error::Refused(format!(
                            "{pool} cannot be read, so it is not known which nodes reach it"
                        )));
                    }
                };
                (limits, only_on)
            }
            (_, Some(volume)) => (volume.spec.limits, its.only_on.clone()),
            (_, None) => (its.limits, its.only_on.clone()),
        };
        // Only forward for the place: a volume that stops reporting one has not
        // moved, and clearing it under a guest with the disk open would make
        // the next pass refuse to close what it can no longer name. The limits
        // have no such rule — they are a computation over two specs, and both
        // directions are meaningful.
        let place_moved = holder.is_none() && !at.is_empty() && at != attachment.spec.at;
        let limits_moved = limits != attachment.spec.limits;
        let reach_moved = only_on != attachment.spec.only_on;
        if !place_moved && !limits_moved && !reach_moved {
            return Ok(false);
        }
        let mut next = attachment.clone();
        if place_moved {
            next.spec.at = at;
        }
        next.spec.limits = limits;
        next.spec.only_on = only_on;
        // A node opens it from here on, so it is guarded from here on.
        next.meta.add_finalizer(NODE_RELEASE_FINALIZER);
        // A spec change moves the generation — the store refuses one that does
        // not, and it is right to: an observer comparing `observedGeneration`
        // against a spec that changed underneath it would report on a shape it
        // never saw. The port controller bumps it for `spec.node` for the same
        // reason.
        next.meta.generation += 1;
        self.attachments
            .update(&next, &Writer::controller("attachment"))
            .await?;
        Ok(true)
    }
}

impl AttachmentController {
    /// The other attachment that has this volume, or `None` when it is this one's.
    ///
    /// The volume names its holder, and that is written against the revision that was
    /// read, so of two that ask at the same moment one gets it, whoever asks for them.
    /// It stays the holder until it is no longer stored, and a place can only be
    /// written on an attachment that is.
    async fn holder_of(&self, volume: &Volume, attachment: &Attachment) -> Result<Option<String>> {
        let mine = holds(&attachment.meta);
        if let Some(said) = volume.meta.labels.get(HELD_BY) {
            if *said == mine {
                return Ok(None);
            }
            let name = said.split_once('@').map_or(said.as_str(), |(name, _)| name);
            // One that is stored and cannot be read is there all the same.
            if self.attachments.exists(name).await? {
                let holder = self.attachments.get(name).await?;
                if holder.is_none_or(|holder| holds(&holder.meta) == *said) {
                    return Ok(Some(name.to_string()));
                }
            }
        }
        // Nobody is named, or somebody who is gone. That includes a volume that was
        // attached before volumes said so.
        let found = self.attachments.list_accounted().await?;
        let its = &attachment.spec.volume;
        let is_other = |a: &&Attachment| {
            a.spec.volume == *its && a.meta.uid != attachment.meta.uid && !a.spec.at.is_empty()
        };
        if let Some(other) = found.objects.iter().find(is_other) {
            return Ok(Some(other.meta.name.to_string()));
        }
        let names_another = |u: &&Unread| match u.part::<String>("spec/volume") {
            Told::Is(volume) => volume == *its,
            Told::Nothing => false,
            Told::Unknown => u.is_beside(its),
        };
        if let Some(unread) = found.unreadable.iter().find(names_another) {
            return Err(Error::Refused(format!(
                "{unread} cannot be read, so it is not known whether it has {its}"
            )));
        }
        let mut next = volume.clone();
        next.meta.labels.insert(HELD_BY.to_string(), mine);
        self.volumes
            .update(&next, &Writer::controller("attachment"))
            .await?;
        Ok(None)
    }
}

/// What the pool a volume names allows one volume to take, or the pool, when it
/// is there and does not say. A pool that does not exist sets no ceiling.
fn ceiling_of(
    pools: &Accounted<
        velstra_cloud_model::resources::PoolSpec,
        velstra_cloud_model::resources::PoolStatus,
    >,
    asked: &str,
) -> std::result::Result<velstra_cloud_model::throttle::Limits, String> {
    let named = |name: &str| name == asked || name.rsplit('/').next() == Some(asked);
    if asked.is_empty() {
        return Ok(Default::default());
    }
    let mut readable = pools.objects.iter();
    if let Some(pool) = readable.find(|p| named(&p.meta.name.to_string())) {
        return Ok(pool.spec.volume_ceiling);
    }
    let Some(pool) = pools.unreadable.iter().find(|p| named(&p.name)) else {
        return Ok(Default::default());
    };
    match pool.part("spec/volume_ceiling") {
        Told::Is(ceiling) => Ok(ceiling),
        _ => Err(pool.name.clone()),
    }
}

impl Reconciler for AttachmentController {
    type Spec = AttachmentSpec;
    type Status = AttachmentStatus;

    fn name(&self) -> &'static str {
        "attachment"
    }

    /// Its guard is kept.
    fn asks_what_it_names(&self) -> bool {
        true
    }

    async fn reconcile(&self, name: &str, object: Option<&Attachment>) -> Result<()> {
        let Some(attachment) = object else {
            return Ok(());
        };

        if self.mirror_the_place(attachment).await? {
            return Ok(());
        }

        match finalizer_step(&attachment.meta, NODE_RELEASE_FINALIZER) {
            FinalizerStep::Add => {
                let mut next = attachment.clone();
                next.meta.add_finalizer(NODE_RELEASE_FINALIZER);
                self.attachments
                    .update(&next, &Writer::controller("attachment"))
                    .await?;
                Ok(())
            }
            FinalizerStep::Delete => {
                // Everybody has let go. The delete is conditional on the
                // revision, so an attachment that gained a finalizer between
                // the read and now survives instead of being torn out from
                // under whoever added it.
                self.attachments
                    .delete(
                        name,
                        attachment.meta.revision,
                        &velstra_cloud_model::access::Writer::controller("attachment"),
                    )
                    .await?;
                info!(attachment = name, "released");
                Ok(())
            }
            FinalizerStep::Wait => {
                // Deleting, and still guarded. This arm used to be `Ok(())`,
                // and nothing anywhere else took the finalizer off — so an
                // attachment the node had closed and reported `Released` on sat
                // in the store for ever, carrying its `deletedAt`. That is not
                // only an object nobody can be rid of: a volume cannot be
                // deleted while an attachment names it, so one detach that never
                // completed made its volume undeletable too.
                //
                // It survived because the test for the second half removed the
                // finalizer by hand to get to the case it was interested in,
                // which is exactly the shape of a test that would pass with the
                // code under it deleted.
                if !attachment.meta.is_deleting() {
                    return Ok(());
                }
                if !node_has_let_go(attachment) && !self.nobody_has_it_any_more(attachment).await? {
                    return Ok(());
                }
                let mut next = attachment.clone();
                next.meta.remove_finalizer(NODE_RELEASE_FINALIZER);
                self.attachments
                    .update(&next, &Writer::controller("attachment"))
                    .await?;
                info!(attachment = name, "no node has it open; the guard is off");
                Ok(())
            }
        }
    }
}

/// Whether the node has said it holds nothing of this attachment any more.
///
/// Read from the condition the node writes, never inferred from
/// `status.attached`. An attachment that never opened has `attached == false`
/// too, and treating that as "let go" would take the record away while a node
/// was part way through opening the image — which is the one case where two
/// nodes end up with one volume open, and that eats data.
fn node_has_let_go(attachment: &Attachment) -> bool {
    condition(&attachment.status.conditions, "Released")
        .is_some_and(|c| c.status == ConditionStatus::True)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use velstra_cloud_model::{
        meta::{Meta, Placement, ResourceName},
        resources::Resource,
    };
    use velstra_cloud_store::{MemoryStore, Store};

    use super::*;

    async fn fixture() -> (
        Arc<MemoryStore>,
        TypedStore<AttachmentSpec, AttachmentStatus>,
        AttachmentController,
    ) {
        let raw = Arc::new(MemoryStore::new());
        let store: TypedStore<AttachmentSpec, AttachmentStatus> =
            TypedStore::new(raw.clone(), "cell-1", "attachments");
        let controller = AttachmentController::new(
            store.clone(),
            TypedStore::new(raw.clone(), "cell-1", "volumes"),
        );
        let a = Resource::new(
            Meta::new(
                ResourceName::parse("projects/p1/attachments/a1").unwrap(),
                Placement::new("eu", "cell-1"),
            ),
            AttachmentSpec {
                volume: "projects/p1/volumes/v1".into(),
                instance: "projects/p1/instances/i1".into(),
                node: "node-a".into(),
                at: String::new(),
                read_only: false,
                limits: Default::default(),
                only_on: None,
            },
            AttachmentStatus::default(),
        );
        store
            .create(
                &a,
                &velstra_cloud_model::access::Writer::controller("attachment"),
            )
            .await
            .unwrap();
        (raw, store, controller)
    }

    async fn reload(store: &TypedStore<AttachmentSpec, AttachmentStatus>) -> Option<Attachment> {
        store.get("projects/p1/attachments/a1").await.unwrap()
    }

    #[tokio::test]
    async fn the_guard_goes_on_before_anything_can_depend_on_it() {
        let (_, store, controller) = fixture().await;
        let a = reload(&store).await.unwrap();
        controller
            .reconcile("projects/p1/attachments/a1", Some(&a))
            .await
            .unwrap();
        assert!(
            reload(&store)
                .await
                .unwrap()
                .meta
                .has_finalizer(NODE_RELEASE_FINALIZER)
        );
    }

    /// A node opens the volume as soon as it reads the place.
    #[tokio::test]
    async fn the_guard_comes_with_the_place() {
        let (raw, store, controller) = fixture().await;
        let name = ResourceName::parse("projects/p1/volumes/v1").unwrap();
        let mut volume = velstra_cloud_model::resources::Volume::new(
            Meta::new(name, Placement::new("eu", "cell-1")),
            Default::default(),
            Default::default(),
        );
        volume.status.at = Some("/srv/pool/v1.qcow2".into());
        TypedStore::new(raw, "cell-1", "volumes")
            .create(&volume, &Writer::controller("test"))
            .await
            .unwrap();
        let a = reload(&store).await.unwrap();
        let name = "projects/p1/attachments/a1";
        controller.reconcile(name, Some(&a)).await.unwrap();
        let a = reload(&store).await.unwrap();
        assert!(!a.spec.at.is_empty() && a.meta.has_finalizer(NODE_RELEASE_FINALIZER));
    }

    /// The holder is decided by one write on the volume. Whoever is named keeps it over
    /// every pause, until it is no longer stored; one of the same name is another one.
    #[tokio::test]
    async fn a_volume_is_given_to_one_attachment() {
        let (raw, store, controller) = fixture().await;
        let volumes = TypedStore::new(raw, "cell-1", "volumes");
        let test = Writer::controller("test");
        let volume = "projects/p1/volumes/v1";
        let mut made = Volume::new(
            Meta::new(
                ResourceName::parse(volume).unwrap(),
                Placement::new("eu", "cell-1"),
            ),
            Default::default(),
            Default::default(),
        );
        made.status.at = Some("/srv/pool/v1.qcow2".into());
        volumes.create(&made, &test).await.unwrap();
        let (first, second) = ("projects/p1/attachments/a1", "projects/p1/attachments/a2");
        let make = async || {
            let mut other = store.get(first).await.unwrap().unwrap();
            let name = ResourceName::parse(second).unwrap();
            other.meta = Meta::new(name, Placement::new("eu", "cell-1"));
            other.spec.at = String::new();
            store.create(&other, &test).await.unwrap();
        };
        make().await;
        // Named, and stopped before it wrote the place.
        let a = store.get(first).await.unwrap().unwrap();
        let before = volumes.get(volume).await.unwrap().unwrap();
        assert_eq!(controller.holder_of(&before, &a).await.unwrap(), None);
        // The other one comes with what it read before that, and then anew.
        let b = store.get(second).await.unwrap().unwrap();
        assert!(controller.holder_of(&before, &b).await.is_err());
        controller.reconcile(second, Some(&b)).await.unwrap();
        assert!(store.get(second).await.unwrap().is_none());
        // Back, the first one gets its place.
        controller.reconcile(first, Some(&a)).await.unwrap();
        let a = store.get(first).await.unwrap().unwrap();
        assert!(!a.spec.at.is_empty());
        // On its way out it still has it.
        let mut leaves = a.clone();
        leaves.meta.deleted_at = Some(Timestamp::now());
        store.update(&leaves, &test).await.unwrap();
        make().await;
        let b = store.get(second).await.unwrap().unwrap();
        controller.reconcile(second, Some(&b)).await.unwrap();
        assert!(store.get(second).await.unwrap().is_none());
        // Gone, it has not, also when there is another one of its name.
        let a = store.get(first).await.unwrap().unwrap();
        store.delete(first, a.meta.revision, &test).await.unwrap();
        let mut namesake = a.clone();
        let name = ResourceName::parse(first).unwrap();
        namesake.meta = Meta::new(name, Placement::new("eu", "cell-1"));
        namesake.spec.at = String::new();
        store.create(&namesake, &test).await.unwrap();
        make().await;
        let b = store.get(second).await.unwrap().unwrap();
        controller.reconcile(second, Some(&b)).await.unwrap();
        assert!(!store.get(second).await.unwrap().unwrap().spec.at.is_empty());
        let namesake = store.get(first).await.unwrap().unwrap();
        controller.reconcile(first, Some(&namesake)).await.unwrap();
        assert!(store.get(first).await.unwrap().is_none());
    }

    /// One that had its place before volumes named their holder is the holder.
    #[tokio::test]
    async fn an_attachment_from_before_keeps_the_volume() {
        let (raw, store, controller) = fixture().await;
        let test = Writer::controller("test");
        let volumes = TypedStore::new(raw, "cell-1", "volumes");
        let mut volume = Volume::new(
            Meta::new(
                ResourceName::parse("projects/p1/volumes/v1").unwrap(),
                Placement::new("eu", "cell-1"),
            ),
            Default::default(),
            Default::default(),
        );
        volume.status.at = Some("/srv/pool/v1.qcow2".into());
        volumes.create(&volume, &test).await.unwrap();
        let first = "projects/p1/attachments/a1";
        let mut a = store.get(first).await.unwrap().unwrap();
        a.spec.at = "/srv/pool/v1.qcow2".into();
        a.meta.generation += 1;
        store.update(&a, &test).await.unwrap();
        let second = "projects/p1/attachments/a2";
        a.meta = Meta::new(
            ResourceName::parse(second).unwrap(),
            Placement::new("eu", "cell-1"),
        );
        a.spec.at = String::new();
        store.create(&a, &test).await.unwrap();
        // The new one is looked at first.
        let b = store.get(second).await.unwrap().unwrap();
        controller.reconcile(second, Some(&b)).await.unwrap();
        assert!(store.get(second).await.unwrap().is_none());
        assert!(store.get(first).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn an_object_a_node_still_holds_does_not_go() {
        // The failure this prevents: the record of the attachment disappearing
        // while the node still has the image open, after which nothing in the
        // system knows it must be closed before it can be opened elsewhere.
        let (_, store, controller) = fixture().await;
        let a = reload(&store).await.unwrap();
        controller
            .reconcile("projects/p1/attachments/a1", Some(&a))
            .await
            .unwrap();

        let mut deleting = reload(&store).await.unwrap();
        deleting.meta.deleted_at = Some(Timestamp::now());
        store
            .update(&deleting, &Writer::controller("api"))
            .await
            .unwrap();

        let held = reload(&store).await.unwrap();
        controller
            .reconcile("projects/p1/attachments/a1", Some(&held))
            .await
            .unwrap();
        assert!(
            reload(&store).await.is_some(),
            "the object went while a node held it"
        );

        let mut released = reload(&store).await.unwrap();
        released.meta.remove_finalizer(NODE_RELEASE_FINALIZER);
        store
            .update(&released, &Writer::controller("node-release"))
            .await
            .unwrap();

        let free = reload(&store).await.unwrap();
        controller
            .reconcile("projects/p1/attachments/a1", Some(&free))
            .await
            .unwrap();
        assert!(
            reload(&store).await.is_none(),
            "a fully released object stayed"
        );
    }

    /// The node that had it is lost for good. Its silence is no answer; that somebody
    /// has confirmed that it is off is one, once the guest is gone as well.
    #[tokio::test]
    async fn an_attachment_of_a_lost_node_goes_once_that_node_is_confirmed_off() {
        for (is_confirmed, has_its_guest) in [(false, false), (true, true), (true, false)] {
            let (raw, store, controller) = fixture().await;
            let name = "projects/p1/attachments/a1";
            let test = Writer::controller("test");
            let instances = TypedStore::new(raw.clone(), "cell-1", "instances");
            let nodes: TypedStore<NodeSpec, NodeStatus> =
                TypedStore::new(raw.clone(), "cell-1", "nodes");
            let controller = controller.with_guests(instances.clone(), nodes.clone());
            let meta = |name: &str| {
                let name = ResourceName::parse(name).unwrap();
                Meta::new(name, Placement::new("eu", "cell-1"))
            };

            let heard = Timestamp(1_000);
            let mut node = Resource::new(
                meta("nodes/node-a"),
                NodeSpec::default(),
                NodeStatus {
                    last_heartbeat: heard,
                    ..Default::default()
                },
            );
            if is_confirmed {
                let label = velstra_cloud_model::ha::FENCED_HEARTBEAT_LABEL;
                node.meta.labels.insert(label.into(), heard.0.to_string());
            }
            nodes.create(&node, &test).await.unwrap();
            if has_its_guest {
                let guest: velstra_cloud_model::resources::Instance = Resource::new(
                    meta("projects/p1/instances/i1"),
                    Default::default(),
                    Default::default(),
                );
                instances.create(&guest, &test).await.unwrap();
            }
            let mut held = reload(&store).await.unwrap();
            held.meta.add_finalizer(NODE_RELEASE_FINALIZER);
            held.meta.deleted_at = Some(Timestamp::now());
            store.update(&held, &test).await.unwrap();
            let mut held = reload(&store).await.unwrap();
            held.status.node = Some("node-a".into());
            held.status.attached = true;
            store.update(&held, &Writer::agent("node-a")).await.unwrap();

            for _ in 0..3 {
                if let Some(held) = reload(&store).await {
                    controller.reconcile(name, Some(&held)).await.unwrap();
                }
            }
            let is_gone = reload(&store).await.is_none();
            assert_eq!(is_gone, is_confirmed && !has_its_guest);
        }
    }

    #[tokio::test]
    async fn a_settled_attachment_is_reconciled_without_writing() {
        let (raw, store, controller) = fixture().await;
        let a = reload(&store).await.unwrap();
        controller
            .reconcile("projects/p1/attachments/a1", Some(&a))
            .await
            .unwrap();

        let settled = reload(&store).await.unwrap();
        let revision = raw.revision().await.unwrap();
        controller
            .reconcile("projects/p1/attachments/a1", Some(&settled))
            .await
            .unwrap();
        assert_eq!(raw.revision().await.unwrap(), revision);
    }

    #[tokio::test]
    async fn an_object_that_is_already_gone_is_not_an_error() {
        let (_, _, controller) = fixture().await;
        controller
            .reconcile("projects/p1/attachments/gone", None)
            .await
            .unwrap();
    }
}

#[cfg(test)]
mod release_tests {
    use std::sync::Arc;

    use velstra_cloud_model::{
        meta::{Condition, Meta, Placement, ResourceName, Timestamp, set_condition},
        resources::Resource,
    };
    use velstra_cloud_store::{MemoryStore, Store};

    use super::*;

    const NAME: &str = "projects/p1/attachments/a1";

    async fn fixture() -> (
        TypedStore<AttachmentSpec, AttachmentStatus>,
        AttachmentController,
    ) {
        let raw: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let store: TypedStore<AttachmentSpec, AttachmentStatus> =
            TypedStore::new(raw.clone(), "cell-1", "attachments");
        let controller = AttachmentController::new(
            store.clone(),
            TypedStore::new(raw.clone(), "cell-1", "volumes"),
        );
        store
            .create(
                &Resource::new(
                    Meta::new(
                        ResourceName::parse(NAME).unwrap(),
                        Placement::new("eu", "cell-1"),
                    ),
                    AttachmentSpec {
                        volume: "projects/p1/volumes/v1".into(),
                        instance: "projects/p1/instances/i1".into(),
                        node: "node-a".into(),
                        at: String::new(),
                        read_only: false,
                        limits: Default::default(),
                        only_on: None,
                    },
                    AttachmentStatus::default(),
                ),
                &velstra_cloud_model::access::Writer::controller("attachment"),
            )
            .await
            .unwrap();
        (store, controller)
    }

    async fn pass(
        controller: &AttachmentController,
        store: &TypedStore<AttachmentSpec, AttachmentStatus>,
    ) {
        let object = store.get(NAME).await.unwrap();
        controller.reconcile(NAME, object.as_ref()).await.unwrap();
    }

    #[tokio::test]
    async fn an_attachment_the_node_has_let_go_of_is_deleted() {
        // Nothing used to take this finalizer off, so a detach never finished
        // and the volume underneath could never be deleted either.
        let (store, controller) = fixture().await;
        pass(&controller, &store).await;

        let mut deleting = store.get(NAME).await.unwrap().unwrap();
        deleting.meta.deleted_at = Some(Timestamp::now());
        store
            .update(&deleting, &Writer::controller("api"))
            .await
            .unwrap();

        let mut released = store.get(NAME).await.unwrap().unwrap();
        released.status.node = Some("node-a".into());
        set_condition(
            &mut released.status.conditions,
            Condition::new(
                "Released",
                ConditionStatus::True,
                "Released",
                "this node no longer has the volume open",
                released.meta.generation,
            ),
        );
        store
            .update(&released, &Writer::agent("node-a"))
            .await
            .unwrap();

        // One pass takes the guard off, the next takes the object.
        pass(&controller, &store).await;
        pass(&controller, &store).await;
        assert!(
            store.get(NAME).await.unwrap().is_none(),
            "the node let go and the attachment stayed for ever"
        );
    }

    #[tokio::test]
    async fn a_node_that_has_not_reported_keeps_the_guard_on() {
        // `Released` absent is not `Released == False`. Two nodes with one RBD
        // image open is what this whole dance exists to prevent.
        let (store, controller) = fixture().await;
        pass(&controller, &store).await;
        let mut deleting = store.get(NAME).await.unwrap().unwrap();
        deleting.meta.deleted_at = Some(Timestamp::now());
        store
            .update(&deleting, &Writer::controller("api"))
            .await
            .unwrap();
        for _ in 0..3 {
            pass(&controller, &store).await;
        }
        assert!(
            store.get(NAME).await.unwrap().is_some(),
            "a silent node was taken for a node that had let go"
        );
    }
}

#[cfg(test)]
mod telling_the_node_where_the_bytes_are {
    use std::sync::Arc;

    use velstra_cloud_model::{
        meta::{Meta, Placement, ResourceName},
        resources::{Volume, VolumeSpec, VolumeStatus},
    };
    use velstra_cloud_store::{MemoryStore, Store};

    use super::*;

    const ATTACHMENT: &str = "projects/p1/attachments/db-data";
    const VOLUME: &str = "projects/p1/volumes/data";
    const PLACE: &str = "/srv/velstra/pool/projects~p1~volumes~data.qcow2";

    fn meta(name: &str) -> Meta {
        Meta::new(
            ResourceName::parse(name).unwrap(),
            Placement::new("eu-central", "cell-1"),
        )
    }

    async fn cell() -> (
        AttachmentController,
        TypedStore<AttachmentSpec, AttachmentStatus>,
        TypedStore<VolumeSpec, VolumeStatus>,
    ) {
        let raw: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let attachments = TypedStore::new(raw.clone(), "cell-1", "attachments");
        let volumes: TypedStore<VolumeSpec, VolumeStatus> =
            TypedStore::new(raw.clone(), "cell-1", "volumes");
        (
            AttachmentController::new(attachments.clone(), volumes.clone()),
            attachments,
            volumes,
        )
    }

    async fn an_attachment(store: &TypedStore<AttachmentSpec, AttachmentStatus>) -> Attachment {
        let object = velstra_cloud_model::Resource::new(
            meta(ATTACHMENT),
            AttachmentSpec {
                volume: VOLUME.into(),
                instance: "projects/p1/instances/db".into(),
                node: "nodes/n1".into(),
                at: String::new(),
                read_only: false,
                limits: Default::default(),
                only_on: None,
            },
            AttachmentStatus::default(),
        );
        store
            .create(&object, &Writer::controller("test"))
            .await
            .unwrap();
        // Read back: the stored revision is what a later update is checked
        // against, and the object handed to `create` still carries zero.
        //
        // The finalizer goes on here too, so the mirror below is exercised on
        // the same shape a live pass sees — the guard runs first and returns,
        // and only the pass after it reaches the place.
        let stored = store.get(ATTACHMENT).await.unwrap().unwrap();
        controller_free_finalizer(store, &stored).await
    }

    /// Put the release guard on, as the controller's first pass does, and hand
    /// back what is stored afterwards.
    async fn controller_free_finalizer(
        store: &TypedStore<AttachmentSpec, AttachmentStatus>,
        attachment: &Attachment,
    ) -> Attachment {
        let mut next = attachment.clone();
        next.meta
            .add_finalizer(velstra_cloud_model::resources::NODE_RELEASE_FINALIZER);
        store
            .update(&next, &Writer::controller("test"))
            .await
            .unwrap();
        store.get(ATTACHMENT).await.unwrap().unwrap()
    }

    async fn cell_with_pools() -> (
        AttachmentController,
        TypedStore<AttachmentSpec, AttachmentStatus>,
        TypedStore<VolumeSpec, VolumeStatus>,
        TypedStore<
            velstra_cloud_model::resources::PoolSpec,
            velstra_cloud_model::resources::PoolStatus,
        >,
    ) {
        let raw: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let attachments = TypedStore::new(raw.clone(), "cell-1", "attachments");
        let volumes: TypedStore<VolumeSpec, VolumeStatus> =
            TypedStore::new(raw.clone(), "cell-1", "volumes");
        let pools = TypedStore::new(raw.clone(), "cell-1", "pools");
        (
            AttachmentController::new(attachments.clone(), volumes.clone())
                .with_pools(pools.clone()),
            attachments,
            volumes,
            pools,
        )
    }

    async fn a_placed_volume_wanting(
        store: &TypedStore<VolumeSpec, VolumeStatus>,
        limits: velstra_cloud_model::throttle::Limits,
    ) {
        let object: Volume = velstra_cloud_model::Resource::new(
            meta(VOLUME),
            VolumeSpec {
                size_gib: 2,
                // The bare id, which is what a person writes and what the API
                // stores when it settles one. The full name is the other
                // spelling and both have to resolve.
                pool: "rbd".into(),
                limits,
                ..Default::default()
            },
            VolumeStatus {
                provisioned: true,
                at: Some(PLACE.into()),
                ..Default::default()
            },
        );
        store
            .create(&object, &Writer::controller("test"))
            .await
            .unwrap();
    }

    async fn a_pool_with_ceiling(
        store: &TypedStore<
            velstra_cloud_model::resources::PoolSpec,
            velstra_cloud_model::resources::PoolStatus,
        >,
        volume_ceiling: velstra_cloud_model::throttle::Limits,
    ) {
        let object = velstra_cloud_model::Resource::new(
            meta("pools/rbd"),
            velstra_cloud_model::resources::PoolSpec {
                scope: Default::default(),
                backend: Default::default(),
                backend_target: String::new(),
                thin_pool: String::new(),
                accepting: true,
                volume_ceiling,
                ..Default::default()
            },
            velstra_cloud_model::resources::PoolStatus::default(),
        );
        store
            .create(&object, &Writer::controller("test"))
            .await
            .unwrap();
    }

    async fn a_placed_volume(store: &TypedStore<VolumeSpec, VolumeStatus>) {
        let object: Volume = velstra_cloud_model::Resource::new(
            meta(VOLUME),
            VolumeSpec {
                size_gib: 2,
                ..Default::default()
            },
            VolumeStatus {
                provisioned: true,
                at: Some(PLACE.into()),
                ..Default::default()
            },
        );
        store
            .create(&object, &Writer::controller("test"))
            .await
            .unwrap();
    }

    /// The ceiling an operator set on the pool reaches the guest's disk.
    ///
    /// Three objects and two of them the node never sees: the volume says what
    /// it wants, the pool says the most it may have, and the node is told
    /// neither. The settled number has to be computed where both are readable
    /// and mirrored onto the object the node does hold — the same move
    /// `spec.at` makes, and for the same reason.
    #[tokio::test]
    async fn the_pools_ceiling_reaches_the_node_on_the_attachment() {
        let (controller, attachments, volumes, pools) = cell_with_pools().await;
        let attachment = an_attachment(&attachments).await;
        a_placed_volume_wanting(
            &volumes,
            velstra_cloud_model::throttle::Limits {
                iops: 50_000,
                read_mibps: 0,
                write_mibps: 4_000,
            },
        )
        .await;
        a_pool_with_ceiling(
            &pools,
            velstra_cloud_model::throttle::Limits {
                iops: 5_000,
                read_mibps: 200,
                write_mibps: 100,
            },
        )
        .await;

        controller
            .reconcile(ATTACHMENT, Some(&attachment))
            .await
            .unwrap();

        let after = attachments.get(ATTACHMENT).await.unwrap().unwrap();
        assert_eq!(
            after.spec.limits,
            velstra_cloud_model::throttle::Limits {
                // Asked for ten times the ceiling: brought down to it.
                iops: 5_000,
                // Asked for nothing: gets the ceiling, which is the line the
                // whole mechanism turns on — nobody limits themselves.
                read_mibps: 200,
                write_mibps: 100,
            },
            "the node was not told what this disk may take"
        );
    }

    /// A cell where nobody set a ceiling behaves exactly as it did before any
    /// of this existed: nothing is written, so nothing churns.
    #[tokio::test]
    async fn a_cell_with_no_ceilings_writes_no_limits() {
        let (controller, attachments, volumes, pools) = cell_with_pools().await;
        let attachment = an_attachment(&attachments).await;
        a_placed_volume_wanting(&volumes, Default::default()).await;
        a_pool_with_ceiling(&pools, Default::default()).await;

        controller
            .reconcile(ATTACHMENT, Some(&attachment))
            .await
            .unwrap();

        let after = attachments.get(ATTACHMENT).await.unwrap().unwrap();
        assert!(after.spec.limits.is_unlimited(), "{:?}", after.spec.limits);
    }

    /// Which node alone reaches the pool goes the same way, also to an attachment that
    /// is there already, and is taken back when the pool is on all of them.
    #[tokio::test]
    async fn the_node_of_a_pool_reaches_the_attachment() {
        let (controller, attachments, volumes, pools) = cell_with_pools().await;
        an_attachment(&attachments).await;
        a_placed_volume_wanting(&volumes, Default::default()).await;
        a_pool_with_ceiling(&pools, Default::default()).await;
        let only_on = async |node: &str| {
            let mut pool = pools.get("pools/rbd").await.unwrap().unwrap();
            if pool.spec.node != node {
                pool.spec.node = node.into();
                pool.meta.generation += 1;
                let test = Writer::controller("test");
                pools.update(&pool, &test).await.unwrap();
            }
            for _ in 0..2 {
                let stored = attachments.get(ATTACHMENT).await.unwrap().unwrap();
                let pass = controller.reconcile(ATTACHMENT, Some(&stored)).await;
                pass.unwrap();
            }
            let stored = attachments.get(ATTACHMENT).await.unwrap().unwrap();
            (stored.spec.only_on, stored.meta.generation)
        };
        let (nobody, before) = only_on("").await;
        assert_eq!(nobody, None);
        let (said, after) = only_on("node-a").await;
        let said = said.unwrap();
        assert_eq!((&*said.pool, &*said.node), ("pools/rbd", "node-a"));
        assert_eq!(after, before + 1, "written once");
        assert_eq!(only_on("").await, (None, after + 1));
    }

    #[tokio::test]
    async fn the_place_reaches_the_node_on_the_object_it_already_holds() {
        // A node is not told about volumes — those are a pool's, and
        // `assignment::is_pooled_collection` says so deliberately. So the one
        // field it needs comes to it here.
        //
        // Without this the node built a path out of the guest's directory,
        // `…/instances/<guest>/<volume>`, which nothing ever writes: every
        // attach failed with `No such file or directory` and the attachment sat
        // at `attached: false` for as long as the cell ran.
        let (controller, attachments, volumes) = cell().await;
        let attachment = an_attachment(&attachments).await;
        a_placed_volume(&volumes).await;

        controller
            .reconcile(ATTACHMENT, Some(&attachment))
            .await
            .unwrap();

        let after = attachments.get(ATTACHMENT).await.unwrap().unwrap();
        assert_eq!(after.spec.at, PLACE, "the node was not told where to look");
        assert!(
            after.meta.generation > attachment.meta.generation,
            "a spec change that does not move the generation is refused by the store"
        );
    }

    #[tokio::test]
    async fn a_volume_the_pool_has_not_placed_yet_writes_nothing() {
        // Level-triggered: the ordinary pass writes nothing at all, which is
        // what keeps a settled cell settled — and an empty place written over
        // and over would be a generation bump per pass, for ever.
        let (controller, attachments, _volumes) = cell().await;
        let attachment = an_attachment(&attachments).await;

        controller
            .reconcile(ATTACHMENT, Some(&attachment))
            .await
            .unwrap();

        let after = attachments.get(ATTACHMENT).await.unwrap().unwrap();
        assert!(after.spec.at.is_empty());
        assert_eq!(after.meta.generation, attachment.meta.generation);
    }

    #[tokio::test]
    async fn a_settled_attachment_is_left_alone() {
        let (controller, attachments, volumes) = cell().await;
        let attachment = an_attachment(&attachments).await;
        a_placed_volume(&volumes).await;
        controller
            .reconcile(ATTACHMENT, Some(&attachment))
            .await
            .unwrap();
        let once = attachments.get(ATTACHMENT).await.unwrap().unwrap();

        controller.reconcile(ATTACHMENT, Some(&once)).await.unwrap();
        let twice = attachments.get(ATTACHMENT).await.unwrap().unwrap();
        assert_eq!(
            twice.meta.generation, once.meta.generation,
            "a settled pass wrote anyway"
        );
    }
}
