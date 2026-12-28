//! The disks a guest asked for, made real once it has a node.
//!
//! An attachment is a join — this guest, that volume, opened by that node — and
//! it is right in the model for the reason [`crate::attachment`] gives: a field
//! on either side has two writers and cannot express "asked to let go, has not
//! yet". It is wrong in a *form*, and that is a different question. Asked for a
//! machine with a second disk, a customer had to make the volume, wait for the
//! guest to be placed somewhere, read which node that was, and only then create
//! an attachment naming all three. Three steps, one of them a wait, to say "this
//! machine has this disk".
//!
//! So `InstanceSpec.volumes` names volumes and this makes the attachments.
//!
//! **Why a controller and not the create path.** An attachment names the node
//! holding the guest — derived, so that an attachment naming the wrong node is
//! unrepresentable — and at the moment a guest is created there is no such node.
//! The API cannot answer this request; only something watching can. Which makes
//! it level-triggered by construction: a disk named before the guest is placed
//! attaches when it is placed, a disk added later attaches on the next pass, and
//! nothing here is a step in a sequence that can be half-done.
//!
//! **Why the label.** The rule is "make what `spec.volumes` lists, remove what
//! it no longer lists", and applied to every attachment that rule would tear out
//! one somebody made by hand. On a mounted filesystem that is not an
//! inconvenience, it is data. So this controller marks its own work with
//! [`MINTED_FOR`] and touches nothing else, for ever.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use tracing::{debug, info, warn};
use velstra_cloud_model::{
    Resource,
    access::Writer,
    ha,
    meta::{Meta, ResourceName, Timestamp},
    resources::{
        Attachment, AttachmentSpec, AttachmentStatus, Instance, InstanceSpec, InstanceStatus,
        MINTED_FOR, NODE_RELEASE_FINALIZER, NodeSpec, NodeStatus,
    },
};
use velstra_cloud_store::TypedStore;

use crate::{
    Result,
    runner::{Reconciler, Related},
};

const WHO: &str = "disk";

pub struct DiskController {
    attachments: TypedStore<AttachmentSpec, AttachmentStatus>,
    /// Read to answer one question: is the guest this attachment was made for
    /// still there? See [`DiskController::collect_the_abandoned`].
    instances: TypedStore<InstanceSpec, InstanceStatus>,
    /// Read to answer whether a node that still holds an attachment is off for good.
    nodes: Option<TypedStore<NodeSpec, NodeStatus>>,
    /// Attachments that have a volume some guest waits for, and the guests: they are
    /// looked at again when the attachment is gone. Of the guest's own as well, for as
    /// long as another one may still be given the volume.
    waited_for: Arc<Mutex<BTreeMap<String, BTreeSet<String>>>>,
}

impl DiskController {
    pub fn new(
        attachments: TypedStore<AttachmentSpec, AttachmentStatus>,
        instances: TypedStore<InstanceSpec, InstanceStatus>,
    ) -> Self {
        Self {
            attachments,
            instances,
            nodes: None,
            waited_for: Arc::default(),
        }
    }

    /// Without them the hold of a node ends only by its own word, or with the
    /// recovery of the guest.
    pub fn with_nodes(mut self, nodes: TypedStore<NodeSpec, NodeStatus>) -> Self {
        self.nodes = Some(nodes);
        self
    }
}

/// The attachment a given instance/volume pair gets.
///
/// Derived rather than minted, and that is what makes this idempotent: two
/// passes racing produce the same name, so the loser's create is an
/// `AlreadyExists` — which is the right answer — instead of a second attachment
/// for one disk. The evacuation controller derives a migration's name for the
/// same reason.
/// Every volume this guest needs open, the one it boots from first.
///
/// First because order is what would distinguish them if anything downstream
/// ever read the list positionally: a guest's root disk is the disk it starts
/// from, and a machine that opened its data disks first and its root second
/// would be a machine that boots from the wrong one. Nothing relies on the
/// order today — the agent picks the boot disk out by name — and the day
/// something does, the answer is already here.
///
/// Of its own project, as the API has it: a disk of another one is not opened,
/// whoever stored its name here.
fn boot_first(instance: &Instance) -> Vec<String> {
    let mut all = Vec::with_capacity(instance.spec.volumes.len() + 1);
    if !instance.spec.boot_volume.is_empty() {
        all.push(instance.spec.boot_volume.clone());
    }
    for volume in &instance.spec.volumes {
        if *volume != instance.spec.boot_volume {
            all.push(volume.clone());
        }
    }
    let project = instance.meta.name.project().unwrap_or_default();
    let its = format!("projects/{project}/volumes/");
    all.retain(|volume| {
        let is_its = volume.starts_with(&its);
        if !is_its {
            warn!(instance = %instance.meta.name, %volume, "a disk of another project is not opened");
        }
        is_its
    });
    all
}

pub fn attachment_name(instance: &str, volume: &str) -> Option<String> {
    let i = ResourceName::parse(instance).ok()?;
    let v = ResourceName::parse(volume).ok()?;
    Some(format!("{}/attachments/{}-{}", i.parent()?, i.id(), v.id()))
}

/// Whether an attachment is in the project of the guest it names. The label and
/// the field are both written by people too, and neither reaches further.
fn is_beside(attachment: &Attachment, guest: &str) -> bool {
    ResourceName::parse(guest).is_ok_and(|guest| guest.is_beside(&attachment.meta.name))
}

impl DiskController {
    /// The attachments this controller made for one guest.
    async fn mine(&self, instance: &str) -> Result<Vec<Attachment>> {
        Ok(self
            .attachments
            .list()
            .await?
            .into_iter()
            .filter(|a| a.meta.labels.get(MINTED_FOR).is_some_and(|f| f == instance))
            .filter(|a| is_beside(a, instance))
            .collect())
    }

