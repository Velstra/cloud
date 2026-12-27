//! Fetching what a record names, from the servers it may name.
//!
//! The URL of an image is written by whoever may make images, and is opened by the
//! controller, a node and a pool. Those reach networks its author does not. So one
//! rule holds for all three, and for every server on the way: it is at a public
//! address, or it is one the operator of the cell allows by name.
//!
//! An address that is public and belongs to the cell is not for images either, see
//! [`kept`].
//!
//! The address is judged that is connected to. A name is resolved once, here, and
//! the connection goes to that answer. The API asks [`Fetcher::may_name`] when the URL
//! is written, which says early what can be said without looking anything up.

mod kept;
mod servers;

use std::{
    fmt, io,
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::Duration,
};

use bytes::Bytes;
use futures::{Stream, StreamExt, future::BoxFuture, stream};
pub use kept::{Found, endpoint_of, endpoints_of};
use reqwest::{
    Client, Response, Url,
    dns::{Addrs, Name, Resolving},
    header::LOCATION,
    redirect::Policy,
};
pub use servers::{InternalServer, internal_servers};
use tokio::time::Instant;
use velstra_cloud_model::{
    internet::{carried_by, is_public},
    network::Cidr,
};

const MOST_REDIRECTS: usize = 5;
/// All that comes before the first byte of the file: names, connections, redirects and
/// the head of the answer. Each has a limit of its own, and they add up.
const BEGINS_WITHIN: Duration = Duration::from_secs(60);
const CONNECT_WITHIN: Duration = Duration::from_secs(15);
/// Between two pieces, and not for the whole: a large image on a slow line is not
/// a fault, and a server that has gone quiet is.
const STALLED_AFTER: Duration = Duration::from_secs(30);
const MEASURED_OVER: Duration = Duration::from_secs(60);
/// In that time. A server that sends less holds a place that others wait for.
const AT_LEAST: u64 = 60 * (256 << 10);

/// Why something was not fetched, in words for whoever wrote the URL.
///
/// Whether a name resolves here, whether something listens there and what it
/// answers are about the networks of this machine. All of that is one answer, and
/// what it was goes to [`Failed::detail`].
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Why {
    #[error("the source has to be an http or https URL that names a server")]
    NotAUrl,
    #[error(
        "the source could not be fetched. Its server has to be at a public address, or be one \
         that the operator of this cell allows, and it has to answer with the file"
    )]
    NotFetched,
    #[error("the source is larger than the {0} bytes it may have")]
    TooLarge(u64),
    #[error("the source sent less than 256 KiB a second for a minute")]
    TooSlow,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{why}")]
pub struct Failed {
    pub why: Why,
    detail: String,
}

impl Failed {
    fn new(why: Why, detail: impl Into<String>) -> Self {
        let detail = detail.into();
        Self { why, detail }
    }

    fn not_fetched(detail: impl Into<String>) -> Self {
        Self::new(Why::NotFetched, detail)
    }

    /// What really happened, for the log of this machine and nowhere else.
    pub fn detail(&self) -> &str {
        &self.detail
    }
}

type Resolve =
    Arc<dyn Fn(String, u16) -> BoxFuture<'static, io::Result<Vec<SocketAddr>>> + Send + Sync>;

/// The addresses that were judged, whatever is looked up. There is no other
/// resolver behind it that could be asked instead.
struct Judged(Vec<SocketAddr>);

impl reqwest::dns::Resolve for Judged {
    fn resolve(&self, _: Name) -> Resolving {
        let addresses: Addrs = Box::new(self.0.clone().into_iter());
        Box::pin(async { Ok(addresses) })
    }
}

/// Opens URLs that somebody else has written.
#[derive(Clone)]
pub struct Fetcher {
    internal: Arc<[InternalServer]>,
    /// Ranges that belong to the cell or to its operator.
    reserved: Arc<[Cidr]>,
    /// Who knows more addresses of the cell.
    looks: Vec<kept::Look>,
    is_own: fn(IpAddr) -> bool,
    resolve: Resolve,
    begins_within: Duration,
}

