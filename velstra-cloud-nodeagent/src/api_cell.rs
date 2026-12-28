//! Reading the cell through the API, filtered to this node.
//!
//! The other half of [`crate::cell`]. Where [`crate::cell::StoreCell`] reads the
//! store and gets the whole cell, this asks the API for `?node=<me>` and gets
//! this node's share — and the API serves every node from one watch per
//! collection rather than one per node.
//!
//! ## Why REST and not gRPC
//!
//! Both are the same handlers underneath. REST covers **every** collection,
//! including security groups, which the protobuf surface does not describe at
//! all — and a node needs those, because a group's membership is what lets it
//! expand a rule that names another group without reading every port in the
//! cell. Using the transport that covers the whole contract beat adding six
//! messages to a schema to avoid an HTTP client.
//!
//! ## What a wake-up is
//!
//! Server-sent events, one stream per assigned collection, and the body is
//! thrown away. A pass is level-triggered and re-reads what this node owns, so
//! the only thing a stream has to carry is "look again" — which is what makes it
//! safe for it to be an unreliable channel rather than a protocol, and why a
//! dropped stream costs latency until the next resync and nothing else.

use std::{sync::Arc, time::Duration};

use async_trait::async_trait;
use http_body_util::BodyExt;
use hyper::{Request, StatusCode};
use hyper_util::rt::TokioIo;
use rustls_pki_types::pem::PemObject;
use serde::de::DeserializeOwned;
use serde_json::Value;
use velstra_cloud_model::{
    meta::ResourceName,
    migration::Migration,
    resources::{Attachment, Image, Instance, Network, Port, Subnet},
    security::SecurityGroup,
    unread::Unread,
};

use crate::{
    cell::CellReader,
    host::{HostError, Result},
    listed::Listed,
};

/// How long to wait for one read. Long enough for a busy API, short enough that
/// a wedged one becomes a counted failure and a retried pass rather than an
/// agent that has stopped.
///
/// **Every await that touches the network is inside one of these**, which it
/// was not: the bound covered waiting for the response *headers* and nothing
/// else. Connecting had no bound and reading the body had no bound, so a
/// connection that opened and then went quiet mid-answer parked the pass for
/// ever.
///
/// Found on a live cell. A node's agent had not reported for fourteen hours:
/// the process was up, every thread in `futex_wait`, twenty-seven seconds of
/// CPU across fifteen hours, five established connections to the API with
/// nothing queued on any of them. Its guests were still running, which is by
/// design — and that is the whole danger. The agent's loop is serial, so the
/// pass that was parked was also the pass that reports the heartbeat *and* the
/// pass that runs `self_fence_pass`. A node in that state is one the control
/// plane eventually takes for gone while its guests keep writing, which is the
/// exact failure `velstra_cloud_model::ha` says the self-fence exists to
/// prevent.
const READ_TIMEOUT: Duration = Duration::from_secs(20);

/// How long to wait for the far end to accept a connection and finish TLS.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// The API sends a keep-alive every fifteen seconds, even on a quiet watch.
/// Missing three is a broken stream, not a reason to wait indefinitely.
const WATCH_IDLE_TIMEOUT: Duration = Duration::from_secs(45);

struct ConnectionPump(tokio::task::JoinHandle<()>);

impl Drop for ConnectionPump {
    fn drop(&mut self) {
        self.0.abort();
    }
}

pub struct ApiCell {
    /// `http://host:port`, no trailing slash.
    base: String,
    /// `host:port`, for the connection and the `Host` header.
    authority: String,
    token: String,
    /// How this agent names itself to the API, as the query parameter it sends:
    /// `node=node-a` or `pool=pool-a`. One field rather than two, because an
    /// agent is one or the other and the API refuses both at once.
    who: String,
    /// Every object this node reads lives under one project today. Kept as a
    /// field because the day it does not, this is the one place that changes.
    parent: String,
    /// The TLS client config, when the API is https. `None` is plain HTTP.
    tls: Option<std::sync::Arc<tokio_rustls::rustls::ClientConfig>>,
}

/// What the API's certificate has to name: the host of `authority`. An IPv6
/// address is in brackets there, and they are not a part of it.
fn certificate_name(authority: &str) -> &str {
    let bracketed = authority
        .strip_prefix('[')
        .and_then(|rest| rest.split_once(']'));
    match bracketed {
        Some((address, _)) => address,
        None => authority
            .rsplit_once(':')
            .map_or(authority, |(host, _)| host),
    }
}

/// A client config whose **only** root is the cell's own certificate.
///
/// Pinning, not PKI: a self-signed API certificate verifies against nothing a
/// system store holds, and shipping `danger_accept_invalid_certs` instead would
/// mean any machine on the path can be the API. The file the agent trusts is
/// the file the operator was shown the fingerprint of.
fn tls_config(ca_path: &str) -> Result<std::sync::Arc<tokio_rustls::rustls::ClientConfig>> {
    let pem =
        std::fs::read(ca_path).map_err(|e| HostError::failed(format!("reading {ca_path}: {e}")))?;
    let mut roots = tokio_rustls::rustls::RootCertStore::empty();
    for cert in rustls_pki_types::CertificateDer::pem_slice_iter(&pem) {
        let cert = cert.map_err(|e| HostError::failed(format!("{ca_path}: {e}")))?;
        roots
            .add(cert)
            .map_err(|e| HostError::failed(format!("{ca_path} is not usable as a root: {e}")))?;
    }
    if roots.is_empty() {
        return Err(HostError::failed(format!(
            "{ca_path} holds no certificate to trust"
        )));
    }
    let config = tokio_rustls::rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(std::sync::Arc::new(config))
}

