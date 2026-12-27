//! What the agent of a node or of a pool is told: its share of the cell.
//!
//! Which objects are in it is [`velstra_cloud_model::share`]'s to say. This reads
//! what that is worked out from, and answers a list, a watch and a get with it.
//! The token says whose share it is; what the request says is only checked.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex},
};

use futures::{Stream, StreamExt, stream::BoxStream};
use serde_json::Value;
use velstra_cloud_model::{
    assignment::{Assignee, concerns, is_assigned_to, reads},
    authz::Verb,
    ceph::CephClusterSpec,
    meta::{ResourceName, Revision, Timestamp},
    security::{Remote, SecurityGroupSpec},
    share::{Extent, Page, Share},
    unread::Unread,
};

use super::{Api, Filter, Gate, Listing, WatchEvent, name_of, places};
use crate::{
    auth::Identity,
    error::{ApiError, ApiResult, Code},
    membership,
    paging::Paging,
};

/// What was worked out last, by agent.
#[derive(Default)]
pub(super) struct Shares {
    known: Mutex<BTreeMap<String, Known>>,
    /// What could not be told, by agent and kind, so that it is logged once.
    doubted: Mutex<BTreeMap<(String, String), BTreeSet<String>>>,
}

struct Known {
    /// The copies it was worked out from.
    at: [Revision; 3],
    share: Arc<Share>,
}

/// A collection as it was read.
struct Read {
    objects: Vec<Arc<Value>>,
    unread: Vec<Unread>,
    /// As of when, if it is the copy in memory.
    at: Option<Revision>,
}

impl Read {
    fn page(&self) -> Page<'_> {
        Page {
            objects: &self.objects,
            unread: &self.unread,
        }
    }
}

/// A watch of an agent.
struct Telling {
    api: Api,
    me: Assignee,
    kind: String,
    events: BoxStream<'static, WatchEvent>,
    /// The names it has been told of. A delete says no more than a name.
    told: BTreeSet<String>,
    /// Between these a delete may be of something it was told of before.
    unsure: Option<(Revision, Revision)>,
    is_over: bool,
}

impl Api {
    /// Refuses an agent what it has no use for, and the share of another.
    fn is_for_agent(me: &Assignee, kind: &str, filter: &Filter) -> ApiResult<()> {
        if filter.assignee.as_ref().is_some_and(|asked| asked != me) {
            return Err(ApiError::forbidden(format!(
                "this is the token of {}, and an agent is told what is its own",
                me.id()
            )));
        }
        if reads(me, kind) {
            return Ok(());
        }
        let agent = match me {
            Assignee::Node(_) => "a node",
            Assignee::Pool(_) => "a pool",
        };
        Err(ApiError::forbidden(format!(
            "{kind} are nothing the agent of {agent} works with"
        )))
    }

    /// One object, as far as this agent is told of it.
    pub(super) async fn get_told(
        &self,
        me: &Assignee,
        name: &ResourceName,
        who: &Identity,
    ) -> ApiResult<Value> {
        let kind = name.collection();
        if let Err(refused) = Self::is_for_agent(me, kind, &Filter::none()) {
            return Err(self.refused_to(who, name, refused).await);
        }
        let document = self.collection(kind)?.get(&name.to_string()).await?;
        let document = document.ok_or_else(|| ApiError::not_found(name))?;
        let share = self.share_for_a_name(me, kind, &document).await?;
        match share.extent(kind, &document) {
            Extent::Whole if kind == membership::GROUPS => {
                self.membership().await?.tell(document).map_err(|name| {
                    ApiError::internal(format!(
                        "who is in {name} cannot be told: a port of its project cannot be read"
                    ))
                })
            }
            Extent::Whole => Ok(document),
            Extent::Short => share.shorten(kind, &document).ok_or_else(|| {
                ApiError::internal(format!("{name} is another's, and cannot be told in short"))
            }),
            Extent::Nothing => {
                let refused = ApiError::forbidden(format!("{name} is not needed by {}", me.id()));
                Err(self.refused_to(who, name, refused).await)
            }
        }
    }