impl fmt::Debug for Fetcher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut shown = f.debug_struct("Fetcher");
        shown.field("internal", &self.internal);
        shown.field("reserved", &self.reserved);
        shown.finish_non_exhaustive()
    }
}

/// Two that may ask the same servers.
impl PartialEq for Fetcher {
    fn eq(&self, other: &Self) -> bool {
        self.internal == other.internal && self.reserved == other.reserved
    }
}

impl Eq for Fetcher {}

impl Fetcher {
    /// `internal` are the servers that need no public address.
    pub fn new(internal: Vec<InternalServer>) -> Self {
        Self::with_resolver(internal, |host, port| {
            Box::pin(async move {
                let found = tokio::net::lookup_host((host, port)).await?;
                Ok(found.collect())
            })
        })
    }

    fn with_resolver(
        internal: Vec<InternalServer>,
        resolve: impl Fn(String, u16) -> BoxFuture<'static, io::Result<Vec<SocketAddr>>>
        + Send
        + Sync
        + 'static,
    ) -> Self {
        Self {
            internal: internal.into(),
            reserved: Arc::default(),
            looks: Vec::new(),
            is_own: kept::is_of_this_machine,
            resolve: Arc::new(resolve),
            begins_within: BEGINS_WITHIN,
        }
    }

    /// Take nothing from these ranges, public or not.
    pub fn reserving(mut self, ranges: Vec<Cidr>) -> Self {
        self.reserved = ranges.into();
        self
    }