/// Either side of the line, behind one type, so the HTTP client above does not
/// care which it got.
type IoStream = TokioIo<Box<dyn Stream>>;
trait Stream: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + Unpin {}
impl<T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + Unpin> Stream for T {}

impl ApiCell {
    /// `base` is the API's URL; `token` is what goes in `authorization`.
    /// A reader for a node.
    pub fn for_node(base: &str, token: &str, node: &str) -> Result<Self> {
        Self::new(base, token, &format!("node={node}"))
    }

    /// A reader for a storage pool.
    pub fn for_pool(base: &str, token: &str, pool: &str) -> Result<Self> {
        Self::new(base, token, &format!("pool={pool}"))
    }

    fn new(base: &str, token: &str, who: &str) -> Result<Self> {
        let base = base.trim_end_matches('/').to_string();
        // Two schemes, two trust stories, both explicit. `http://` is what a
        // developer cell speaks. `https://` is what a cell speaks the moment
        // `quickstart` makes it a certificate — and the agent broke the day
        // that landed: this client refused anything but http, so the whole
        // node was cut off from its cell, every guest on it stuck at
        // `Unknown`, and the log filled with "invalid HTTP version parsed",
        // which is what a TLS greeting looks like to an HTTP parser.
        let (tls, authority) = if let Some(rest) = base.strip_prefix("http://") {
            (None, rest.to_string())
        } else if let Some(rest) = base.strip_prefix("https://") {
            let ca = std::env::var("VELSTRA_API_CA")
                .ok()
                .filter(|p| !p.is_empty())
                .ok_or_else(|| {
                    HostError::failed(format!(
                        "{base} is https and this agent has no root to verify it against. \
                         Set VELSTRA_API_CA to the API's certificate (quickstart writes it \
                         to /var/lib/velstra/tls/cert.pem) — the alternative would be to \
                         accept any certificate at all, which is not an alternative."
                    ))
                })?;
            (Some(tls_config(&ca)?), rest.to_string())
        } else {
            return Err(HostError::failed(format!(
                "{base} names no scheme this agent speaks (http:// or https://)"
            )));
        };
        Ok(Self {
            base,
            authority,
            tls,
            token: token.to_string(),
            who: who.to_string(),
            parent: String::new(),
        })
    }

    /// Read every object of a kind that this node has business with.
    async fn list<T: DeserializeOwned>(&self, kind: &str) -> Result<Listed<T>> {
        self.list_at(kind, &self.path(kind, false)).await
    }

    /// Read a cell-wide collection: no project in the path, no filter.
    async fn list_cell<T: DeserializeOwned>(&self, kind: &str) -> Result<Listed<T>> {
        self.list_at(kind, &format!("/api/v1/{kind}")).await
    }

    /// One object of the cell by its id. See [`Self::get_one`].
    async fn get_by_id<T: DeserializeOwned>(&self, kind: &str, id: &str) -> Result<Option<T>> {
        let name = ResourceName::of_the_cell(kind, id).map_err(HostError::failed)?;
        self.get_one(&name.to_string()).await
    }

    /// One object by name, or `None` if it is not there.
    ///
    /// A 404 is an answer, not a failure: an agent starting before its node is
    /// registered is a normal order of events in a level-triggered system.
    ///
    /// The **status**, and the API's own word for it: the text of an error
    /// quotes the path and the start of the body, and a proxy in front of the
    /// API has pages of its own.
    ///
    /// Most names come out of a spec. What is not one goes into no path, and that it is
    /// none does not say that something is gone.
    async fn get_one<T: DeserializeOwned>(&self, name: &str) -> Result<Option<T>> {
        ResourceName::parse(name).map_err(HostError::failed)?;
        let path = format!("/api/v1/{name}");
        let (status, body) = self.ask(&path).await?;
        if status == StatusCode::NOT_FOUND && says_not_found(&body) {
            return Ok(None);
        }
        let body = accepted(&path, status, body)?;
        let document: Value = serde_json::from_slice(&body)
            .map_err(|e| HostError::failed(format!("{name}: unreadable answer: {e}")))?;
        serde_json::from_value(velstra_cloud_wire::from_wire(document))
            .map(Some)
            .map_err(|e| HostError::failed(format!("{name}: {e}")))
    }

    /// A collection, to its last page. See [`crate::pages`].
    async fn list_at<T: DeserializeOwned>(&self, kind: &str, path: &str) -> Result<Listed<T>> {
        let join = if path.contains('?') { '&' } else { '?' };
        let first = format!("{path}{join}pageSize={}", crate::pages::PAGE_SIZE);
        let answered = crate::pages::walk(kind, |token| {
            let path = match token {
                // The API's tokens are URL-safe as they come.
                Some(token) => format!("{first}&pageToken={token}"),
                None => first.clone(),
            };
            async move { self.get(&path).await }
        })
        .await?;
        let mut listed = Listed::new(
            Vec::with_capacity(answered.items.len()),
            answered.unreadable,
        );
        for item in answered.items {
            let name = crate::pages::name_of(&item);
            let document = velstra_cloud_wire::from_wire(item);
            // Contract shape in, model shape out — the same conversion the
            // API does on the way out, run backwards. Sharing the code is
            // what stops the two ends of a contract drifting.
            match (T::deserialize(&document), name) {
                (Ok(object), _) => listed.items.push(object),
                // One object an older agent does not understand is not a reason
                // to stop reading the others, and it is not gone either.
                (Err(error), Some(name)) => {
                    tracing::error!(kind, name, %error, "left out an object this agent cannot read");
                    listed.unreadable.push(Unread::document(name, document));
                }
                (Err(error), None) => {
                    return Err(HostError::failed(format!("{kind}: {error}")));
                }
            }
        }
        Ok(listed)
    }