    async fn refused_to(&self, who: &Identity, name: &ResourceName, why: ApiError) -> ApiError {
        self.record_refusal(who, Verb::Read, name, &why.message)
            .await;
        why
    }

    /// A page of what this agent is told.
    pub(super) async fn list_told(
        &self,
        me: &Assignee,
        parent: &str,
        kind: &str,
        filter: &Filter,
        paging: &Paging,
    ) -> ApiResult<Listing> {
        Self::is_for_agent(me, kind, filter)?;
        may_be_under(parent, kind)?;
        // A receiver opens what is attached to a guest before any of it is its own.
        // It asks for the attachments of that guest's project, and names no node.
        let (share, assignee) = match me {
            Assignee::Node(node)
                if kind == "attachments" && !parent.is_empty() && filter.assignee.is_none() =>
            {
                let share = self.arriving_at(node).await?;
                (Arc::new(Arc::unwrap_or_clone(share).listing_moves()), None)
            }
            _ => (self.share_for(me, kind).await?, Some(me.clone())),
        };
        let gate = Gate::Machine(share);
        let filter = Filter {
            assignee,
            ..filter.clone()
        };
        self.list_gated(parent, kind, &filter, paging, &gate).await
    }

    /// What happens to what this agent is told.
    pub(super) async fn watch_told(
        &self,
        me: &Assignee,
        parent: &str,
        kind: &str,
        from: Option<Revision>,
        filter: Filter,
    ) -> ApiResult<impl Stream<Item = WatchEvent> + Send + use<>> {
        Self::is_for_agent(me, kind, &filter)?;
        may_be_under(parent, kind)?;
        let filter = Filter {
            assignee: Some(me.clone()),
            ..filter
        };
        // Before the list, so that nothing falls between the two.
        let gate = Gate::Machine(Arc::new(Share::empty(me.clone())));
        let events = self.watch_gated(parent, kind, from, filter, gate)?.boxed();
        let own = Filter {
            assignee: Some(me.clone()),
            ..Filter::none()
        };
        let unpaged = Paging::unpaged();
        let listed = self.list_told(me, parent, kind, &own, &unpaged).await?;
        let unread = listed.unreadable.iter().map(|unread| unread.name.clone());
        let telling = Telling {
            api: self.clone(),
            me: me.clone(),
            kind: kind.to_string(),
            events,
            told: listed
                .items
                .iter()
                .filter_map(name_of)
                .chain(unread)
                .collect(),
            unsure: from.map(|from| (from, listed.revision)),
            is_over: false,
        };
        Ok(futures::stream::unfold(telling, Telling::next))
    }

    /// The names a node's resolver answers with: those on the subnets of its guests.
    pub(super) async fn subnets_told(&self, who: &Identity) -> ApiResult<Option<Arc<Share>>> {
        match crate::sessions::agent(who) {
            Some(me @ Assignee::Node(_)) => Ok(Some(self.share_of(&me).await?)),
            None if self.is_operator(who) => Ok(None),
            _ => Err(ApiError::forbidden(
                "the directory is what a node's resolver answers from; nobody else is told",
            )),
        }
    }

    /// What this agent is told of one kind, for a list or an event.
    async fn share_for(&self, me: &Assignee, kind: &str) -> ApiResult<Arc<Share>> {
        let mut share = match kind {
            "networks" | "subnets" | "security-groups" | "load-balancers" | "floatingips"
            | "images" | "device-classes" | "backups" | "backup-targets" => {
                self.share_of(me).await?
            }
            _ => Arc::new(Share::empty(me.clone())),
        };
        match (kind, me) {
            ("networks" | "subnets", Assignee::Node(node)) => {
                let share = Arc::make_mut(&mut share);
                share.announces = self.announced_by(node).await?;
                self.add_segments(kind, share).await?;
                if kind == "networks" {
                    self.add_numbers(share).await?;
                }
            }
            ("floatingips", Assignee::Node(node)) => {
                Arc::make_mut(&mut share).announces = self.announced_by(node).await?;
            }
            ("security-groups", _) => self.add_admitted(Arc::make_mut(&mut share)).await?,
            ("images", Assignee::Node(node)) => {
                Arc::make_mut(&mut share).on_disk = self.images_on(node).await?;
            }
            ("backup-targets", _) => self.add_targets(Arc::make_mut(&mut share)).await?,
            ("nodes", Assignee::Node(node)) => {
                Arc::make_mut(&mut share).is_in_ceph = self.is_in_ceph(node).await?;
            }
            _ => {}
        }
        self.log_doubts(kind, &share);
        Ok(share)
    }