    /// Attachments this controller made for guests that are no longer there.
    ///
    /// Keyed on the attachments rather than on the instances, because that is
    /// the only direction that finds them: a resync enqueues the objects that
    /// exist, so an instance deleted while this controller was not running is an
    /// instance nothing will ever hand it again — and its attachment sits there
    /// for ever, holding a volume `InUse` that nobody can then delete.
    ///
    /// Cheap on a settled cell: one collection read per pass, no writes.
    async fn collect_the_abandoned(&self) -> Result<()> {
        let mut gone: Vec<String> = Vec::new();
        for attachment in self.attachments.list().await? {
            let Some(guest) = attachment.meta.labels.get(MINTED_FOR) else {
                continue;
            };
            if attachment.meta.is_deleting()
                || gone.contains(guest)
                || !is_beside(&attachment, guest)
            {
                continue;
            }
            // Whether it is there, not whether it can be read: another guest's
            // object in a shape nobody understands is no reason to stop this
            // one's disks, and no reason to take that one's away.
            if !self.instances.exists(guest).await? {
                gone.push(guest.clone());
            }
        }
        for guest in gone {
            self.detach_all(&guest).await?;
        }
        Ok(())
    }

    /// Give every attachment of a guest to the node that has the guest.
    ///
    /// Ownership follows the guest only after the destination actually claims it.
    /// This includes attachments created through the API: the minted label
    /// controls lifecycle, not whether an attached disk follows its guest.
    /// The old node closes its handle before the new node claims the attachment. One
    /// that is confirmed to be off closes nothing any more, so its hold ends the way
    /// its hold on the guest did: when the guest was recovered from it, and also when
    /// it was lost right after the guest had moved.
    ///
    /// One that is on its way out follows as well. A guest that moved while it runs
    /// took the volume along, and only the node it is on can close it.
    async fn follow(&self, name: &str, instance: &Instance, node: &str) -> Result<()> {
        let all = self.attachments.list().await?;
        let its = all
            .into_iter()
            .filter(|a| a.spec.instance == name && is_beside(a, name));
        for attachment in its {
            let mut next = attachment.clone();
            if attachment.spec.node != node {
                next.spec.node = node.to_string();
                next.meta.generation += 1;
                ha::unmark_fenced_from(&mut next.meta.labels, node);
            }
            let holder = attachment.status.node.as_deref();
            if let Some(holder) = holder.filter(|holder| *holder != node)
                && !ha::taken_from(&next.meta.labels, Some(node), holder)
                && (ha::taken_from(&instance.meta.labels, Some(node), holder)
                    || self.is_off(holder).await?)
            {
                ha::mark_fenced_from(&mut next.meta.labels, holder);
            }
            if next != attachment {
                let who = Writer::controller(WHO);
                self.attachments.update(&next, &who).await?;
            }
        }
        Ok(())
    }

    async fn is_off(&self, node: &str) -> Result<bool> {
        match &self.nodes {
            Some(nodes) => is_off(nodes, node).await,
            None => Ok(false),
        }
    }

    /// Look at this guest again when this attachment is gone.
    fn wait_for(&self, attachment: &str, guest: &str) {
        let mut waited_for = self.lock();
        let guests = waited_for.entry(attachment.to_string()).or_default();
        guests.insert(guest.to_string());
    }

    fn lock(&self) -> MutexGuard<'_, BTreeMap<String, BTreeSet<String>>> {
        self.waited_for
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn forget(&self, is_done: impl Fn(&str, &str) -> bool) {
        self.lock().retain(|attachment, guests| {
            guests.retain(|guest| !is_done(attachment, guest));
            !guests.is_empty()
        });
    }

    /// The attachment that has this volume, if there is one: of another guest, or this
    /// guest's own that is still being detached.
    ///
    /// A detach is finished first, and then the volume is attached anew: half way
    /// through, nobody knows whether its node has closed it already.
    async fn has_it(&self, volume: &str, guest: &str) -> Result<Option<String>> {
        loop {
            let all = self.attachments.list().await?;
            let Some(holder) = all.iter().find(|a| a.spec.volume == volume) else {
                return Ok(None);
            };
            let holder = holder.meta.name.to_string();
            self.wait_for(&holder, guest);
            // Asked after that was noted. One that went before is not announced again.
            if self.attachments.exists(&holder).await? {
                return Ok(Some(holder));
            }
        }
    }

    /// Have a volume closed, and its attachment go once that is done.
    ///
    /// Not deleted here. A node closes what an attachment on its way out names, and
    /// until it has, the attachment is all that keeps the volume from being given to
    /// another guest. Only one that no node has taken up is open nowhere.
    async fn ask_to_let_go(&self, attachment: &Attachment) -> Result<()> {
        let who = Writer::controller(WHO);
        if attachment.status.node.is_none() && attachment.meta.finalizers.is_empty() {
            let name = attachment.meta.name.to_string();
            let revision = attachment.meta.revision;
            self.attachments.delete(&name, revision, &who).await?;
            return Ok(());
        }
        let mut next = attachment.clone();
        next.meta.deleted_at = Some(Timestamp::now());
        next.meta.add_finalizer(NODE_RELEASE_FINALIZER);
        self.attachments.update(&next, &who).await?;
        Ok(())
    }

