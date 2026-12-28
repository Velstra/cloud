//! Which node a port belongs to.
//!
//! Without this, no port created through the API could ever be claimed by
//! anybody. The access rule is "the fact wins while it exists; the assignee may
//! claim only when nobody holds it" — and a port had neither: nothing assigned
//! it, so `assigned_owner()` was `None`, and nobody owned it, so `owner()` was
//! `None` too, and every node's attempt to report on it was refused. The
//! visible symptom was mild and completely misleading: an instance ran fine, and
//! its port sat at `programmed: false` with no tap device for ever, because the
//! node carrying it was not allowed to say so.
//!
//! The fix is the platform's own precedent. An attachment does not decide which
//! node it is on either — `attachment.spec.node` is *derived* from the instance,
//! so an attachment naming the wrong node is unrepresentable. A port is the same
//! shape: it belongs to whichever node is running the guest that uses it, which
//! is one fact the platform already holds.
//!
//! **From `status.node`, not `spec.node`.** The assignment follows where the
//! guest actually is, not where a scheduler has decided it should go. During a
//! migration those differ for as long as the transfer takes, and assigning the
//! port to the destination early would invite it to report on a port the source
//! is still carrying — which is exactly the two-writers-on-one-object case the
//! access rule exists to prevent.

use tracing::{info, warn};
use velstra_cloud_model::{
    access::Writer,
    meta::{ConditionStatus, ResourceName, condition},
    reconcile::{FinalizerStep, finalizer_step},
    references::stranger_in,
    resources::{InstanceSpec, InstanceStatus, NODE_RELEASE_FINALIZER, Port, PortSpec, PortStatus},
    unread::Unread,
};
use velstra_cloud_store::{Cached, TypedStore, prefix_for};

use crate::{
    Result,
    expiry::leaving,
    runner::{Reconciler, Related},
};

const WHO: &str = "port";

/// How long a minted port is too young to be called abandoned.
///
/// The window it covers is milliseconds wide — the gap inside `Api::create`
/// between minting a guest's default port and writing the guest — so a minute
/// is generous by three orders of magnitude. It is spent only on ports the
/// platform minted itself whose guest is in no store, which is either that
/// window or a guest that really is gone; the second case merely waits a pass.
const MINTED_PORT_GRACE_MS: u64 = 60_000;

/// Whether the node has said its datapath no longer carries this port.
///
/// Read from the condition the agent writes and never inferred from
/// `status.programmed`: a port that failed to program has `programmed == false`
/// too, and taking that for "torn down" would drop the guard while a tap — and,
/// on the fabric, an allocated address — was still there.
///
/// The second clause is for a port no node ever touched. Nothing will ever write
/// `Released` on one, so waiting for it would leave a port nobody can delete: a
/// port is created before the guest that will use it and may never be used at
/// all.
fn node_has_let_go(port: &Port) -> bool {
    if condition(&port.status.conditions, "Released")
        .is_some_and(|c| c.status == ConditionStatus::True)
    {
        return true;
    }
    port.status.node.is_none() && port.spec.node.is_none()
}

pub struct PortController {
    ports: TypedStore<PortSpec, PortStatus>,
    /// Mirrored rather than listed. Which instance uses a port is a reverse
    /// lookup — an instance names its ports and a port names no instance — so
    /// answering it from the store means reading every instance, per port, on
    /// every event. Measured at 401 objects in a cell of 400, which is ten
    /// thousand in a cell of ten thousand and a hundred million for one resync.
    instances: Cached<InstanceSpec, InstanceStatus>,
    /// The same instances, read from the store, for the one question the cache
    /// must not answer alone: **is this guest really gone?**
    ///
    /// A cache is a view that lags, and a lagging view says "absent" about
    /// something that was created a moment ago. That is harmless for every
    /// other question here and fatal for this one: the port is deleted, the
    /// guest is left naming a wire that no longer exists, and it never
    /// recovers — `HostActions: port … is not in the store yet`, for ever.
    ///
    /// Seen on a live cell: a guest created and its own default port collected
    /// four seconds later, by a pass that had not yet been told the guest
    /// existed. One store read on the rare pass that would otherwise delete
    /// something is the whole cost of not doing that.
    stored_instances: TypedStore<InstanceSpec, InstanceStatus>,
    /// Needed only to watch another collection: keys are `/<cell>/<kind>/…`, and
    /// a watch prefix without the cell in it matches nothing at all.
    cell: String,
}