    /// Take nothing from an address that `look` finds something of the cell at. It is
    /// asked for each connection.
    pub fn keeping_off<L>(mut self, look: impl Fn(IpAddr) -> L + Send + Sync + 'static) -> Self
    where
        L: Future<Output = Found> + Send + 'static,
    {
        self.looks.push(Arc::new(move |ip| Box::pin(look(ip))));
        self
    }

    /// Take nothing from where these are, each `host:port`: what the machine that asks
    /// talks to itself. They are looked up now and for each connection. A name that does
    /// not resolve any more counts for where it was; while one never has, there is
    /// nothing from a public address, and the log says which one.
    pub async fn keeping_off_endpoints(self, endpoints: Vec<String>) -> Self {
        let endpoints = Arc::new(kept::Endpoints::new(endpoints, self.resolve.clone()));
        for (endpoint, are_at) in endpoints.look().await {
            if let Err(why) = are_at {
                tracing::warn!(%endpoint, %why, "does not resolve; until it does, nothing is read from a public address");
            }
        }
        self.keeping_off(move |ip| {
            let endpoints = endpoints.clone();
            async move { endpoints.at(ip).await }
        })
    }

    /// Whether a record may have this source, as far as the URL itself says. A name is
    /// not looked up: it may lead elsewhere by the time it is asked.
    pub fn may_name(&self, url: &str) -> Result<(), Failed> {
        let at = parsed(url)?;
        let (host, port) = server_of(&at)?;
        match host.parse() {
            Ok(ip) if !self.is_allowed(host, port) => self.judge(host, ip),
            _ => Ok(()),
        }
    }

    fn is_allowed(&self, host: &str, port: u16) -> bool {
        self.internal.iter().any(|server| server.is(host, port))
    }

    /// What holds for an address on every machine of the cell.
    fn judge(&self, host: &str, ip: IpAddr) -> Result<(), Failed> {
        let refused = |why: String| {
            Err(Failed::not_fetched(format!(
                "{host} is at {ip}, which is {why}, and the operator does not allow it"
            )))
        };
        if !is_public(ip) {
            return refused("not a public address".into());
        }
        match self
            .reserved
            .iter()
            .find(|r| all_of(ip).any(|ip| r.contains(ip)))
        {
            Some(range) => refused(format!("in the reserved range {}", range.range())),
            None => Ok(()),
        }
    }

    /// What holds beyond that for this machine now.
    async fn judge_here(&self, host: &str, ip: IpAddr) -> Result<(), Failed> {
        self.judge(host, ip)?;
        for ip in all_of(ip) {
            if (self.is_own)(ip) {
                let detail = format!("{host} is at {ip}, which is this machine");
                return Err(Failed::not_fetched(detail));
            }
            for look in &self.looks {
                let found = look(ip).await;
                let is = match found {
                    Ok(None) => continue,
                    Ok(Some(what)) => format!("which this cell needs for {what}"),
                    Err(why) => format!("and it cannot be told whether the cell needs it: {why}"),
                };
                let detail = format!("{host} is at {ip}, {is}");
                return Err(Failed::not_fetched(detail));
            }
        }
        Ok(())
    }

    /// The bytes behind `url`, and no more than `most` of them.
    ///
    /// More is an error, and not an end: what was read until then is not the file.
    pub async fn open(
        &self,
        url: &str,
        most: u64,
    ) -> Result<impl Stream<Item = Result<Bytes, Failed>> + Send + use<>, Failed> {
        let limit = self.begins_within;
        let begun = tokio::time::timeout(limit, async {
            let answer = self.answer(url).await?;
            if answer.content_length().is_some_and(|length| length > most) {
                let detail = format!("{} announces more than {most} bytes", answer.url());
                return Err(Failed::new(Why::TooLarge(most), detail));
            }
            let from = answer.url().clone();
            let mut pieces = Box::pin(answer.bytes_stream().fuse());
            let first = pieces.next().await;
            Ok((from, stream::iter(first).chain(pieces)))
        });
        let (from, pieces) = begun.await.unwrap_or_else(|_| {
            let detail = format!("nothing of {url} came within {limit:?}");
            Err(Failed::not_fetched(detail))
        })?;
        Ok(no_more_than(most, from, pieces))
    }

    async fn answer(&self, url: &str) -> Result<Response, Failed> {
        let mut at = parsed(url)?;
        for _ in 0..=MOST_REDIRECTS {
            let answer = self.ask(&at).await?;
            if answer.status().is_success() {
                return Ok(answer);
            }
            if !answer.status().is_redirection() {
                let detail = format!("{at} answers {}", answer.status());
                return Err(Failed::not_fetched(detail));
            }
            let to = answer.headers().get(LOCATION);
            let to = to
                .and_then(|to| to.to_str().ok())
                .ok_or_else(|| Failed::not_fetched(format!("{at} redirects to nowhere")))?;
            at = next(&at, to)?;
        }
        let detail = format!("{url} redirects more than {MOST_REDIRECTS} times");
        Err(Failed::not_fetched(detail))
    }

    async fn ask(&self, at: &Url) -> Result<Response, Failed> {
        let (host, port) = server_of(at)?;
        let addresses = self.addresses(host, port).await?;
        let client = Client::builder()
            .connect_timeout(CONNECT_WITHIN)
            .read_timeout(STALLED_AFTER)
            .redirect(Policy::none())
            // A proxy would resolve the name once more, and connect from elsewhere.
            .no_proxy()
            .dns_resolver(Arc::new(Judged(addresses)))
            .user_agent(concat!("velstra-cloud/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|e| Failed::not_fetched(format!("no client: {}", whole(&e))))?;
        let asked = client.get(at.clone()).send().await;
        asked.map_err(|e| Failed::not_fetched(whole(&e)))
    }

    /// Where `host` is, if it may be asked.
    async fn addresses(&self, host: &str, port: u16) -> Result<Vec<SocketAddr>, Failed> {
        // An address in a URL is not looked up.
        let found = match host.parse() {
            Ok(ip) => vec![SocketAddr::new(ip, port)],
            Err(_) => (self.resolve)(host.to_string(), port)
                .await
                .map_err(|e| Failed::not_fetched(format!("{host} does not resolve: {e}")))?,
        };
        if found.is_empty() {
            return Err(Failed::not_fetched(format!("{host} has no address")));
        }
        if self.is_allowed(host, port) {
            return Ok(found);
        }
        for address in &found {
            self.judge_here(host, address.ip()).await?;
        }
        Ok(found)
    }
}

/// An address, and the one it leads to if it carries another.
fn all_of(ip: IpAddr) -> impl Iterator<Item = IpAddr> {
    std::iter::once(ip).chain(carried_by(ip).map(IpAddr::V4))
}

fn parsed(url: &str) -> Result<Url, Failed> {
    Url::parse(url).map_err(|e| Failed::new(Why::NotAUrl, format!("{url}: {e}")))
}

/// The host a URL names, without the brackets of an IPv6 address, and the port.
fn server_of(at: &Url) -> Result<(&str, u16), Failed> {
    let not_a_url = || Failed::new(Why::NotAUrl, format!("{at} names no server"));
    if !matches!(at.scheme(), "http" | "https") {
        return Err(not_a_url());
    }
    let host = at.host_str().ok_or_else(not_a_url)?;
    let port = at.port_or_known_default().ok_or_else(not_a_url)?;
    Ok((host.trim_start_matches('[').trim_end_matches(']'), port))
}

/// Where a redirect leads. What was asked for with a certificate checked does not
/// go on without.
fn next(at: &Url, to: &str) -> Result<Url, Failed> {
    let next = at
        .join(to)
        .map_err(|e| Failed::not_fetched(format!("{at} redirects to {to:?}: {e}")))?;
    if at.scheme() == "https" && next.scheme() != "https" {
        let detail = format!("{at} redirects to {next}, which is not https");
        return Err(Failed::not_fetched(detail));
    }
    Ok(next)
}

fn no_more_than<S>(
    most: u64,
    from: Url,
    pieces: S,
) -> impl Stream<Item = Result<Bytes, Failed>> + Send + use<S>
where
    S: Stream<Item = reqwest::Result<Bytes>> + Send + Unpin,
{
    stream::try_unfold(
        (pieces, most, from, Pace::default()),
        move |(mut pieces, left, from, pace)| async move {
            let asked = Instant::now();
            let Some(piece) = pieces.next().await else {
                return Ok(None);
            };
            let piece = piece.map_err(|e| Failed::not_fetched(whole(&e)))?;
            let size = piece.len() as u64;
            let Some(pace) = pace.after(asked.elapsed(), size) else {
                let detail = format!("{from} sent less than {AT_LEAST} bytes in a minute");
                return Err(Failed::new(Why::TooSlow, detail));
            };
            match left.checked_sub(size) {
                Some(left) => Ok(Some((piece, (pieces, left, from, pace)))),
                None => {
                    let detail = format!("{from} goes on after {most} bytes");
                    Err(Failed::new(Why::TooLarge(most), detail))
                }
            }
        },
    )
}

/// What a source has sent since it was last measured, and how long it was waited
/// for. What the reader does between two pieces is not the source's time.
#[derive(Clone, Copy, Default)]
struct Pace {
    waited: Duration,
    bytes: u64,
}

impl Pace {
    /// With one piece more, or `None` if the source is too slow.
    fn after(self, waited: Duration, bytes: u64) -> Option<Self> {
        let sum = Self {
            waited: self.waited + waited,
            bytes: self.bytes.saturating_add(bytes),
        };
        if sum.waited < MEASURED_OVER {
            return Some(sum);
        }
        (sum.bytes >= AT_LEAST).then(Self::default)
    }
}

/// An error with what caused it, which reqwest leaves out.
fn whole(error: &dyn std::error::Error) -> String {
    let mut all = error.to_string();
    let mut cause = error.source();
    while let Some(error) = cause {
        all = format!("{all}: {error}");
        cause = error.source();
    }
    all
}

#[cfg(test)]
mod tests;