    /// Every disk this controller attached for a guest that no longer exists.
    ///
    /// Only its own, as everywhere else here: an attachment somebody made by
    /// hand is theirs even after the guest is gone, and removing it would be a
    /// detach nobody asked for.
    async fn detach_all(&self, instance: &str) -> Result<()> {
        for existing in self.mine(instance).await? {
            if existing.meta.is_deleting() {
                continue;
            }
            self.ask_to_let_go(&existing).await?;
            info!(
                instance,
                volume = %existing.spec.volume,
                "the guest is gone; letting its disk go"
            );
        }
        Ok(())
    }
}

impl Reconciler for DiskController {
    type Spec = InstanceSpec;
    type Status = InstanceStatus;

    fn name(&self) -> &'static str {
        WHO
    }

    fn related(&self) -> Vec<Related> {
        let waited_for = self.waited_for.clone();
        vec![Related::named(
            self.attachments.prefix(),
            move |attachment| {
                let waited_for = waited_for.lock().unwrap_or_else(PoisonError::into_inner);
                waited_for
                    .get(attachment)
                    .into_iter()
                    .flatten()
                    .cloned()
                    .collect()
            },
        )]
    }

    /// The other disks of the guest are looked after. See [`boot_first`].
    fn asks_what_it_names(&self) -> bool {
        true
    }

    async fn reconcile(&self, name: &str, object: Option<&Instance>) -> Result<()> {
        let Some(instance) = object else {
            // The guest is gone. Its disks go with it — nothing is writing to
            // them any more, and an attachment naming an instance that does not
            // exist is an object no agent will ever act on, holding its volume
            // `InUse` so that nobody can delete it either. Found live: a machine
            // deleted, its attachment left behind, its volume undeletable.
            //
            // This is the fast path, not the guarantee. A delete this controller
            // was not running to witness — it crashed, it had not been written
            // yet — leaves an attachment nothing will ever enqueue again, since
            // a resync walks the objects that *exist*. The sweep below is what
            // catches those.
            self.forget(|_, guest| guest == name);
            return self.detach_all(name).await;
        };
        // A guest on its way out takes its disks with it, now rather than once
        // the object is gone.
        //
        // The first version waited, reasoning that detaching under a running
        // teardown pulls a filesystem from beneath a process still writing to
        // it. That is right about detaching a disk from a *living* guest and
        // wrong here: this guest is being destroyed entirely, and waiting
        // deadlocks. The node stops the VM; `open_volumes` then reports nothing;
        // the attachment reads as `attached: false` while not deleting — and
        // `reconcile_attachment` answers that with `OpenVolume`, so the node
        // would spend for ever plugging a disk into a guest that no longer
        // exists.
        //
        // Deleting the attachment instead puts it in the branch that closes the
        // volume and releases its finalizer, which is the sequence this whole
        // pair of controllers is built around.
        //
        // By the node that has the guest, also when it was moved while its
        // attachments were on their way out: only that one has them open.
        if instance.meta.is_deleting() {
            if let Some(node) = &instance.status.node {
                self.follow(name, instance, node).await?;
            }
            return self.detach_all(name).await;
        }

        // Where it *is*, not where a scheduler wants it. During a migration
        // those differ for as long as the transfer takes, and an attachment
        // opened on the destination early is the two-nodes-one-image case that
        // eats data.
        let Some(node) = instance.status.node.clone() else {
            return Ok(());
        };

        self.collect_the_abandoned().await?;

        let mine = self.mine(name).await?;

        // The boot volume is one more disk this guest asked for, and it is
        // attached by the same rule as the rest. It is kept out of
        // `spec.volumes` because it is not a disk somebody adds and removes —
        // it is what the machine boots from, decided when the machine is made —
        // but from here the two are the same thing: a volume this guest needs
        // open, on the node holding it, at a place only the pool can say.
        //
        // Minted here rather than at create for the reason the port controller
        // learned the hard way: an attachment names the node holding the guest,
        // and at create time there is none.
        for volume in boot_first(instance) {
            let volume = &volume;
            let Some(attachment) = attachment_name(name, volume) else {
                continue;
            };
            if let Some(its) = mine.iter().find(|a| a.meta.name.to_string() == attachment)
                && !its.meta.is_deleting()
            {
                // With a place it has the volume, and nobody else is given it.
                if !its.spec.at.is_empty() {
                    self.forget(|waited_for, guest| waited_for == attachment && guest == name);
                }
                continue;
            }
            // One volume, one guest. Which of two that ask at the same moment gets it is
            // not decided here: see `AttachmentController::holder_of`.
            if let Some(holder) = self.has_it(volume, name).await? {
                debug!(instance = name, %volume, %holder, "waiting for a volume");
                continue;
            }
            // The other one may be faster, and then this one goes again.
            self.wait_for(&attachment, name);
            let Ok(parsed) = ResourceName::parse(&attachment) else {
                continue;
            };
            let mut meta = Meta::new(parsed, instance.meta.placement.clone());
            meta.labels.insert(MINTED_FOR.to_string(), name.to_string());
            // From the start: a node may open it as soon as its place is known.
            meta.add_finalizer(NODE_RELEASE_FINALIZER);
            let asked = Resource::new(
                meta,
                AttachmentSpec {
                    volume: volume.clone(),
                    instance: name.to_string(),
                    node: node.clone(),
                    // Filled in by the attachment controller once the pool has
                    // said where it put the bytes. Empty here on purpose: at
                    // this moment nobody knows, and guessing is the defect.
                    at: String::new(),
                    read_only: false,
                    limits: Default::default(),
                    only_on: None,
                },
                AttachmentStatus::default(),
            );
            match self
                .attachments
                .create(&asked, &Writer::controller(WHO))
                .await
            {
                Ok(_) => info!(
                    instance = name,
                    volume = %volume,
                    node = %node,
                    "attaching a disk the guest asked for"
                ),
                // Another pass got there first. The derived name is what makes
                // that harmless rather than a duplicate.
                Err(e) if is_taken(&e) => {}
                Err(e) => return Err(e.into()),
            }
        }

        self.follow(name, instance, &node).await?;

        // Taken off the list: detach. Only ours — an attachment somebody made by
        // hand is theirs, and removing it would be a detach nobody asked for. Read
        // again, because they may just have been given to another node.
        for existing in &self.mine(name).await? {
            if instance.spec.volumes.contains(&existing.spec.volume)
                || existing.spec.volume == instance.spec.boot_volume
            {
                continue;
            }
            if existing.meta.is_deleting() {
                continue;
            }
            self.ask_to_let_go(existing).await?;
            info!(
                instance = name,
                volume = %existing.spec.volume,
                "detaching a disk the guest no longer asks for"
            );
        }

        Ok(())
    }
}

