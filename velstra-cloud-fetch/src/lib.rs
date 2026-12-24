//! Fetching what a record names, from the servers it may name.
//!
//! The URL of an image is written by whoever may make images, and is opened by the
//! controller, a node and a pool. Those reach networks its author does not. So one
//! rule holds for all three, and for every server on the way: it is at a public
//! address, or it is one the operator of the cell allows by name.
//!
//! The address is judged that is connected to. A name is resolved once, here, and
//! the connection goes to that answer.

mod servers;

use std::{fmt, io, net::SocketAddr, sync::Arc, time::Duration};

use bytes::Bytes;
use futures::{Stream, StreamExt, future::BoxFuture, stream};
use reqwest::{
    Client, Response, Url,
    dns::{Addrs, Name, Resolving},
    header::LOCATION,
    redirect::Policy,
};
pub use servers::{InternalServer, internal_servers};
use velstra_cloud_model::internet::is_public;

const MOST_REDIRECTS: usize = 5;
const CONNECT_WITHIN: Duration = Duration::from_secs(15);
/// Between two pieces, and not for the whole: a large image on a slow line is not
/// a fault, and a server that has gone quiet is.
const STALLED_AFTER: Duration = Duration::from_secs(30);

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
    resolve: Resolve,
}

impl fmt::Debug for Fetcher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut shown = f.debug_struct("Fetcher");
        shown.field("internal", &self.internal);
        shown.finish_non_exhaustive()
    }
}

/// Two that may ask the same servers.
impl PartialEq for Fetcher {
    fn eq(&self, other: &Self) -> bool {
        self.internal == other.internal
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
        let (internal, resolve) = (internal.into(), Arc::new(resolve));
        Self { internal, resolve }
    }

    /// The bytes behind `url`, and no more than `most` of them.
    ///
    /// More is an error, and not an end: what was read until then is not the file.
    pub async fn open(
        &self,
        url: &str,
        most: u64,
    ) -> Result<impl Stream<Item = Result<Bytes, Failed>> + Send + use<>, Failed> {
        let answer = self.answer(url).await?;
        if answer.content_length().is_some_and(|length| length > most) {
            let detail = format!("{} announces more than {most} bytes", answer.url());
            return Err(Failed::new(Why::TooLarge(most), detail));
        }
        Ok(no_more_than(most, answer))
    }

    async fn answer(&self, url: &str) -> Result<Response, Failed> {
        let mut at =
            Url::parse(url).map_err(|e| Failed::new(Why::NotAUrl, format!("{url}: {e}")))?;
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
        let not_a_url = || Failed::new(Why::NotAUrl, format!("{at} names no server"));
        if !matches!(at.scheme(), "http" | "https") {
            return Err(not_a_url());
        }
        let host = at.host_str().ok_or_else(not_a_url)?;
        let port = at.port_or_known_default().ok_or_else(not_a_url)?;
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
        // An address in a URL is not looked up, and an IPv6 one has brackets there.
        let bare = host.trim_start_matches('[').trim_end_matches(']');
        let found = match bare.parse() {
            Ok(ip) => vec![SocketAddr::new(ip, port)],
            Err(_) => (self.resolve)(host.to_string(), port)
                .await
                .map_err(|e| Failed::not_fetched(format!("{host} does not resolve: {e}")))?,
        };
        if found.is_empty() {
            return Err(Failed::not_fetched(format!("{host} has no address")));
        }
        if self.internal.iter().any(|s| s.is(bare, port)) {
            return Ok(found);
        }
        match found.iter().find(|address| !is_public(address.ip())) {
            None => Ok(found),
            Some(address) => Err(Failed::not_fetched(format!(
                "{host} is at {}, which is not a public address, and the operator does not allow \
                 it",
                address.ip()
            ))),
        }
    }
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

fn no_more_than(
    most: u64,
    answer: Response,
) -> impl Stream<Item = Result<Bytes, Failed>> + Send + use<> {
    let from = answer.url().clone();
    let pieces = Box::pin(answer.bytes_stream());
    stream::try_unfold(
        (pieces, most, from),
        move |(mut pieces, left, from)| async move {
            let Some(piece) = pieces.next().await else {
                return Ok(None);
            };
            let piece = piece.map_err(|e| Failed::not_fetched(whole(&e)))?;
            match left.checked_sub(piece.len() as u64) {
                Some(left) => Ok(Some((piece, (pieces, left, from)))),
                None => {
                    let detail = format!("{from} goes on after {most} bytes");
                    Err(Failed::new(Why::TooLarge(most), detail))
                }
            }
        },
    )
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