impl PortController {
    pub fn new(
        ports: TypedStore<PortSpec, PortStatus>,
        instances: Cached<InstanceSpec, InstanceStatus>,
        stored_instances: TypedStore<InstanceSpec, InstanceStatus>,
        cell: &str,
    ) -> Self {
        Self {
            ports,
            instances,
            stored_instances,
            cell: cell.to_string(),
        }
    }

    /// A port the platform minted for a guest that is no longer there.
    ///
    /// Nobody asked for this port and nobody knows its name: it was made so that
    /// a customer would not have to build a network, a subnet and a port before
    /// they could have a machine. Which means that when the guest goes, there is
    /// nothing left in the world that would ever think to remove it. Six of them
    /// accumulated in one project over an afternoon, each holding an address off
    /// the subnet, and each — until the datapath learned to take things away —
    /// leaving a gateway on a bridge that outlived its network.
    ///
    /// Only marked ports, and only when the guest is really gone. A port
    /// somebody made themselves is theirs for as long as they want it, empty or
    /// not; and a port whose guest is merely *being deleted* still has a node
    /// tearing the guest down around it.
    ///
    /// Returns whether it acted, so the assignment below is skipped on a pass
    /// that has already written.
    async fn collect_if_abandoned(&self, name: &str, port: &Port) -> Result<bool> {
        let Some(guest) = port
            .meta
            .labels
            .get(velstra_cloud_model::resources::MINTED_FOR)
        else {
            return Ok(false);
        };
        // A label can be written by anybody who may write the port. Of a guest
        // in another project it says nothing about this one.
        let is_elsewhere = ResourceName::parse(guest)
            .is_ok_and(|g| g.project().is_some() && !g.is_beside(&port.meta.name));
        if is_elsewhere || port.meta.is_deleting() || self.instances.get(guest).await.is_some() {
            return Ok(false);
        }
        // The cache says the guest is gone. Before acting on that — and this
        // is the only place a *deletion* hangs on it — ask the store, which
        // does not lag. A guest created a moment ago is absent from a cache
        // that has not been told yet, and collecting its port on that basis
        // leaves it naming a wire that will never exist again.
        //
        // A question that is not answered is not "gone" either: it fails the
        // pass, and the next one asks again. Nor is a guest that is stored and
        // not served.
        if self.stored_instances.exists(guest).await? {
            return Ok(false);
        }
        // And the store can be right and still too early.
        //
        // The check above closed the *cache* window and left the one under it
        // open: `Api::create` mints this port from inside the instance-create
        // request and writes the instance row afterwards, so between those two
        // writes the guest is genuinely in no store at all, and every question
        // this function can ask answers "gone". Measured on a live cell: three
        // guests out of three lost their own default port a few dozen
        // milliseconds after it was made, and because a guest does not run
        // until every port it names is programmed, none of them ever booted.
        // The symptom was `HostActions: port … is not in the store yet`, for
        // ever, on a wire nothing would ever mint again.
        //
        // So a port younger than this is left alone. Not a fix for a slow
        // store — it is the honest statement that a thing made a moment ago
        // cannot yet be judged abandoned, and the same shape the rest of the
        // platform uses for exactly that (`STOP_GRACE_MS`, the console's
        // first-report grace). A minute is far longer than the window it
        // covers and far shorter than a guest's life; the cost of waiting is
        // one pass, and the cost of not waiting is a machine that never boots.
        let age = velstra_cloud_model::meta::Timestamp::now()
            .0
            .saturating_sub(port.meta.created_at.0);
        if age < MINTED_PORT_GRACE_MS {
            return Ok(false);
        }
        // Marked, and not taken away: its node still has the wire, and takes it down for a
        // port that is stored and on its way out. The guard does the rest.
        let next = leaving(port, NODE_RELEASE_FINALIZER);
        self.ports.update(&next, &Writer::controller(WHO)).await?;
        info!(port = name, guest, "the guest is gone; letting its wire go");
        Ok(true)
    }