/// Whether somebody has confirmed that this node is off.
pub(crate) async fn is_off(nodes: &TypedStore<NodeSpec, NodeStatus>, node: &str) -> Result<bool> {
    let name = format!("nodes/{}", node.trim_start_matches("nodes/"));
    let node = nodes.get(&name).await?;
    Ok(node.is_some_and(|node| ha::NodeView::of(&node).is_confirmed_off()))
}

fn is_taken(e: &velstra_cloud_store::typed::TypedError) -> bool {
    matches!(
        e,
        velstra_cloud_store::typed::TypedError::Store(
            velstra_cloud_store::StoreError::Exists { .. }
        )
    )
}

#[cfg(test)]
pub mod tests {
    use std::sync::Arc;

    use velstra_cloud_model::meta::{Meta, Placement, ResourceName};
    use velstra_cloud_store::{MemoryStore, Store};

    use super::*;

    pub const GUEST: &str = "projects/p1/instances/db";

    pub fn by_hand(name: &str) -> Meta {
        meta(name)
    }

    pub(super) fn meta(name: &str) -> Meta {
        Meta::new(
            ResourceName::parse(name).unwrap(),
            Placement::new("eu-central", "cell-1"),
        )
    }

    pub async fn cell() -> (
        DiskController,
        TypedStore<AttachmentSpec, AttachmentStatus>,
        TypedStore<InstanceSpec, InstanceStatus>,
    ) {
        let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let attachments = TypedStore::new(store.clone(), "cell-1", "attachments");
        let instances = TypedStore::new(store.clone(), "cell-1", "instances");
        (
            DiskController::new(attachments.clone(), instances.clone()),
            attachments,
            instances,
        )
    }

    /// A guest with disks, placed on a node.
    pub async fn guest(
        instances: &TypedStore<InstanceSpec, InstanceStatus>,
        volumes: &[&str],
        node: Option<&str>,
    ) -> Instance {
        guest_named(instances, GUEST, volumes, node).await
    }

    pub async fn guest_named(
        instances: &TypedStore<InstanceSpec, InstanceStatus>,
        name: &str,
        volumes: &[&str],
        node: Option<&str>,
    ) -> Instance {
        let object = Resource::new(
            meta(name),
            InstanceSpec {
                volumes: volumes.iter().map(|v| v.to_string()).collect(),
                ..InstanceSpec::default()
            },
            InstanceStatus {
                node: node.map(str::to_string),
                ..InstanceStatus::default()
            },
        );
        instances
            .create(&object, &Writer::controller("test"))
            .await
            .unwrap();
        object
    }

    #[tokio::test]
    async fn a_disk_a_guest_asked_for_is_attached_once_it_has_a_node() {
        let (disk, attachments, instances) = cell().await;
        let object = guest(&instances, &["projects/p1/volumes/data"], Some("nodes/n1")).await;

        disk.reconcile(GUEST, Some(&object)).await.unwrap();

        let made = attachments.list().await.unwrap();
        assert_eq!(made.len(), 1, "the disk was not attached");
        assert_eq!(made[0].spec.volume, "projects/p1/volumes/data");
        assert_eq!(made[0].spec.instance, GUEST);
        assert_eq!(
            made[0].spec.node, "nodes/n1",
            "an attachment is opened by the node holding the guest"
        );
        assert_eq!(
            made[0].meta.name.to_string(),
            "projects/p1/attachments/db-data",
            "the name is derived, so two passes racing cannot make two attachments"
        );
    }

    #[tokio::test]
    async fn a_disk_of_another_project_is_not_opened() {
        let (disk, attachments, instances) = cell().await;
        let asked = ["projects/p2/volumes/theirs", "projects/p1/volumes/data"];
        let object = guest(&instances, &asked, Some("nodes/n1")).await;
        disk.reconcile(GUEST, Some(&object)).await.unwrap();
        let made = attachments.list().await.unwrap();
        assert_eq!(made.len(), 1);
        assert_eq!(made[0].spec.volume, "projects/p1/volumes/data");
    }