    /// The same for one object that was asked for by name.
    ///
    /// Who asks for a guest by name does so because it is not in the list. So
    /// before it is told that the guest is another's, the store is asked whether it
    /// is on its way here: the copies in memory may not have that yet.
    async fn share_for_a_name(
        &self,
        me: &Assignee,
        kind: &str,
        document: &Value,
    ) -> ApiResult<Arc<Share>> {
        if !is_assigned_to(kind, me) {
            return self.share_for(me, kind).await;
        }
        let share = self.share_of(me).await?;
        self.log_doubts(kind, &share);
        match (me, share.extent(kind, document)) {
            (Assignee::Node(node), Extent::Short) => self.arriving_at(node).await,
            _ => Ok(share),
        }
    }

    /// The guests that move from or to this node, from the store.
    async fn arriving_at(&self, node: &str) -> ApiResult<Arc<Share>> {
        let moves = self.read_stored("migrations").await?;
        let none = Page::default();
        let mut share = Share::of_node(node, moves.page(), none, none, Timestamp::now());
        let instances = self.collection("instances")?;
        for guest in share.guests().clone() {
            match instances.get(&guest).await {
                Ok(Some(guest)) => share.add_guest(&guest),
                Ok(None) => {}
                Err(e) if e.code == Code::Unavailable => return Err(e),
                Err(_) => share.doubt(&guest),
            }
        }
        Ok(Arc::new(share))
    }

    /// What this agent holds and what that names. Worked out again when one of the
    /// collections it follows from has changed.
    async fn share_of(&self, me: &Assignee) -> ApiResult<Arc<Share>> {
        let Assignee::Node(node) = me else {
            let volumes = self.read("volumes").await?;
            return Ok(Arc::new(Share::of_pool(me.id(), volumes.page())));
        };
        let moves = self.read("migrations").await?;
        let instances = self.read("instances").await?;
        let ports = self.read("ports").await?;
        let now = Timestamp::now();
        let at = match (moves.at, instances.at, ports.at) {
            (Some(moves), Some(instances), Some(ports)) => Some([moves, instances, ports]),
            _ => None,
        };
        let shares = &self.inner.shares;
        if let Some(known) = shares.known.lock().unwrap().get(node)
            && Some(known.at) == at
            && known.share.until().is_none_or(|until| now < until)
        {
            return Ok(known.share.clone());
        }
        let share = Share::of_node(node, moves.page(), instances.page(), ports.page(), now);
        let share = Arc::new(share);
        if let Some(at) = at {
            let known = Known {
                at,
                share: share.clone(),
            };
            shares.known.lock().unwrap().insert(node.clone(), known);
        }
        Ok(share)
    }

    /// From memory where this process keeps a copy, because every agent asks.
    ///
    /// Not from a copy that has lost the store. An agent takes down what it is no
    /// longer told, and with no answer it leaves everything as it is.
    async fn read(&self, kind: &str) -> ApiResult<Read> {
        let served = self.inner.served.read().unwrap().get(kind).cloned();
        let Some(served) = served else {
            return self.read_stored(kind).await;
        };
        let view = served.all().await?;
        if view.is_behind {
            return Err(ApiError::new(
                Code::Unavailable,
                format!("the copy of the {kind} is being read again; ask again"),
            ));
        }
        Ok(Read {
            objects: view.objects,
            unread: view.unreadable,
            at: Some(view.revision),
        })
    }