    /// `/api/v1/[parent/]kind?node=…`, plus `&watch=true` when asking to be
    /// woken rather than answered.
    fn path(&self, kind: &str, watch: bool) -> String {
        let parent = if self.parent.is_empty() {
            String::new()
        } else {
            format!("{}/", self.parent)
        };
        let watch = if watch { "&watch=true" } else { "" };
        format!("/api/v1/{parent}{kind}?{}{watch}", self.who)
    }

    /// A body the API answered `200` with, and an error for everything else.
    async fn get(&self, path: &str) -> Result<Vec<u8>> {
        let (status, body) = self.ask(path).await?;
        accepted(path, status, body)
    }

    /// One GET: what the API answered, whatever that was.
    async fn ask(&self, path: &str) -> Result<(StatusCode, Vec<u8>)> {
        let (mut sender, connection) = self.connect_within().await?;
        tokio::spawn(async move {
            let _ = connection.await;
        });
        let request = self.request(path)?;
        let response = tokio::time::timeout(READ_TIMEOUT, sender.send_request(request))
            .await
            .map_err(|_| HostError::failed(format!("{path}: the API did not answer in time")))?
            .map_err(|e| HostError::failed(format!("{path}: {e}")))?;
        let status = response.status();
        let body = tokio::time::timeout(READ_TIMEOUT, response.into_body().collect())
            .await
            .map_err(|_| {
                HostError::failed(format!(
                    "{path}: the API began an answer and stopped part way through"
                ))
            })?
            .map_err(|e| HostError::failed(format!("{path}: reading the answer: {e}")))?
            .to_bytes();
        Ok((status, body.to_vec()))
    }

    /// [`ApiCell::connect`], bounded. Every caller uses this one; the unbounded
    /// version is the thing that is being wrapped, not an alternative.
    async fn connect_within(
        &self,
    ) -> Result<(
        hyper::client::conn::http1::SendRequest<String>,
        hyper::client::conn::http1::Connection<IoStream, String>,
    )> {
        tokio::time::timeout(CONNECT_TIMEOUT, self.connect())
            .await
            .map_err(|_| {
                HostError::failed(format!(
                    "the API at {} did not accept a connection within {} s",
                    self.base,
                    CONNECT_TIMEOUT.as_secs()
                ))
            })?
    }

    async fn connect(
        &self,
    ) -> Result<(
        hyper::client::conn::http1::SendRequest<String>,
        hyper::client::conn::http1::Connection<IoStream, String>,
    )> {
        let stream = tokio::net::TcpStream::connect(&self.authority)
            .await
            .map_err(|e| HostError::failed(format!("connecting to {}: {e}", self.base)))?;
        let io: Box<dyn Stream> = match &self.tls {
            None => Box::new(stream),
            Some(config) => {
                let host = certificate_name(&self.authority).to_string();
                let name = tokio_rustls::rustls::pki_types::ServerName::try_from(host)
                    .map_err(|e| HostError::failed(format!("{}: {e}", self.base)))?;
                let connected = tokio_rustls::TlsConnector::from(config.clone())
                    .connect(name, stream)
                    .await
                    .map_err(|e| {
                        HostError::failed(format!(
                            "the API at {} did not verify against VELSTRA_API_CA: {e}",
                            self.base
                        ))
                    })?;
                Box::new(connected)
            }
        };
        hyper::client::conn::http1::handshake(TokioIo::new(io))
            .await
            .map_err(|e| HostError::failed(format!("speaking HTTP to {}: {e}", self.base)))
    }

    fn request(&self, path: &str) -> Result<Request<String>> {
        Request::builder()
            .method("GET")
            .uri(path)
            .header("host", &self.authority)
            .header("authorization", format!("Bearer {}", self.token))
            .header("accept", "application/json")
            .body(String::new())
            .map_err(|e| HostError::failed(format!("building a request for {path}: {e}")))
    }

    /// POST a body, optionally conditional on `If-Match`, and return the status
    /// and body. One connection per call, like [`Self::get`] — a report is rare
    /// enough per object that pooling would buy little and add a failure mode.
    async fn post(
        &self,
        path: &str,
        body: String,
        if_match: Option<u64>,
    ) -> Result<(StatusCode, Vec<u8>)> {
        let mut builder = Request::builder()
            .method("POST")
            .uri(path)
            .header("host", &self.authority)
            .header("authorization", format!("Bearer {}", self.token))
            .header("content-type", "application/json")
            .header("accept", "application/json");
        if let Some(revision) = if_match {
            builder = builder.header("if-match", format!("\"{revision}\""));
        }
        let request = builder
            .body(body)
            .map_err(|e| HostError::failed(format!("building a request for {path}: {e}")))?;

        let (mut sender, connection) = self.connect_within().await?;
        tokio::spawn(async move {
            let _ = connection.await;
        });
        let response = tokio::time::timeout(READ_TIMEOUT, sender.send_request(request))
            .await
            .map_err(|_| HostError::failed(format!("{path}: the API did not answer in time")))?
            .map_err(|e| HostError::failed(format!("{path}: {e}")))?;
        let status = response.status();
        let bytes = tokio::time::timeout(READ_TIMEOUT, response.into_body().collect())
            .await
            .map_err(|_| {
                HostError::failed(format!(
                    "{path}: the API began an answer and stopped part way through"
                ))
            })?
            .map_err(|e| HostError::failed(format!("{path}: reading the answer: {e}")))?
            .to_bytes();
        Ok((status, bytes.to_vec()))
    }