    /// The release guard, in the same three steps every other one takes.
    ///
    /// Returns whether it did something, so the assignment below is skipped on
    /// a pass that has already written.
    ///
    /// A port had none, and the consequence was a device left on a machine for
    /// every port anybody ever deleted. `Api::delete` removes an object outright
    /// the moment nothing holds it, so a deleted port left the store inside the
    /// request that asked for it — and the node's teardown, which is reached
    /// only by reading a *stored* port that is being deleted, never ran. With
    /// the tap datapath that is a leaked interface per port; with the fabric
    /// one it is also a fabric port holding an address and a MAC that nothing
    /// will ever release.
    ///
    /// It was invisible because the node agent's own fixtures put a finalizer on
    /// every object they made, with a comment saying that is what a cell does.
    /// It was not what a cell did.
    async fn guard(&self, name: &str, port: &Port) -> Result<bool> {
        match finalizer_step(&port.meta, NODE_RELEASE_FINALIZER) {
            FinalizerStep::Add => {
                let mut next = port.clone();
                next.meta.add_finalizer(NODE_RELEASE_FINALIZER);
                self.ports.update(&next, &Writer::controller(WHO)).await?;
                Ok(true)
            }
            FinalizerStep::Wait => {
                if !port.meta.is_deleting() || !node_has_let_go(port) {
                    return Ok(false);
                }
                let mut next = port.clone();
                next.meta.remove_finalizer(NODE_RELEASE_FINALIZER);
                self.ports.update(&next, &Writer::controller(WHO)).await?;
                info!(port = name, "the node let go; the guard is off");
                Ok(true)
            }
            FinalizerStep::Delete => {
                self.ports
                    .delete(
                        name,
                        port.meta.revision,
                        &velstra_cloud_model::access::Writer::controller("port"),
                    )
                    .await?;
                info!(port = name, "gone");
                Ok(true)
            }
        }
    }

    /// A guest that is there, cannot be read, and may be the one using this
    /// port.
    async fn unreadable_guest_beside(&self, port: &ResourceName) -> Option<Unread> {
        let name = port.to_string();
        let project = port.parent()?.to_string();
        self.instances
            .unreadable()
            .await
            .into_iter()
            .find(|guest| guest.is_under(&project) && guest.may_name("spec/ports", &name))
    }

    /// The node holding the guest that uses this port, if there is one.
    ///
    /// A port no instance uses belongs to nobody, and that is a perfectly
    /// ordinary state: a port is created before the guest that will use it, and
    /// outlives it.
    /// A guest of another project does not come by it by naming it.
    async fn holder(&self, port: &ResourceName) -> Result<Option<String>> {
        let name = port.to_string();
        Ok(self
            .instances
            .all()
            .await
            .0
            .into_iter()
            .filter(|i| i.meta.name.is_beside(port))
            .find(|i| i.spec.ports.contains(&name))
            .and_then(|i| i.status.node.clone()))
    }
}

impl Reconciler for PortController {
    type Spec = PortSpec;
    type Status = PortStatus;