    async fn read_stored(&self, kind: &str) -> ApiResult<Read> {
        let page = self.collection(kind)?.list_accounted().await?;
        Ok(Read {
            objects: page.documents.into_iter().map(Arc::new).collect(),
            unread: page.unreadable,
            at: None,
        })
    }

    /// The external networks, if this node is a gateway that announces them.
    async fn announced_by(&self, node: &str) -> ApiResult<Option<BTreeSet<String>>> {
        let peers = self.read_stored("bgp-peers").await?;
        let is_gateway = peers.objects.iter().any(|peer| concerns(peer, node))
            || peers.unread.iter().any(|peer| peer.may_concern_node(node));
        if !is_gateway {
            return Ok(None);
        }
        let networks = self.read_stored("networks").await?;
        let external = networks
            .objects
            .iter()
            .filter(|network| network["spec"]["external"] == Value::Bool(true))
            .filter_map(|network| name_of(network));
        let unread = networks.unread.iter().map(|network| network.name.clone());
        Ok(Some(external.chain(unread).collect()))
    }

    /// The subnets of the balancers and floating IPs it is told of, and for a list of
    /// networks those that these are on.
    async fn add_segments(&self, kind: &str, share: &mut Share) -> ApiResult<()> {
        for front in ["load-balancers", "floatingips"] {
            share.add_subnets_of(front, self.read_stored(front).await?.page());
        }
        if kind == "subnets" {
            return Ok(());
        }
        let subnets = self.collection("subnets")?;
        for name in share.subnets().clone() {
            match subnets.get(&name).await {
                Ok(Some(subnet)) => {
                    if let Some(network) = subnet["spec"]["network"].as_str() {
                        share.add_network(network);
                    }
                }
                Ok(None) => {}
                Err(e) if e.code == Code::Unavailable => return Err(e),
                Err(_) => share.doubt(&name),
            }
        }
        Ok(())
    }

    /// The numbers of the networks it is told whole. Where these are not named one by
    /// one, all networks are gone through.
    async fn add_numbers(&self, share: &mut Share) -> ApiResult<()> {
        if share.announces.is_some() || !share.doubts().is_empty() {
            for network in self.read_stored("networks").await?.objects {
                share.add_number(&network);
            }
            return Ok(());
        }
        let networks = self.collection("networks")?;
        for name in share.networks().clone() {
            match networks.get(&name).await {
                Ok(Some(network)) => share.add_number(&network),
                Ok(None) => {}
                Err(e) if e.code == Code::Unavailable => return Err(e),
                // It gets no wire while nobody can read it.
                Err(_) => {}
            }
        }
        Ok(())
    }

    /// The groups that the rules of its own admit, whose members come with them.
    async fn add_admitted(&self, share: &mut Share) -> ApiResult<()> {
        let groups = self.collection(membership::GROUPS)?;
        for name in share.groups().clone() {
            let group = match groups.get(&name).await {
                Ok(Some(group)) => group,
                Ok(None) => continue,
                Err(e) if e.code == Code::Unavailable => return Err(e),
                Err(_) => {
                    share.doubt(&name);
                    continue;
                }
            };
            let Ok(spec) = serde_json::from_value::<SecurityGroupSpec>(group["spec"].clone())
            else {
                share.doubt(&name);
                continue;
            };
            for rule in spec.rules {
                if let Remote::Group(admitted) = rule.remote {
                    share.add_group(&admitted);
                }
            }
        }
        Ok(())
    }

    /// What a node says it has of images, or `None` when nobody can tell.
    async fn images_on(&self, node: &str) -> ApiResult<Option<BTreeSet<String>>> {
        let Some(status) = self.node_status(node).await? else {
            return Ok(None);
        };
        let named = |field: &str| {
            let listed = status[field].as_array().cloned().unwrap_or_default();
            listed
                .into_iter()
                .filter_map(|name| name.as_str().map(String::from))
        };
        Ok(Some(named("images").chain(named("fetching")).collect()))
    }