    /// Stay subscribed to one collection, waking `tx` whenever anything arrives.
    ///
    /// Reconnects for ever, with a pause: an API that is down is a reason to
    /// fall back on the resync timer, never a reason for the agent to stop.
    async fn follow(self: Arc<Self>, kind: &'static str, tx: tokio::sync::mpsc::Sender<()>) {
        let path = self.path(kind, true);
        loop {
            if tx.is_closed() {
                return;
            }
            match self.stream(&path, &tx).await {
                Ok(()) => tracing::debug!(kind, "the API's stream ended; subscribing again"),
                Err(e) => {
                    tracing::warn!(kind, error = %e, "could not follow; the resync carries it")
                }
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    }

    /// One subscription, until it ends.
    ///
    /// Bound response headers and the gap between frames. A half-open TCP
    /// connection can survive failover without delivering a reset; the API's
    /// keep-alives distinguish that from a healthy watch with no changes.
    ///
    /// Every subscription that the API accepts wakes the agent once, before
    /// any event. The watch only carries changes made after it was
    /// established, so a change made between the agent's list and this
    /// subscription, or while a previous one was down, is in neither. One full
    /// pass after the subscription is up reads it. The agent is
    /// level-triggered, so the extra pass costs a pass and nothing else.
    async fn stream(&self, path: &str, tx: &tokio::sync::mpsc::Sender<()>) -> Result<()> {
        let (mut sender, connection) = self.connect_within().await?;
        let _pump = ConnectionPump(tokio::spawn(async move {
            let _ = connection.await;
        }));
        let response = tokio::time::timeout(READ_TIMEOUT, sender.send_request(self.request(path)?))
            .await
            .map_err(|_| {
                HostError::failed(format!("{path}: the API did not start the watch in time"))
            })?
            .map_err(|e| HostError::failed(format!("{path}: {e}")))?;
        if response.status() != StatusCode::OK {
            return Err(HostError::failed(format!(
                "{path}: the API answered {}",
                response.status()
            )));
        }
        // The subscription is up: anything from before it is only visible to a
        // pass that reads. A full channel already holds a pass, so only a
        // closed one matters.
        if tx.try_send(()).is_err() && tx.is_closed() {
            return Ok(());
        }
        let mut body = response.into_body();
        while let Some(frame) = tokio::time::timeout(WATCH_IDLE_TIMEOUT, body.frame())
            .await
            .map_err(|_| {
                HostError::failed(format!("{path}: the API watch stopped sending keep-alives"))
            })?
        {
            let frame = frame.map_err(|e| HostError::failed(format!("{path}: {e}")))?;
            // The payload is deliberately not read. What a pass needs is that
            // *something* changed; what changed it will find by looking.
            if frame.data_ref().is_some() && tx.try_send(()).is_err() && tx.is_closed() {
                return Ok(());
            }
        }
        Ok(())
    }
}

#[async_trait]
impl CellReader for ApiCell {
    async fn port(&self, name: &str) -> Result<Option<Port>> {
        self.get_one(name).await
    }

    async fn migration(&self, name: &str) -> Result<Option<Migration>> {
        self.get_one(name).await
    }

    async fn attachment(&self, name: &str) -> Result<Option<Attachment>> {
        self.get_one(name).await
    }

    /// By the project, and without this node's name: that list has the attachments
    /// of a guest that is on its way here as well.
    async fn attachments_of(&self, instance: &str) -> Result<Vec<Attachment>> {
        let project = ResourceName::parse(instance)
            .ok()
            .and_then(|name| name.parent())
            .ok_or_else(|| HostError::failed(format!("{instance} is in no project")))?;
        let path = format!("/api/v1/{project}/attachments");
        crate::cell::of_guest(self.list_at("attachments", &path).await?, instance)
    }

    /// Streamed to disk a frame at a time: an image is a gigabyte, and this
    /// runs on a hypervisor whose memory belongs to the guests. The same
    /// connection and token as every other read, so the API's ownership rule
    /// is the one that decides whether this node may have the file.
    async fn download(&self, path: &str, dest: &std::path::Path) -> Result<()> {
        use http_body_util::BodyExt;
        use tokio::io::AsyncWriteExt;

        let (mut sender, connection) = self.connect_within().await?;
        tokio::spawn(async move {
            let _ = connection.await;
        });
        let mut request = self.request(path)?;
        request.headers_mut().insert(
            "accept",
            "application/octet-stream".parse().expect("a header value"),
        );
        let response = tokio::time::timeout(READ_TIMEOUT, sender.send_request(request))
            .await
            .map_err(|_| HostError::failed(format!("{path}: the API did not answer in time")))?
            .map_err(|e| HostError::failed(format!("{path}: {e}")))?;
        let status = response.status();
        let mut body = response.into_body();
        if status != StatusCode::OK {
            let said = tokio::time::timeout(READ_TIMEOUT, body.collect())
                .await
                .ok()
                .and_then(|r| r.ok())
                .map(|b| {
                    String::from_utf8_lossy(&b.to_bytes())
                        .chars()
                        .take(200)
                        .collect::<String>()
                })
                .unwrap_or_default();
            return Err(HostError::failed(format!(
                "{path}: the API answered {status}: {said}"
            )));
        }
        let mut file = tokio::fs::File::create(dest)
            .await
            .map_err(|e| HostError::failed(format!("{}: {e}", dest.display())))?;
        loop {
            // Each frame within the read timeout: a download that stalls is a
            // failure, not a wait — the rollout has a budget and this is
            // inside it.
            let frame = tokio::time::timeout(READ_TIMEOUT, body.frame())
                .await
                .map_err(|_| {
                    HostError::failed(format!("{path}: the download stalled part way through"))
                })?;
            match frame {
                None => break,
                Some(Ok(frame)) => {
                    if let Ok(data) = frame.into_data() {
                        file.write_all(&data).await.map_err(|e| {
                            HostError::failed(format!("writing {}: {e}", dest.display()))
                        })?;
                    }
                }
                Some(Err(e)) => {
                    return Err(HostError::failed(format!(
                        "{path}: reading the download: {e}"
                    )));
                }
            }
        }
        file.flush()
            .await
            .map_err(|e| HostError::failed(format!("writing {}: {e}", dest.display())))
    }

    async fn instances(&self) -> Result<Listed<Instance>> {
        self.list("instances").await
    }
    async fn attachments(&self) -> Result<Listed<Attachment>> {
        self.list("attachments").await
    }
    async fn ports(&self) -> Result<Listed<Port>> {
        self.list("ports").await
    }
    async fn migrations(&self) -> Result<Listed<Migration>> {
        self.list("migrations").await
    }

    async fn directory(&self) -> Result<Vec<crate::dns::Named>> {
        #[derive(serde::Deserialize)]
        struct Row {
            hostname: String,
            subnet: String,
            address: String,
        }
        let body = self.get("/api/v1/directory").await?;
        let answer: serde_json::Value = serde_json::from_slice(&body)
            .map_err(|e| crate::host::HostError::failed(format!("the directory: {e}")))?;
        // An answer in another shape is a failed read, and the caller keeps the
        // names it has. Read as "no rows", it would be a cell without names.
        let rows: Vec<Row> = serde_json::from_value(answer["items"].clone())
            .map_err(|e| crate::host::HostError::failed(format!("the directory: {e}")))?;
        rows.into_iter()
            .map(|r| {
                let address = r.address.parse().map_err(|e| {
                    crate::host::HostError::failed(format!(
                        "the directory: {} has the address {:?}: {e}",
                        r.hostname, r.address
                    ))
                })?;
                Ok(crate::dns::Named {
                    hostname: r.hostname,
                    subnet: r.subnet,
                    address,
                })
            })
            .collect()
    }
    async fn security_groups(&self) -> Result<Listed<SecurityGroup>> {
        self.list("security-groups").await
    }

    async fn load_balancers(
        &self,
    ) -> Result<Listed<velstra_cloud_model::loadbalancer::LoadBalancer>> {
        self.list("load-balancers").await
    }
    async fn subnets(&self) -> Result<Listed<Subnet>> {
        self.list("subnets").await
    }
    async fn networks(&self) -> Result<Listed<Network>> {
        self.list("networks").await
    }

    async fn console_sessions(
        &self,
    ) -> Result<Listed<velstra_cloud_model::resources::ConsoleSession>> {
        self.list("console-sessions").await
    }

    /// The one session, asked for by name.
    async fn console_session(
        &self,
        name: &str,
    ) -> Result<Option<velstra_cloud_model::resources::ConsoleSession>> {
        self.get_one(name).await
    }

    async fn images(&self) -> Result<Listed<Image>> {
        self.list("images").await
    }

    async fn device_class(
        &self,
        id: &str,
    ) -> Result<Option<velstra_cloud_model::resources::DeviceClass>> {
        self.get_by_id("device-classes", id).await
    }

    async fn captures(&self) -> Result<Listed<velstra_cloud_model::resources::Capture>> {
        // `list`, like the instances: the API narrows every agent's read to
        // what concerns it, so a capture assigned elsewhere never arrives here.
        self.list("captures").await
    }

    async fn backup_targets(&self) -> Result<Listed<velstra_cloud_model::resources::BackupTarget>> {
        self.list("backup-targets").await
    }

    async fn floating_ips(&self) -> Result<Listed<velstra_cloud_model::resources::FloatingIp>> {
        // Not narrowed by node, and it cannot be: an address is bound to a
        // port, and which node holds that port is a fact this list is being
        // read to find out. The API's per-agent filter already hands a node
        // only what concerns it.
        self.list("floatingips").await
    }

    async fn bgp_peers(&self) -> Result<Listed<velstra_cloud_model::resources::BgpPeer>> {
        self.list("bgp-peers").await
    }

    /// Cell-wide, so no project in the path and no `?node=` filter. The node list
    /// filtered to this node would defeat the point of reading it: the Ceph pass
    /// decides whether a step is this node's by computing it over *everybody's*
    /// reports.
    async fn nodes(&self) -> Result<Listed<velstra_cloud_model::resources::Node>> {
        self.list_cell("nodes").await
    }
    async fn node(&self, id: &str) -> Result<Option<velstra_cloud_model::resources::Node>> {
        self.get_by_id("nodes", id).await
    }
    async fn instance(
        &self,
        name: &str,
    ) -> Result<Option<velstra_cloud_model::resources::Instance>> {
        self.get_one(name).await
    }
    async fn ceph_clusters(&self) -> Result<Listed<velstra_cloud_model::ceph::CephCluster>> {
        self.list_cell("ceph-clusters").await
    }

    async fn wake(&self) -> tokio::sync::mpsc::Receiver<()> {
        let (tx, rx) = tokio::sync::mpsc::channel(16);
        let me = Arc::new(Self {
            base: self.base.clone(),
            authority: self.authority.clone(),
            token: self.token.clone(),
            who: self.who.clone(),
            parent: self.parent.clone(),
            tls: self.tls.clone(),
        });
        // Only the four that are assigned. The shared collections change rarely
        // and the resync is what notices; subscribing to them would put every
        // node back on every event about them.
        for kind in ["instances", "ports", "attachments", "migrations"] {
            tokio::spawn(me.clone().follow(kind, tx.clone()));
        }
        rx
    }

    fn describe(&self) -> String {
        format!(
            "{} with {}: it is handed the objects it holds or has been given, and the API serves \
             every agent from one watch per collection",
            self.base, self.who
        )
    }
}

/// The write half: a status report, over HTTP, as this node's own token.
///
/// The API authenticates the token as this node and runs the same ownership
/// judgement the store does, so this presents its own credential and lets the
/// server refuse anything that is not this node's. That is the whole difference
/// between `--api` mode and the direct-store default: here the writer identity
/// is *verified*, not trusted.
#[async_trait]
impl crate::sink::StatusSink for ApiCell {
    async fn write_status(
        &self,
        _kind: &str,
        object: &serde_json::Value,
        _writer: &velstra_cloud_model::access::Writer,
    ) -> crate::sink::SinkOutcome {
        use crate::sink::SinkOutcome;

        // The revision comes off the model object, where it is a number — the
        // same value a direct-store report would compare-and-swap against.
        let revision = object
            .get("meta")
            .and_then(|m| m.get("revision"))
            .and_then(serde_json::Value::as_u64);

        // Wire shape out, exactly as the API expects and as the read path
        // produces coming back — the same conversion, run the other way, so the
        // two ends of the contract cannot spell a field differently. The name is
        // one string on the wire (segments in the model), so it is read from the
        // wire form the request body carries. The writer is not sent: the API
        // derives it from the token, so a node cannot name itself as somebody
        // else.
        let wire = velstra_cloud_wire::to_wire(object.clone());
        let Some(name) = wire
            .get("meta")
            .and_then(|m| m.get("name"))
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
        else {
            return SinkOutcome::Failed("a report carried no resource name".into());
        };
        let body = match serde_json::to_string(&wire) {
            Ok(body) => body,
            Err(e) => return SinkOutcome::Failed(format!("{name}: could not serialise: {e}")),
        };
        let path = format!("/api/v1/{name}:reportStatus");

        match self.post(&path, body, revision).await {
            Ok((status, _)) if status.is_success() => SinkOutcome::Wrote,
            // The API answers a lost compare-and-swap with 409, the same signal
            // the store gives directly.
            Ok((status, _)) if status == StatusCode::CONFLICT => SinkOutcome::Conflict,
            // 403 is the ownership refusal — this node wrote something that is
            // not its own. Named so the pass reports it rather than swallowing it.
            Ok((status, body)) if status == StatusCode::FORBIDDEN => {
                SinkOutcome::Refused(message_of(&body).unwrap_or_else(|| status.to_string()))
            }
            Ok((status, body)) => SinkOutcome::Failed(format!(
                "the API answered {status}: {}",
                message_of(&body)
                    .unwrap_or_else(|| String::from_utf8_lossy(&body).chars().take(200).collect())
            )),
            Err(e) => SinkOutcome::Failed(e.to_string()),
        }
    }

    fn describe(&self) -> String {
        format!(
            "{} with {}: status reports go through the API as this node's own token",
            self.base, self.who
        )
    }
}

/// The body of a `200`, or what the API said instead.
fn accepted(path: &str, status: StatusCode, body: Vec<u8>) -> Result<Vec<u8>> {
    if status == StatusCode::OK {
        return Ok(body);
    }
    Err(HostError::failed(format!(
        "{path}: the API answered {status}: {}",
        String::from_utf8_lossy(&body)
            .chars()
            .take(200)
            .collect::<String>()
    )))
}

/// Whether this is the API saying there is no such object, rather than
/// something in front of it saying it knows no such page.
fn says_not_found(body: &[u8]) -> bool {
    serde_json::from_slice::<Value>(body).is_ok_and(|answer| answer["error"]["code"] == "NOT_FOUND")
}

/// The `error.message` an API error body carries, if it is one.
fn message_of(body: &[u8]) -> Option<String> {
    serde_json::from_slice::<serde_json::Value>(body)
        .ok()?
        .get("error")?
        .get("message")?
        .as_str()
        .map(str::to_string)
}

/// The same client, reading the storage half.
#[async_trait]
impl crate::cell::PoolReader for ApiCell {
    async fn images(&self) -> Result<Listed<Image>> {
        self.list("images").await
    }

    async fn wake(&self) -> tokio::sync::mpsc::Receiver<()> {
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        let me = Arc::new(Self {
            base: self.base.clone(),
            authority: self.authority.clone(),
            token: self.token.clone(),
            who: self.who.clone(),
            parent: self.parent.clone(),
            tls: self.tls.clone(),
        });
        for kind in ["volumes", "snapshots", "backups"] {
            let client = me.clone();
            let tx = tx.clone();
            tokio::spawn(async move {
                tokio::select! {
                    _ = tx.closed() => {},
                    _ = client.follow(kind, tx.clone()) => {},
                }
            });
        }
        rx
    }

    async fn volumes(&self) -> Result<Listed<velstra_cloud_model::resources::Volume>> {
        self.list("volumes").await
    }
    async fn volume(&self, name: &str) -> Result<Option<velstra_cloud_model::resources::Volume>> {
        self.get_one(name).await
    }
    async fn snapshots(&self) -> Result<Listed<velstra_cloud_model::resources::Snapshot>> {
        self.list("snapshots").await
    }
    async fn snapshot(
        &self,
        name: &str,
    ) -> Result<Option<velstra_cloud_model::resources::Snapshot>> {
        self.get_one(name).await
    }
    async fn backups(&self) -> Result<Listed<velstra_cloud_model::resources::Backup>> {
        self.list("backups").await
    }
    async fn backup(&self, name: &str) -> Result<Option<velstra_cloud_model::resources::Backup>> {
        self.get_one(name).await
    }
    async fn backup_targets(&self) -> Result<Listed<velstra_cloud_model::resources::BackupTarget>> {
        // Not filtered by pool, and it cannot be: a target belongs to the cell
        // and is named by backups from any pool. The API leaves out those this
        // pool has no part in.
        self.list("backup-targets").await
    }
    async fn pool(&self, id: &str) -> Result<Option<velstra_cloud_model::resources::Pool>> {
        self.get_by_id("pools", id).await
    }
    fn describe(&self) -> String {
        format!(
            "{} with {}: this pool is handed the volumes, snapshots and backups it holds or has \
             been given, and nothing else in the cell",
            self.base, self.who
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_api_is_verified_by_its_name_or_address() {
        for (authority, name) in [
            ("cell.example.net:8443", "cell.example.net"),
            ("cell.example.net", "cell.example.net"),
            ("10.0.0.11:8443", "10.0.0.11"),
            ("[fd00::11]:8443", "fd00::11"),
            ("[fd00::11]", "fd00::11"),
        ] {
            assert_eq!(certificate_name(authority), name, "{authority}");
        }
    }

    async fn read_request_headers(stream: &mut tokio::net::TcpStream) {
        use tokio::io::AsyncReadExt;
        let mut headers = Vec::new();
        while !headers.ends_with(b"\r\n\r\n") {
            let mut byte = [0];
            stream.read_exact(&mut byte).await.unwrap();
            headers.push(byte[0]);
            assert!(headers.len() < 8192);
        }
    }

    #[tokio::test]
    async fn a_stalled_watch_reconnects_without_an_agent_restart() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let cell = Arc::new(
            ApiCell::for_pool(
                &format!("http://{}", listener.local_addr().unwrap()),
                "test-token",
                "local",
            )
            .unwrap(),
        );
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let follower = tokio::spawn(cell.follow("volumes", tx));
        let (mut first, _) = listener.accept().await.unwrap();
        let mut request = [0; 2048];
        read_request_headers(&mut first).await;
        first.write_all(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n3\r\n:\n\n\r\n").await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .unwrap();
        // Leave the socket established but silent, as after a broken forwarding
        // path. No resource change, TCP reset or manual restart helps the client.
        let reconnected = tokio::time::timeout(Duration::from_secs(50), listener.accept()).await;
        follower.abort();
        assert!(
            reconnected.is_ok(),
            "an established but silent watch never reconnected"
        );
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), first.read(&mut request))
                .await
                .unwrap()
                .unwrap(),
            0,
            "timed-out connection pump was not closed"
        );
    }

    /// Every accepted (re)subscription asks for one full pass, before any event.
    ///
    /// The watch carries only changes made after it was established. A change
    /// made between the agent's list and its subscription, or while the watch
    /// was down, arrives on neither, and before this it waited for the resync
    /// timer. The API here answers each subscription with headers and nothing
    /// else, which is a quiet cell: the only thing that can wake the agent is
    /// the subscription itself. A refused subscription is not one, and must
    /// not wake it.
    #[tokio::test]
    async fn every_accepted_subscription_wakes_the_agent_once() {
        use tokio::io::AsyncWriteExt;
        const HEADERS_ONLY: &[u8] = b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n";
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let cell = Arc::new(
            ApiCell::for_pool(
                &format!("http://{}", listener.local_addr().unwrap()),
                "test-token",
                "local",
            )
            .unwrap(),
        );
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let follower = tokio::spawn(cell.follow("volumes", tx));

        // Refused: no subscription, so no pass on its account.
        let (mut refused, _) = listener.accept().await.unwrap();
        read_request_headers(&mut refused).await;
        refused
            .write_all(b"HTTP/1.1 503 Service Unavailable\r\ncontent-length: 0\r\n\r\n")
            .await
            .unwrap();
        assert!(
            tokio::time::timeout(Duration::from_secs(1), rx.recv())
                .await
                .is_err(),
            "a refused subscription woke the agent"
        );

        // Accepted: one wake, with no event behind it.
        let (mut first, _) = tokio::time::timeout(Duration::from_secs(10), listener.accept())
            .await
            .expect("the follower did not subscribe again after a refusal")
            .unwrap();
        read_request_headers(&mut first).await;
        first.write_all(HEADERS_ONLY).await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("an accepted subscription did not wake the agent")
            .unwrap();

        // The connection drops. The resubscription is a second chance to have
        // missed something, so it asks for a second pass.
        drop(first);
        let (mut second, _) = tokio::time::timeout(Duration::from_secs(10), listener.accept())
            .await
            .expect("the follower did not resubscribe after the connection dropped")
            .unwrap();
        read_request_headers(&mut second).await;
        second.write_all(HEADERS_ONLY).await.unwrap();
        let woken = tokio::time::timeout(Duration::from_secs(2), rx.recv()).await;
        follower.abort();
        woken
            .expect("a resubscription did not wake the agent")
            .unwrap();
    }

    #[tokio::test]
    async fn a_watch_with_no_response_headers_reconnects() {
        use tokio::io::AsyncReadExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let cell = Arc::new(
            ApiCell::for_pool(
                &format!("http://{}", listener.local_addr().unwrap()),
                "test-token",
                "local",
            )
            .unwrap(),
        );
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let follower = tokio::spawn(cell.follow("volumes", tx));
        let (mut first, _) = listener.accept().await.unwrap();
        let mut request = [0; 2048];
        read_request_headers(&mut first).await;
        let reconnected =
            tokio::time::timeout(READ_TIMEOUT + Duration::from_secs(5), listener.accept()).await;
        follower.abort();
        assert!(
            reconnected.is_ok(),
            "the watch waited indefinitely for headers"
        );
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), first.read(&mut request))
                .await
                .unwrap()
                .unwrap(),
            0,
            "timed-out connection pump was not closed"
        );
    }

    #[tokio::test]
    async fn keep_alives_preserve_an_idle_watch_and_cancellation_closes_it() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let cell = Arc::new(
            ApiCell::for_pool(
                &format!("http://{}", listener.local_addr().unwrap()),
                "test-token",
                "local",
            )
            .unwrap(),
        );
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let follower = tokio::spawn(cell.follow("volumes", tx));
        let (mut first, _) = listener.accept().await.unwrap();
        let mut request = [0; 2048];
        read_request_headers(&mut first).await;
        first.write_all(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n").await.unwrap();
        for _ in 0..4 {
            tokio::time::sleep(Duration::from_secs(12)).await;
            first.write_all(b"3\r\n:\n\n\r\n").await.unwrap();
        }
        assert!(
            tokio::time::timeout(Duration::from_secs(1), listener.accept())
                .await
                .is_err(),
            "a healthy quiet watch was unnecessarily reconnected"
        );
        follower.abort();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), first.read(&mut request))
                .await
                .unwrap()
                .unwrap(),
            0,
            "cancelled connection pump was not closed"
        );
    }

    /// A cell that opens a connection and then says nothing does not stop the
    /// agent.
    ///
    /// This is the failure this file's timeouts exist for, and the one they
    /// did not cover: the bound was on waiting for the response *headers*, so
    /// a connection that never completed, or an answer that began and stopped
    /// part way through, parked the pass with no deadline at all.
    ///
    /// Why that is worse than a slow read. The agent's loop is serial: the
    /// same pass reports the node's heartbeat and runs `self_fence_pass`. A
    /// parked pass is therefore a node that stops saying it is alive **and**
    /// never fences itself, while its guests keep running — measured on a live
    /// cell at fourteen hours, twenty-seven seconds of CPU, every thread
    /// waiting.
    ///
    /// The listener here accepts and then holds the socket open without
    /// writing a byte, which is exactly that shape.
    #[tokio::test]
    async fn a_silent_api_fails_the_read_rather_than_stopping_the_agent() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("the loopback has ports");
        let at = listener
            .local_addr()
            .expect("a bound listener has an address");
        // Accept, answer with headers promising a body, and then stop. This is
        // the shape the old bound missed: the response *arrives*, so the
        // deadline on waiting for it is satisfied, and the read of the body
        // that follows had none.
        let held = tokio::spawn(async move {
            let mut kept = Vec::new();
            while let Ok((mut stream, _)) = listener.accept().await {
                use tokio::io::AsyncWriteExt;
                let _ = stream
                    .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 4096\r\n\r\n")
                    .await;
                let _ = stream.flush().await;
                kept.push(stream);
            }
        });

        let cell = ApiCell::new(&format!("http://{at}"), "a-token", "node-a")
            .expect("a plain http endpoint needs no CA");

        // Well inside the test's patience and well outside the timeouts, so a
        // pass that came back at all came back because of them.
        let answered = tokio::time::timeout(
            READ_TIMEOUT + CONNECT_TIMEOUT + Duration::from_secs(10),
            cell.get("/api/v1/nodes"),
        )
        .await;
        held.abort();

        let answered = answered.expect("the agent parked on a silent API instead of failing");
        let why = answered
            .expect_err("a silent API is not an answer")
            .to_string();
        assert!(
            why.contains("did not answer in time") || why.contains("stopped part way through"),
            "the failure did not say what happened: {why}"
        );
    }
}