    #[tokio::test]
    async fn a_second_pass_makes_nothing_new() {
        // The derived name is the whole reason this is safe to run on every
        // event: a repeat is an AlreadyExists, not a duplicate disk.
        let (disk, attachments, instances) = cell().await;
        let object = guest(&instances, &["projects/p1/volumes/data"], Some("nodes/n1")).await;
        for _ in 0..3 {
            disk.reconcile(GUEST, Some(&object)).await.unwrap();
        }
        assert_eq!(attachments.list().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn an_unplaced_guest_waits_instead_of_making_a_meaningless_object() {
        // An attachment names the node holding the guest. Made before there is
        // one, it would name nothing, and no agent would ever pick it up.
        let (disk, attachments, instances) = cell().await;
        let object = guest(&instances, &["projects/p1/volumes/data"], None).await;
        disk.reconcile(GUEST, Some(&object)).await.unwrap();
        assert!(attachments.list().await.unwrap().is_empty());
    }

    /// The node that has it open is asked to close it. Until it has said that it did,
    /// the attachment is there, and nobody else can have the volume.
    #[tokio::test]
    async fn a_disk_that_is_open_stays_attached_until_its_node_has_closed_it() {
        for is_deleted in [false, true] {
            let (disk, attachments, instances) = cell().await;
            guest(&instances, &["projects/p1/volumes/data"], Some("nodes/n1")).await;
            let mut object = instances.get(GUEST).await.unwrap().unwrap();
            disk.reconcile(GUEST, Some(&object)).await.unwrap();
            let mut open = attachments.list().await.unwrap().remove(0);
            open.status.node = Some("nodes/n1".into());
            open.status.attached = true;
            attachments
                .update(&open, &Writer::agent("nodes/n1"))
                .await
                .unwrap();

            match is_deleted {
                true => object.meta.deleted_at = Some(Timestamp::now()),
                false => object.spec.volumes.clear(),
            }
            for _ in 0..3 {
                disk.reconcile(GUEST, Some(&object)).await.unwrap();
            }
            disk.reconcile(GUEST, None).await.unwrap();
            let left = attachments.list().await.unwrap();
            assert_eq!(left.len(), 1, "deleted while the volume is open");
            assert!(left[0].meta.is_deleting());
            assert!(left[0].meta.has_finalizer(NODE_RELEASE_FINALIZER));
            assert!(left[0].status.attached);
        }
    }

    #[tokio::test]
    async fn taking_a_disk_off_the_list_detaches_it() {
        let (disk, attachments, instances) = cell().await;
        let object = guest(
            &instances,
            &["projects/p1/volumes/data", "projects/p1/volumes/logs"],
            Some("nodes/n1"),
        )
        .await;
        disk.reconcile(GUEST, Some(&object)).await.unwrap();
        assert_eq!(attachments.list().await.unwrap().len(), 2);

        let mut fewer = object.clone();
        fewer.spec.volumes = vec!["projects/p1/volumes/data".to_string()];
        disk.reconcile(GUEST, Some(&fewer)).await.unwrap();

        let left = attachments.list().await.unwrap();
        let live: Vec<_> = left.iter().filter(|a| !a.meta.is_deleting()).collect();
        assert_eq!(live.len(), 1, "the removed disk was not detached");
        assert_eq!(live[0].spec.volume, "projects/p1/volumes/data");
    }

    #[tokio::test]
    async fn an_attachment_somebody_made_by_hand_is_never_torn_out() {
        // The rule is "make what the list names, remove what it does not", and
        // applied to every attachment that rule is a detach nobody asked for —
        // on a mounted filesystem, a destructive one. Unmarked work is theirs.
        let (disk, attachments, instances) = cell().await;
        attachments
            .create(
                &Resource::new(
                    meta("projects/p1/attachments/von-hand"),
                    AttachmentSpec {
                        volume: "projects/p1/volumes/wichtig".into(),
                        instance: GUEST.into(),
                        node: "nodes/n1".into(),
                        at: String::new(),
                        read_only: false,
                        limits: Default::default(),
                        only_on: None,
                    },
                    AttachmentStatus::default(),
                ),
                &Writer::controller("test"),
            )
            .await
            .unwrap();

        // A guest that asks for nothing at all: the strongest form of "remove
        // what the list does not name".
        let object = guest(&instances, &[], Some("nodes/n1")).await;
        disk.reconcile(GUEST, Some(&object)).await.unwrap();

        let left = attachments.list().await.unwrap();
        assert_eq!(left.len(), 1, "somebody's own attachment was removed");
        assert!(!left[0].meta.is_deleting());
    }

    #[tokio::test]
    async fn a_guest_on_its_way_out_takes_its_disks_with_it() {
        // This asserted the opposite once, on the reasoning that detaching under
        // a running teardown pulls a filesystem from beneath a process still
        // writing to it. True of a living guest, false here — and the cost of
        // being wrong was a deadlock found live: the machine sat at "deleting"
        // for as long as anybody watched, because the attachment was waiting for
        // the instance and the instance was waiting for nothing at all.
        let (disk, attachments, instances) = cell().await;
        let object = guest(&instances, &["projects/p1/volumes/data"], Some("nodes/n1")).await;
        disk.reconcile(GUEST, Some(&object)).await.unwrap();

        let mut going = object.clone();
        going.meta.deleted_at = Some(velstra_cloud_model::meta::Timestamp::now());
        disk.reconcile(GUEST, Some(&going)).await.unwrap();

        let left = attachments.list().await.unwrap();
        let live: Vec<_> = left.iter().filter(|a| !a.meta.is_deleting()).collect();
        assert!(
            live.is_empty(),
            "a guest being torn down kept its disks, which is the deadlock: {:?}",
            live.iter()
                .map(|a| a.meta.name.to_string())
                .collect::<Vec<_>>()
        );
    }
}

#[cfg(test)]
mod when_a_volume_is_put_back {
    use std::time::Duration;

    use velstra_cloud_store::{MemoryStore, Store};

    use super::{tests::*, *};
    use crate::{LoopConfig, Metrics, run};

    #[tokio::test]
    async fn it_is_attached_anew_as_soon_as_the_detach_is_done() {
        is_attached_when_the_other_is_gone(true).await;
    }

    #[tokio::test]
    async fn a_guest_that_waits_for_another_one_gets_it_as_soon_as_that_let_go() {
        is_attached_when_the_other_is_gone(false).await;
    }

    /// The guest is looked at again when the old attachment, its own or another one's,
    /// is gone, and not at the next resync. Until then nothing is made for it.
    async fn is_attached_when_the_other_is_gone(is_its_own: bool) {
        let raw: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let attachments: TypedStore<AttachmentSpec, AttachmentStatus> =
            TypedStore::new(raw.clone(), "cell-1", "attachments");
        let instances = TypedStore::new(raw.clone(), "cell-1", "instances");
        let disk = DiskController::new(attachments.clone(), instances.clone());
        let data = "projects/p1/volumes/data";
        let guest = guest(&instances, &[data], Some("nodes/n1")).await;
        let name = attachment_name(GUEST, data).unwrap();
        disk.reconcile(GUEST, Some(&guest)).await.unwrap();
        let mut old = attachments.get(&name).await.unwrap().unwrap();
        let test = Writer::controller("test");
        if !is_its_own {
            let revision = old.meta.revision;
            attachments.delete(&name, revision, &test).await.unwrap();
            old.meta = by_hand("projects/p1/attachments/other-data");
            old.meta.add_finalizer(NODE_RELEASE_FINALIZER);
            old.spec.instance = "projects/p1/instances/other".into();
            attachments.create(&old, &test).await.unwrap();
            old = attachments.list().await.unwrap().remove(0);
        }
        disk.ask_to_let_go(&old).await.unwrap();
        let held_by = old.meta.name.to_string();

        let config = LoopConfig {
            resync: Duration::from_secs(3600),
            rate: Duration::ZERO,
            ..LoopConfig::default()
        };
        let (stop, stopped) = tokio::sync::watch::channel(false);
        let metrics = Metrics::new();
        let running = tokio::spawn(run(
            Arc::new(disk),
            instances,
            raw,
            config,
            metrics,
            stopped,
        ));
        tokio::time::sleep(Duration::from_millis(200)).await;
        let all = attachments.list().await.unwrap();
        let [going] = &all[..] else {
            panic!("{all:#?}");
        };
        assert!(going.meta.uid == old.meta.uid && going.meta.is_deleting());

        attachments
            .delete(&held_by, going.meta.revision, &test)
            .await
            .unwrap();
        let anew = async {
            while attachments.get(&name).await.unwrap().is_none() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(5), anew)
            .await
            .expect("nobody attached it again");
        let _ = stop.send(true);
        let _ = running.await;
    }
}

#[cfg(test)]
mod when_the_guest_is_gone {
    use super::{tests::*, *};

    #[tokio::test]
    async fn its_disks_go_with_it() {
        // Found live: a machine deleted, its attachment left behind naming an
        // instance that no longer existed — an object no agent would ever act
        // on, holding its volume `InUse` so nobody could delete that either.
        //
        // The teardown path deliberately keeps the disks *while* the guest is
        // being torn down, because detaching under a running teardown pulls a
        // filesystem from beneath a process still writing to it. This is the
        // other end of that: once the guest is gone, so are they.
        let (disk, attachments, instances) = cell().await;
        let object = guest(&instances, &["projects/p1/volumes/data"], Some("nodes/n1")).await;
        disk.reconcile(GUEST, Some(&object)).await.unwrap();
        assert_eq!(attachments.list().await.unwrap().len(), 1);

        // `None` is what a reconcile is handed for an object that is no longer
        // in the store.
        disk.reconcile(GUEST, None).await.unwrap();

        let left = attachments.list().await.unwrap();
        let live: Vec<_> = left.iter().filter(|a| !a.meta.is_deleting()).collect();
        assert!(
            live.is_empty(),
            "a deleted guest left its disks attached: {:?}",
            live.iter()
                .map(|a| a.meta.name.to_string())
                .collect::<Vec<_>>()
        );
    }

    #[tokio::test]
    async fn somebody_elses_attachment_outlives_the_guest_too() {
        // Unmarked work is theirs, before the guest is gone and after.
        let (disk, attachments, _instances) = cell().await;
        attachments
            .create(
                &Resource::new(
                    by_hand("projects/p1/attachments/von-hand"),
                    AttachmentSpec {
                        volume: "projects/p1/volumes/wichtig".into(),
                        instance: GUEST.into(),
                        node: "nodes/n1".into(),
                        at: String::new(),
                        read_only: false,
                        limits: Default::default(),
                        only_on: None,
                    },
                    AttachmentStatus::default(),
                ),
                &Writer::controller("test"),
            )
            .await
            .unwrap();

        disk.reconcile(GUEST, None).await.unwrap();

        let left = attachments.list().await.unwrap();
        assert_eq!(left.len(), 1);
        assert!(!left[0].meta.is_deleting());
    }
}

#[cfg(test)]
mod the_ones_nobody_witnessed {
    use super::{tests::*, *};

    #[tokio::test]
    async fn an_attachment_whose_guest_vanished_unnoticed_is_still_collected() {
        // The case the delete event does not cover, and the one that was found
        // live: three attachments naming instances that no longer existed, each
        // holding its volume `InUse` so nobody could delete those either.
        //
        // A resync enqueues the objects that *exist*. An instance deleted while
        // this controller was not running — it crashed, it had not been written
        // yet — is one nothing will ever hand it again, so the delete branch
        // never fires. Keyed on the attachments, it does.
        let (disk, attachments, instances) = cell().await;
        let object = guest(&instances, &["projects/p1/volumes/data"], Some("nodes/n1")).await;
        disk.reconcile(GUEST, Some(&object)).await.unwrap();
        assert_eq!(attachments.list().await.unwrap().len(), 1);

        // The guest goes without anybody telling this controller.
        let stored = instances.get(GUEST).await.unwrap().unwrap();
        instances
            .delete(GUEST, stored.meta.revision, &Writer::controller("test"))
            .await
            .unwrap();

        // Any pass at all, about any other guest.
        let other = "projects/p1/instances/andere";
        let elsewhere = guest_named(&instances, other, &[], Some("nodes/n1")).await;
        disk.reconcile(other, Some(&elsewhere)).await.unwrap();

        let left = attachments.list().await.unwrap();
        let live: Vec<_> = left.iter().filter(|a| !a.meta.is_deleting()).collect();
        assert!(
            live.is_empty(),
            "an abandoned attachment survived a sweep: {:?}",
            live.iter()
                .map(|a| a.meta.name.to_string())
                .collect::<Vec<_>>()
        );
    }
}

#[cfg(test)]
mod boot_volume_tests {
    use velstra_cloud_model::{
        access::Writer,
        resources::{Instance, InstanceSpec, InstanceStatus, Resource},
    };

    use super::{
        tests::{cell, meta},
        *,
    };

    const GUEST: &str = "projects/p1/instances/db";

    /// A guest with a root disk in a pool, placed on a node.
    async fn booted_from(
        instances: &velstra_cloud_store::TypedStore<InstanceSpec, InstanceStatus>,
        boot: &str,
        volumes: &[&str],
    ) -> Instance {
        let object = Resource::new(
            meta(GUEST),
            InstanceSpec {
                boot_volume: boot.to_string(),
                volumes: volumes.iter().map(|v| v.to_string()).collect(),
                ..InstanceSpec::default()
            },
            InstanceStatus {
                node: Some("nodes/n1".into()),
                ..InstanceStatus::default()
            },
        );
        instances
            .create(&object, &Writer::controller("test"))
            .await
            .unwrap();
        object
    }

    /// **A guest that boots from a volume gets that volume attached.**
    ///
    /// The root disk has to be open on the node before the machine starts, and
    /// the only party that knows where a volume's bytes are is its pool — which
    /// says so on the attachment, once one exists. So the boot volume is
    /// attached by the same rule as every other disk, and it is not in
    /// `spec.volumes` because it is not a disk somebody adds and removes.
    #[tokio::test]
    async fn attachments_follow_observed_guest_ownership_after_migration() {
        let (disk, attachments, instances) = cell().await;
        let mut guest = booted_from(&instances, "projects/p1/volumes/root-1", &[]).await;
        disk.reconcile(GUEST, Some(&guest)).await.unwrap();
        guest.spec.node = Some("nodes/n2".into());
        disk.reconcile(GUEST, Some(&guest)).await.unwrap();
        assert_eq!(attachments.list().await.unwrap()[0].spec.node, "nodes/n1");
        guest.status.node = Some("nodes/n2".into());
        disk.reconcile(GUEST, Some(&guest)).await.unwrap();
        assert_eq!(attachments.list().await.unwrap()[0].spec.node, "nodes/n2");
    }

    /// The node the guest was recovered from is off. It will not say that it has let
    /// go of the disk, and nobody waits for that.
    #[tokio::test]
    async fn the_disks_of_a_recovered_guest_are_taken_from_the_lost_node() {
        for lost in [false, true] {
            let (disk, attachments, instances) = cell().await;
            let mut guest = booted_from(&instances, "projects/p1/volumes/root-1", &[]).await;
            disk.reconcile(GUEST, Some(&guest)).await.unwrap();
            let mut held = attachments.list().await.unwrap().remove(0);
            held.status.node = Some("nodes/n1".into());
            attachments
                .update(&held, &Writer::agent("nodes/n1"))
                .await
                .unwrap();
            if lost {
                ha::mark_fenced_from(&mut guest.meta.labels, "nodes/n1");
            }
            guest.spec.node = Some("nodes/n2".into());
            guest.status.node = Some("nodes/n2".into());
            disk.reconcile(GUEST, Some(&guest)).await.unwrap();

            let mut moved = attachments.list().await.unwrap().remove(0);
            assert_eq!(moved.spec.node, "nodes/n2");
            moved.status.node = Some("nodes/n2".into());
            let taken = attachments.update(&moved, &Writer::agent("nodes/n2")).await;
            assert_eq!(taken.is_ok(), lost, "{taken:?}");

            // Back on the first node, that one holds it like any other.
            ha::unmark_fenced_from(&mut guest.meta.labels, "nodes/n1");
            guest.spec.node = Some("nodes/n1".into());
            guest.status.node = Some("nodes/n1".into());
            disk.reconcile(GUEST, Some(&guest)).await.unwrap();
            let back = attachments.list().await.unwrap().remove(0);
            assert_eq!(ha::fenced_from(&back.meta.labels).count(), 0);
        }
    }

    /// The guest took the volume along, so the node it left cannot close it, and must
    /// not be the one that is asked whether it did.
    #[tokio::test]
    async fn a_disk_that_is_being_detached_follows_its_guest_as_well() {
        for is_deleted in [false, true] {
            let (disk, attachments, instances) = cell().await;
            let mut guest = booted_from(&instances, "projects/p1/volumes/root-1", &[]).await;
            disk.reconcile(GUEST, Some(&guest)).await.unwrap();
            let mut going = attachments.list().await.unwrap().remove(0);
            going.meta.deleted_at = Some(Timestamp::now());
            let test = Writer::controller("test");
            attachments.update(&going, &test).await.unwrap();
            guest.status.node = Some("nodes/n2".into());
            guest.meta.deleted_at = is_deleted.then(Timestamp::now);
            disk.reconcile(GUEST, Some(&guest)).await.unwrap();
            let moved = attachments.list().await.unwrap().remove(0);
            assert_eq!(moved.spec.node, "nodes/n2");
            assert!(moved.meta.is_deleting());
        }
    }

    /// The guest has moved, and the node it left is lost before it has said that it let
    /// go. Only once somebody has confirmed that it is off is nobody waiting for that,
    /// and not any more when it is heard again.
    #[tokio::test]
    async fn a_node_that_is_off_does_not_keep_the_disk_of_a_guest_that_left_it() {
        for (confirmed, is_off) in [(None, false), (Some(41), false), (Some(42), true)] {
            let (disk, attachments, instances) = cell().await;
            let store = std::sync::Arc::new(velstra_cloud_store::MemoryStore::new());
            let nodes = TypedStore::new(store, "cell-1", "nodes");
            let disk = disk.with_nodes(nodes.clone());
            let test = Writer::controller("test");
            let status = NodeStatus {
                last_heartbeat: Timestamp(42),
                ..Default::default()
            };
            let mut node = Resource::new(meta("nodes/n1"), NodeSpec::default(), status);
            if let Some(heard) = confirmed {
                let label = ha::FENCED_HEARTBEAT_LABEL.to_string();
                node.meta.labels.insert(label, u64::to_string(&heard));
            }
            nodes.create(&node, &test).await.unwrap();

            let mut guest = booted_from(&instances, "projects/p1/volumes/root-1", &[]).await;
            disk.reconcile(GUEST, Some(&guest)).await.unwrap();
            let mut held = attachments.list().await.unwrap().remove(0);
            held.status.node = Some("nodes/n1".into());
            let source = Writer::agent("nodes/n1");
            attachments.update(&held, &source).await.unwrap();
            guest.status.node = Some("nodes/n2".into());
            for _ in 0..2 {
                disk.reconcile(GUEST, Some(&guest)).await.unwrap();
            }
            let mut moved = attachments.list().await.unwrap().remove(0);
            assert_eq!(moved.spec.node, "nodes/n2");
            moved.status.node = Some("nodes/n2".into());
            let taken = attachments.update(&moved, &Writer::agent("nodes/n2")).await;
            assert_eq!(taken.is_ok(), is_off, "{taken:?}");
        }
    }

    #[tokio::test]
    async fn an_api_attachment_follows_its_guest_after_migration() {
        let (disk, attachments, instances) = cell().await;
        let mut guest = booted_from(&instances, "", &[]).await;
        attachments
            .create(
                &Resource::new(
                    meta("projects/p1/attachments/manual-data"),
                    AttachmentSpec {
                        volume: "projects/p1/volumes/data".into(),
                        instance: GUEST.into(),
                        node: "nodes/n1".into(),
                        at: "rbd:pool/data".into(),
                        read_only: false,
                        limits: Default::default(),
                        only_on: None,
                    },
                    AttachmentStatus::default(),
                ),
                &Writer::controller("test"),
            )
            .await
            .unwrap();

        guest.spec.node = Some("nodes/n2".into());
        disk.reconcile(GUEST, Some(&guest)).await.unwrap();
        assert_eq!(attachments.list().await.unwrap()[0].spec.node, "nodes/n1");

        guest.status.node = Some("nodes/n2".into());
        disk.reconcile(GUEST, Some(&guest)).await.unwrap();
        let moved = attachments.list().await.unwrap();
        assert_eq!(moved.len(), 1);
        assert_eq!(moved[0].spec.node, "nodes/n2");
        assert!(!moved[0].meta.is_deleting());
    }

    #[tokio::test]
    async fn the_boot_volume_is_attached_like_any_other_disk() {
        let (disk, attachments, instances) = cell().await;
        let guest = booted_from(
            &instances,
            "projects/p1/volumes/root-1",
            &["projects/p1/volumes/data"],
        )
        .await;

        disk.reconcile(GUEST, Some(&guest)).await.unwrap();

        let mut volumes: Vec<String> = attachments
            .list()
            .await
            .unwrap()
            .iter()
            .map(|a| a.spec.volume.clone())
            .collect();
        volumes.sort();
        assert_eq!(
            volumes,
            vec![
                "projects/p1/volumes/data".to_string(),
                "projects/p1/volumes/root-1".to_string()
            ],
            "the guest's root disk was not attached"
        );
    }

    /// And it is not detached again on the next pass.
    ///
    /// The removal rule is "take away what `spec.volumes` no longer lists", and
    /// the boot volume is deliberately not in that list. Reading it as removed
    /// would detach a running machine's root disk once a pass, for ever.
    #[tokio::test]
    async fn the_boot_volume_is_not_detached_for_being_absent_from_the_list() {
        let (disk, attachments, instances) = cell().await;
        let guest = booted_from(&instances, "projects/p1/volumes/root-1", &[]).await;

        disk.reconcile(GUEST, Some(&guest)).await.unwrap();
        disk.reconcile(GUEST, Some(&guest)).await.unwrap();

        let made = attachments.list().await.unwrap();
        let root = made
            .iter()
            .find(|a| a.spec.volume == "projects/p1/volumes/root-1")
            .expect("the root disk's attachment");
        assert!(
            !root.meta.is_deleting(),
            "a running guest's root disk was detached for not being in spec.volumes"
        );
    }

    /// Naming the same volume twice asks for it once.
    #[tokio::test]
    async fn a_boot_volume_also_listed_as_a_disk_is_not_asked_for_twice() {
        let (_disk, _attachments, instances) = cell().await;
        let guest = booted_from(
            &instances,
            "projects/p1/volumes/root-1",
            &["projects/p1/volumes/root-1", "projects/p1/volumes/data"],
        )
        .await;
        assert_eq!(
            boot_first(&guest),
            vec![
                "projects/p1/volumes/root-1".to_string(),
                "projects/p1/volumes/data".to_string()
            ],
            "the root disk was asked for twice"
        );
    }
}