    async fn node_status(&self, node: &str) -> ApiResult<Option<Value>> {
        match self
            .collection("nodes")?
            .get(&format!("nodes/{node}"))
            .await
        {
            Ok(found) => Ok(found.map(|mut node| node["status"].take())),
            Err(e) if e.code == Code::Unavailable => Err(e),
            Err(_) => Ok(None),
        }
    }

    /// The targets its captures or backups name, and where its images come from.
    async fn add_targets(&self, share: &mut Share) -> ApiResult<()> {
        match share.who() {
            Assignee::Node(_) => share.add_captures(self.read_stored("captures").await?.page()),
            Assignee::Pool(_) => share.add_backups(self.read_stored("backups").await?.page()),
        }
        let images = self.collection("images")?;
        for name in share.images().clone() {
            match images.get(&name).await {
                Ok(Some(image)) => {
                    let source = image["spec"]["source_url"].as_str();
                    share.sources.extend(source.map(String::from));
                }
                Ok(None) => {}
                Err(e) if e.code == Code::Unavailable => return Err(e),
                Err(_) => share.doubt(&name),
            }
        }
        Ok(())
    }

    /// Whether the cluster names this node. What the node says of itself does not
    /// count: it is told more for this.
    async fn is_in_ceph(&self, node: &str) -> ApiResult<bool> {
        let clusters = self.read_stored("ceph-clusters").await?;
        let is_named = |cluster: &Arc<Value>| {
            let spec: Option<CephClusterSpec> =
                serde_json::from_value(cluster["spec"].clone()).ok();
            spec.is_none_or(|spec| {
                spec.monitors.iter().any(|monitor| monitor == node)
                    || spec.osds.iter().any(|osd| osd.node == node)
            })
        };
        Ok(!clusters.unread.is_empty() || clusters.objects.iter().any(is_named))
    }

    /// Say once which object does not say what it needs, and what follows.
    fn log_doubts(&self, kind: &str, share: &Share) {
        let agent = share.who().id().to_string();
        let mut doubted = self.inner.shares.doubted.lock().unwrap();
        let before = doubted
            .entry((agent.clone(), kind.to_string()))
            .or_default();
        if *before == *share.doubts() {
            return;
        }
        for name in share.doubts().difference(before) {
            tracing::warn!(
                agent,
                kind,
                object = name,
                "this object cannot be read and does not say what it needs, so the agent is \
                 told all of this kind in its project"
            );
        }
        *before = share.doubts().clone();
    }
}

impl Telling {
    /// The next thing to say, and the watch after it.
    async fn next(mut self) -> Option<(WatchEvent, Self)> {
        while !self.is_over {
            let said = match self.events.next().await? {
                WatchEvent::Put(document) => self.put(document).await,
                WatchEvent::Delete { name, revision } => self.deleted(name, revision),
                WatchEvent::Resync => Some(WatchEvent::Resync),
            };
            if let Some(event) = said {
                self.is_over = event == WatchEvent::Resync;
                return Some((event, self));
            }
        }
        None
    }

    /// With what it holds now, not when it began to watch.
    async fn put(&mut self, document: Value) -> Option<WatchEvent> {
        let Ok(share) = self.api.share_for(&self.me, &self.kind).await else {
            return Some(WatchEvent::Resync);
        };
        let document = match share.extent_in_list(&self.kind, &document) {
            Extent::Whole => document,
            Extent::Short => share.shorten(&self.kind, &document)?,
            Extent::Nothing => return None,
        };
        self.told.extend(name_of(&document));
        Some(WatchEvent::Put(document))
    }

    /// One it was never told of is no news to it. Where that cannot be known, it
    /// lists again.
    fn deleted(&mut self, name: String, revision: Revision) -> Option<WatchEvent> {
        if self.told.remove(&name) {
            return Some(WatchEvent::Delete { name, revision });
        }
        let (from, listed) = self.unsure?;
        (from < revision && revision <= listed).then_some(WatchEvent::Resync)
    }
}

fn may_be_under(parent: &str, kind: &str) -> ApiResult<()> {
    if parent.is_empty() {
        return Ok(());
    }
    ResourceName::parse(parent).map_err(ApiError::from)?;
    places::can_be_under(parent, kind)
}