    fn name(&self) -> &'static str {
        "port"
    }

    /// Its guard is kept.
    fn asks_what_it_names(&self) -> bool {
        true
    }

    fn related(&self) -> Vec<Related> {
        // An instance landing on a node is what makes its ports that node's,
        // and it is the instance that changes, not the port. Without this the
        // port would wait for the next full sweep to notice.
        // Two things were wrong here, and each on its own was enough to make
        // the whole controller a no-op that nothing noticed: the prefix was the
        // bare collection name, and keys are `/<cell>/<kind>/…`; and the mapping
        // returned an empty list where "look at all of them" was meant, which
        // enqueues nothing at all.
        //
        // The first answer to the second was a sweep, and it was measured before
        // it was believed: a sweep of every port, each reading every instance, is
        // N² — a hundred million reads for one guest moving in a cell of ten
        // thousand. An instance carries the answer in its own spec, so it is
        // taken from there and exactly those ports are woken. A delete carries no
        // object and still sweeps, which is correct and rare.
        vec![Related::of::<InstanceSpec, InstanceStatus>(
            prefix_for(&self.cell, "instances"),
            |instance| instance.spec.ports.clone(),
        )]
    }

    fn requeue_after(&self, object: Option<&Port>) -> Option<std::time::Duration> {
        let port = object?;
        if port.meta.is_deleting()
            || !port
                .meta
                .labels
                .contains_key(velstra_cloud_model::resources::MINTED_FOR)
        {
            return None;
        }
        let age = velstra_cloud_model::meta::Timestamp::now()
            .0
            .saturating_sub(port.meta.created_at.0);
        (age < MINTED_PORT_GRACE_MS)
            .then(|| std::time::Duration::from_millis(MINTED_PORT_GRACE_MS - age))
    }

    async fn reconcile(&self, name: &str, object: Option<&Port>) -> Result<()> {
        let Some(port) = object else {
            return Ok(());
        };

        // Before the assignment, because the guard has to be on before any node
        // can be told to program the port.
        if self.guard(name, port).await? {
            return Ok(());
        }

        if self.collect_if_abandoned(name, port).await? {
            return Ok(());
        }

        // It stays with whom it is, and is given to nobody.
        if let Some(stranger) = stranger_in(port) {
            warn!(port = name, %stranger, "not assigned");
            return Ok(());
        }

        let holder = self.holder(&port.meta.name).await?;
        if port.spec.node == holder {
            // Level-triggered: the ordinary pass writes nothing at all, which is
            // what keeps a settled cell settled.
            return Ok(());
        }
        // "No guest uses it" takes the wire away from whichever node has it, and
        // it is not known while there is a guest nobody can read.
        if holder.is_none()
            && let Some(guest) = self.unreadable_guest_beside(&port.meta.name).await
        {
            warn!(
                port = name,
                %guest, "left where it is: this guest may use it and cannot be read"
            );
            return Ok(());
        }
        let mut next = port.clone();
        next.spec.node = holder.clone();
        next.meta.generation += 1;
        self.ports
            .update(&next, &Writer::controller("port"))
            .await?;
        match holder {
            Some(node) => info!(port = name, node, "assigned"),
            // Not an error and not a leak: the guest is gone, and the node that
            // carried the port lets go of the status on its own next pass.
            None => info!(port = name, "unassigned"),
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use velstra_cloud_model::{
        meta::{Condition, Meta, Placement, ResourceName, Timestamp, set_condition},
        resources::Resource,
    };
    use velstra_cloud_store::{MemoryStore, Store};

    use super::*;

    fn meta(name: &str) -> Meta {
        Meta::new(
            ResourceName::parse(name).unwrap(),
            Placement::new("eu-central", "cell-1"),
        )
    }

    async fn cell() -> (
        PortController,
        TypedStore<PortSpec, PortStatus>,
        TypedStore<InstanceSpec, InstanceStatus>,
    ) {
        let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let ports = TypedStore::new(store.clone(), "cell-1", "ports");
        let instances = TypedStore::new(store.clone(), "cell-1", "instances");
        (
            PortController::new(
                ports.clone(),
                Cached::start(
                    instances.clone(),
                    store.clone(),
                    velstra_cloud_store::prefix_for("cell-1", "instances"),
                ),
                instances.clone(),
                "cell-1",
            ),
            ports,
            instances,
        )
    }

    /// Reconcile `n` times.
    ///
    /// More than one, because the guard and the assignment are separate writes
    /// on purpose: the finalizer has to be on before anything can be told to
    /// program the port, so the first pass only takes the guard. A test that
    /// reconciled once and asserted on the assignment would be asserting on the
    /// pass before the one it means.
    async fn passes(
        controller: &PortController,
        ports: &TypedStore<PortSpec, PortStatus>,
        name: &str,
        n: usize,
    ) {
        for _ in 0..n {
            let port = ports.get(name).await.unwrap().unwrap();
            controller.reconcile(name, Some(&port)).await.unwrap();
        }
    }

    async fn a_port(ports: &TypedStore<PortSpec, PortStatus>, name: &str) {
        ports
            .create(
                &Resource::new(
                    meta(name),
                    PortSpec {
                        network: "projects/p1/networks/n1".into(),
                        subnet: "projects/p1/subnets/s1".into(),
                        ..Default::default()
                    },
                    PortStatus::default(),
                ),
                &velstra_cloud_model::access::Writer::controller("port"),
            )
            .await
            .unwrap();
    }

    async fn a_guest(
        instances: &TypedStore<InstanceSpec, InstanceStatus>,
        name: &str,
        port: &str,
        on: Option<&str>,
    ) {
        instances
            .create(
                &Resource::new(
                    meta(name),
                    InstanceSpec {
                        ports: vec![port.to_string()],
                        ..Default::default()
                    },
                    InstanceStatus {
                        node: on.map(str::to_string),
                        ..Default::default()
                    },
                ),
                &velstra_cloud_model::access::Writer::controller("port"),
            )
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_port_nobody_uses_belongs_to_nobody() {
        let (controller, ports, _) = cell().await;
        a_port(&ports, "projects/p1/ports/port-a").await;
        passes(&controller, &ports, "projects/p1/ports/port-a", 1).await;
        let before = ports
            .get("projects/p1/ports/port-a")
            .await
            .unwrap()
            .unwrap();
        passes(&controller, &ports, "projects/p1/ports/port-a", 1).await;
        let after = ports
            .get("projects/p1/ports/port-a")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(after.spec.node, None);
        assert_eq!(
            after.meta.revision, before.meta.revision,
            "a settled port was written to"
        );
    }

    #[tokio::test]
    async fn a_port_belongs_to_the_node_holding_the_guest_that_uses_it() {
        let (controller, ports, instances) = cell().await;
        a_port(&ports, "projects/p1/ports/port-a").await;
        a_guest(
            &instances,
            "projects/p1/instances/i1",
            "projects/p1/ports/port-a",
            Some("node-a"),
        )
        .await;
        passes(&controller, &ports, "projects/p1/ports/port-a", 2).await;
        let after = ports
            .get("projects/p1/ports/port-a")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(after.spec.node.as_deref(), Some("node-a"));
    }

    #[tokio::test]
    async fn a_guest_that_has_not_landed_yet_assigns_nothing() {
        // `spec.node` on the instance is where a scheduler wants it;
        // `status.node` is where it is. Assigning the port on the strength of
        // the first would hand it to a node that is not running anything.
        let (controller, ports, instances) = cell().await;
        a_port(&ports, "projects/p1/ports/port-a").await;
        a_guest(
            &instances,
            "projects/p1/instances/i1",
            "projects/p1/ports/port-a",
            None,
        )
        .await;
        passes(&controller, &ports, "projects/p1/ports/port-a", 2).await;
        let after = ports
            .get("projects/p1/ports/port-a")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(after.spec.node, None);
    }

    #[tokio::test]
    async fn reconciling_twice_writes_once() {
        let (controller, ports, instances) = cell().await;
        a_port(&ports, "projects/p1/ports/port-a").await;
        a_guest(
            &instances,
            "projects/p1/instances/i1",
            "projects/p1/ports/port-a",
            Some("node-a"),
        )
        .await;
        passes(&controller, &ports, "projects/p1/ports/port-a", 3).await;
        let after = ports
            .get("projects/p1/ports/port-a")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            after.meta.generation, 2,
            "a settled port was written to a second time"
        );
    }

    const PORT: &str = "projects/p1/ports/port-a";

    async fn deleting(ports: &TypedStore<PortSpec, PortStatus>) {
        let mut port = ports.get(PORT).await.unwrap().unwrap();
        port.meta.deleted_at = Some(Timestamp::now());
        ports
            .update(&port, &Writer::controller("api"))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn the_guard_goes_on_before_a_port_is_given_to_anybody() {
        let (controller, ports, _) = cell().await;
        a_port(&ports, PORT).await;
        passes(&controller, &ports, PORT, 1).await;
        let port = ports.get(PORT).await.unwrap().unwrap();
        assert!(
            port.meta.has_finalizer(NODE_RELEASE_FINALIZER),
            "a port could be deleted out from under the node carrying it"
        );
        assert_eq!(
            port.spec.node, None,
            "the guard pass also made the assignment; they have to be separate \
             writes or the guard is not on first"
        );
    }

    #[tokio::test]
    async fn a_port_a_node_still_carries_does_not_go() {
        // The leak this closes: `Api::delete` removes an object outright the
        // moment nothing holds it, so a deleted port used to vanish inside the
        // request that asked for it — leaving the tap on the machine and, on the
        // fabric datapath, a port holding an address and a MAC.
        let (controller, ports, instances) = cell().await;
        a_port(&ports, PORT).await;
        a_guest(&instances, "projects/p1/instances/i1", PORT, Some("node-a")).await;
        passes(&controller, &ports, PORT, 2).await;

        // The node claims it, the way an agent does.
        let mut claimed = ports.get(PORT).await.unwrap().unwrap();
        claimed.status.node = Some("node-a".into());
        ports
            .update(&claimed, &Writer::agent("node-a"))
            .await
            .unwrap();

        deleting(&ports).await;
        passes(&controller, &ports, PORT, 3).await;
        assert!(
            ports.get(PORT).await.unwrap().is_some(),
            "the port went while a node was still carrying it"
        );

        // The node reports what it observed.
        let mut released = ports.get(PORT).await.unwrap().unwrap();
        set_condition(
            &mut released.status.conditions,
            Condition::new(
                "Released",
                ConditionStatus::True,
                "Released",
                "this node holds nothing of it",
                released.meta.generation,
            ),
        );
        ports
            .update(&released, &Writer::agent("node-a"))
            .await
            .unwrap();

        passes(&controller, &ports, PORT, 2).await;
        assert!(
            ports.get(PORT).await.unwrap().is_none(),
            "a released port stayed"
        );
    }

    #[tokio::test]
    async fn a_port_no_node_ever_carried_can_still_be_deleted() {
        // Nothing will ever write `Released` on it, so waiting for one would be
        // a guard nobody can lift. A port is created before the guest that will
        // use it and may never be used at all.
        let (controller, ports, _) = cell().await;
        a_port(&ports, PORT).await;
        passes(&controller, &ports, PORT, 1).await;
        deleting(&ports).await;
        passes(&controller, &ports, PORT, 2).await;
        assert!(
            ports.get(PORT).await.unwrap().is_none(),
            "a port nobody ever carried could not be deleted"
        );
    }
}

#[cfg(test)]
mod a_wire_nobody_will_ever_come_back_for {
    use std::sync::Arc;

    use velstra_cloud_model::{
        meta::{Meta, Placement, ResourceName},
        resources::{MINTED_FOR, Resource},
    };
    use velstra_cloud_store::{MemoryStore, Store};

    use super::*;

    const PORT: &str = "projects/p1/ports/port-abc";
    const GUEST: &str = "projects/p1/instances/eine";

    fn marked(name: &str, guest: Option<&str>) -> Meta {
        let mut meta = Meta::new(
            ResourceName::parse(name).unwrap(),
            Placement::new("eu-central", "cell-1"),
        );
        if let Some(guest) = guest {
            meta.labels
                .insert(MINTED_FOR.to_string(), guest.to_string());
        }
        meta
    }

    async fn cell() -> (
        PortController,
        TypedStore<PortSpec, PortStatus>,
        TypedStore<InstanceSpec, InstanceStatus>,
    ) {
        let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let ports = TypedStore::new(store.clone(), "cell-1", "ports");
        let instances = TypedStore::new(store.clone(), "cell-1", "instances");
        (
            PortController::new(
                ports.clone(),
                velstra_cloud_store::Cached::start(
                    instances.clone(),
                    store.clone(),
                    velstra_cloud_store::prefix_for("cell-1", "instances"),
                ),
                instances.clone(),
                "cell-1",
            ),
            ports,
            instances,
        )
    }

    async fn a_port(ports: &TypedStore<PortSpec, PortStatus>, guest: Option<&str>) -> Port {
        let object = Resource::new(
            marked(PORT, guest),
            PortSpec {
                network: "projects/p1/networks/default".into(),
                subnet: "projects/p1/subnets/default".into(),
                ..Default::default()
            },
            PortStatus::default(),
        );
        ports
            .create(&object, &Writer::controller("test"))
            .await
            .unwrap();
        // With its guard on, as the first pass puts it.
        let mut next = ports.get(PORT).await.unwrap().unwrap();
        next.meta.add_finalizer(NODE_RELEASE_FINALIZER);
        ports
            .update(&next, &Writer::controller("test"))
            .await
            .unwrap();
        ports.get(PORT).await.unwrap().unwrap()
    }

    /// A guest that exists keeps its wire, even when the cache has not been
    /// told about it yet.
    ///
    /// The cache is a view that lags, and a lagging view says "absent" about
    /// something created a moment ago. Every other question here can live with
    /// that; this one cannot, because it *deletes*. Seen on a live cell: a
    /// guest created, and its own default port collected four seconds later by
    /// a pass that had not yet heard of the guest — leaving the instance naming
    /// a wire that would never exist again, with `HostActions: port … is not in
    /// the store yet` for ever.
    #[tokio::test]
    async fn a_guest_the_cache_has_not_caught_up_with_keeps_its_port() {
        let (controller, ports, instances) = cell().await;
        let port = a_port(&ports, Some(GUEST)).await;
        // Written to the store *after* the cache in front of the controller
        // started, which is exactly the race: the guest exists and the cache
        // has not been told.
        instances
            .create(
                &Resource::new(
                    velstra_cloud_model::meta::Meta::new(
                        GUEST.parse().unwrap(),
                        velstra_cloud_model::meta::Placement::new("eu", "cell-1"),
                    ),
                    InstanceSpec::default(),
                    InstanceStatus::default(),
                ),
                &Writer::controller("test"),
            )
            .await
            .unwrap();

        controller.reconcile(PORT, Some(&port)).await.unwrap();

        assert!(
            ports.get(PORT).await.unwrap().is_some(),
            "a port was collected out from under a guest the cache had not seen"
        );
    }

    /// **A port younger than its own guest's write keeps its wire.**
    ///
    /// `Api::create` mints a guest's default port from inside the
    /// instance-create request and writes the guest afterwards. Between those
    /// two writes the guest is in no store at all, so the cache says gone, the
    /// store says gone, and both are telling the truth about a guest that is
    /// about to exist. Measured on a live cell: three guests out of three lost
    /// their own default port a few dozen milliseconds after it was made, and
    /// because a guest does not run until every port it names is programmed,
    /// none of them ever booted — `HostActions: port … is not in the store yet`
    /// for ever, on a wire nothing would ever mint again.
    #[tokio::test]
    async fn a_port_minted_a_moment_ago_is_not_yet_abandoned() {
        let (controller, ports, _instances) = cell().await;
        // Marked for a guest that is in neither the cache nor the store, which
        // is exactly what the window looks like from here.
        let port = a_port(&ports, Some(GUEST)).await;
        assert!(
            velstra_cloud_model::meta::Timestamp::now()
                .0
                .saturating_sub(port.meta.created_at.0)
                < MINTED_PORT_GRACE_MS,
            "the fixture's port has to be young for this test to mean anything"
        );
        assert!(controller.requeue_after(Some(&port)).is_some());

        controller.reconcile(PORT, Some(&port)).await.unwrap();

        assert!(
            ports.get(PORT).await.unwrap().is_some(),
            "a port was collected in the window between its guest being minted \
             a wire and the guest being written"
        );
    }

    /// And once it is old enough, a guest that really is gone still takes its
    /// wire with it — the grace delays the collection, it does not cancel it.
    #[tokio::test]
    async fn an_old_minted_port_whose_guest_never_arrived_is_still_collected() {
        let (controller, ports, _instances) = cell().await;
        let mut port = a_port(&ports, Some(GUEST)).await;
        // Older than the grace, which on a real cell is a guest that was
        // deleted rather than one that is being written.
        port.meta.created_at = velstra_cloud_model::meta::Timestamp(
            velstra_cloud_model::meta::Timestamp::now().0 - MINTED_PORT_GRACE_MS - 1_000,
        );
        ports
            .update(&port, &Writer::controller("test"))
            .await
            .unwrap();
        let port = ports.get(PORT).await.unwrap().unwrap();

        assert!(controller.requeue_after(Some(&port)).is_none());

        controller.reconcile(PORT, Some(&port)).await.unwrap();

        for _ in 0..3 {
            let stored = ports.get(PORT).await.unwrap();
            controller.reconcile(PORT, stored.as_ref()).await.unwrap();
        }
        assert!(
            ports.get(PORT).await.unwrap().is_none(),
            "a wire outlived the guest it was minted for"
        );
    }

    #[tokio::test]
    async fn a_minted_port_goes_when_its_guest_does() {
        // Nobody asked for this port and nobody knows its name — it exists so a
        // customer would not have to build a network, a subnet and a port before
        // they could have a machine. Which means when the guest goes there is
        // nothing left in the world that would think to remove it. Six of them
        // piled up in one project over an afternoon of testing, each holding an
        // address, and each leaving a gateway on a bridge that outlived its
        // network.
        let (controller, ports, _instances) = cell().await;
        let mut port = a_port(&ports, Some(GUEST)).await;
        // Past the grace: a port this old whose guest is in no store is one
        // whose guest was deleted, not one whose guest is mid-write. The
        // grace itself is pinned by the two tests above.
        port.meta.created_at = velstra_cloud_model::meta::Timestamp(
            velstra_cloud_model::meta::Timestamp::now().0 - MINTED_PORT_GRACE_MS - 1_000,
        );
        ports
            .update(&port, &Writer::controller("test"))
            .await
            .unwrap();
        let port = ports.get(PORT).await.unwrap().unwrap();

        controller.reconcile(PORT, Some(&port)).await.unwrap();

        let after = ports.get(PORT).await.unwrap();
        assert!(
            after.is_none_or(|p| p.meta.is_deleting()),
            "a wire nobody will ever come back for was left holding an address"
        );
    }

    /// The node that has the wire takes it down for a port that is stored and on its way
    /// out, so it is stored until the node says that it has.
    #[tokio::test]
    async fn a_minted_port_goes_once_its_node_has_taken_the_wire_down() {
        let (controller, ports, _instances) = cell().await;
        let mut port = a_port(&ports, Some(GUEST)).await;
        port.meta.created_at.0 -= MINTED_PORT_GRACE_MS + 1_000;
        port.spec.node = Some("node-a".into());
        port.meta.generation += 1;
        let test = Writer::controller("test");
        ports.update(&port, &test).await.unwrap();
        let mut wired = ports.get(PORT).await.unwrap().unwrap();
        wired.status.node = Some("node-a".into());
        let node = Writer::agent("node-a");
        ports.update(&wired, &node).await.unwrap();
        let passes = async || {
            for _ in 0..4 {
                let stored = ports.get(PORT).await.unwrap();
                controller.reconcile(PORT, stored.as_ref()).await.unwrap();
            }
        };
        passes().await;
        let going = ports.get(PORT).await.unwrap().expect("its node has it");
        assert!(going.meta.is_deleting());
        assert_eq!(going.status.node.as_deref(), Some("node-a"));

        let mut released = going;
        velstra_cloud_model::meta::set_condition(
            &mut released.status.conditions,
            velstra_cloud_model::Condition::new(
                "Released",
                ConditionStatus::True,
                "Released",
                "",
                released.meta.generation,
            ),
        );
        ports.update(&released, &node).await.unwrap();
        passes().await;
        assert!(ports.get(PORT).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn a_minted_port_whose_guest_is_still_there_is_left_alone() {
        let (controller, ports, instances) = cell().await;
        let port = a_port(&ports, Some(GUEST)).await;
        instances
            .create(
                &Resource::new(
                    marked(GUEST, None),
                    InstanceSpec {
                        ports: vec![PORT.to_string()],
                        ..Default::default()
                    },
                    InstanceStatus::default(),
                ),
                &Writer::controller("test"),
            )
            .await
            .unwrap();

        controller.reconcile(PORT, Some(&port)).await.unwrap();

        let after = ports
            .get(PORT)
            .await
            .unwrap()
            .expect("the port was removed");
        assert!(!after.meta.is_deleting());
    }

    #[tokio::test]
    async fn a_port_somebody_made_themselves_is_theirs_empty_or_not() {
        // The reason the collection is keyed on the mark and not on "is anything
        // using it": a port made deliberately — for an address that has to
        // outlive the machine — is unused for exactly as long as its owner
        // wants, and removing it is the one thing they cannot undo.
        let (controller, ports, _instances) = cell().await;
        let port = a_port(&ports, None).await;

        controller.reconcile(PORT, Some(&port)).await.unwrap();

        let after = ports
            .get(PORT)
            .await
            .unwrap()
            .expect("somebody's port was removed");
        assert!(!after.meta.is_deleting());
    }
}
