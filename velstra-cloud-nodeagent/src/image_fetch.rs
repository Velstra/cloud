//! Bringing an image onto this machine.
//!
//! Only one the controller has verified, so what arrives is known before it is
//! asked for: how many bytes there are and what they hash to. The node and the
//! pool agents share this, the directory it goes to and the check at its end.
//!
//! It takes as long as somebody else's server takes. So it goes on beside the pass
//! that asked for it, see [`downloads`]: that pass has other guests and a heartbeat.

mod downloads;
mod landing;

use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use futures_util::StreamExt;
use tokio::io::AsyncReadExt;
use velstra_cloud_fetch::{Failed, Fetcher};
use velstra_cloud_model::resources::Image;

pub(crate) use self::landing::{Arrived, arriving_as, forget_unfinished};
use self::{downloads::Downloads, landing::Landing};
use crate::{
    file_calls::on_file,
    host::{HostError, Result},
    hostfs::{Layout, accept_image, publish_image, stored_as},
};

/// How long a target may say nothing while a file is copied from it, as a server
/// may while it is downloaded from.
const STALLED_AFTER: Duration = Duration::from_secs(30);

const COPIED_AT_ONCE: usize = 1 << 20;

/// What a whole image may take, and a second more for each of these bytes. A server
/// that sends a little now and then never stalls, and never ends either.
const AT_LEAST: Duration = Duration::from_secs(30 * 60);
const A_SECOND_FOR: u64 = 1 << 20;

/// How this machine fetches images, and those that are on their way.
///
/// A clone of it knows of the same downloads.
#[derive(Clone, Debug)]
pub struct Fetching {
    fetcher: Fetcher,
    /// What stays free on the disk the images are on, in bytes. The disks of the
    /// guests are often on it as well, and they grow.
    reserve: u64,
    downloads: Arc<Downloads>,
}

/// Two that fetch in the same way, whatever is on its way.
impl PartialEq for Fetching {
    fn eq(&self, other: &Self) -> bool {
        self.fetcher == other.fetcher && self.reserve == other.reserve
    }
}

impl Eq for Fetching {}

impl Default for Fetching {
    /// From public addresses only.
    fn default() -> Self {
        Self::new(Fetcher::new(Vec::new()), 5 << 30)
    }
}

impl Fetching {
    pub fn new(fetcher: Fetcher, reserve: u64) -> Self {
        Self {
            fetcher,
            reserve,
            downloads: Arc::default(),
        }
    }

    /// Returns once a download has ended, well or not, that this has not returned for.
    pub async fn has_ended_one(&self) {
        self.downloads.ended().await;
    }
}

/// Where the bytes of a verified image are, and how many of them there are.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ImageSource<'a> {
    pub url: &'a str,
    pub size_bytes: u64,
    /// The directories a `file://` URL may point into: the targets captures are
    /// written to.
    pub local_roots: &'a [PathBuf],
    pub fetching: &'a Fetching,
}

impl<'a> ImageSource<'a> {
    /// `None` until the controller has read what the record describes now.
    pub fn of(
        image: &'a Image,
        local_roots: &'a [PathBuf],
        fetching: &'a Fetching,
    ) -> Option<Self> {
        image.status.is_verified_for(&image.spec).then_some(Self {
            url: &image.spec.source_url,
            size_bytes: image.status.verified_size_bytes,
            local_roots,
            fetching,
        })
    }
}

/// What is said while an image waits for the controller.
pub fn not_verified(image: &Image) -> String {
    let name = &image.meta.name;
    match image.status.verified_digest.is_empty() {
        true => format!("{name} has not been verified yet, and is used once it is"),
        false => format!("{name} was changed after it was verified, and is used once it is again"),
    }
}

/// Have an image here, or on its way.
///
/// `Ok` once a verified copy is published: an image is content-addressed, so "already
/// here" is a complete answer. [`HostError::Waiting`] while it is fetched, which goes on
/// without whoever asked. Any other error is that of the last attempt, until the next.
pub async fn fetch_image(
    layout: &Layout,
    image: &str,
    digest: &str,
    source: ImageSource<'_>,
) -> Result<()> {
    // Refuse an image with no usable digest before spending a download on it:
    // publish would refuse it afterwards anyway, and saying so first costs the
    // operator a wait rather than a gigabyte.
    let name = stored_as(digest).ok_or_else(|| {
        HostError::failed(format!(
            "{image} carries no digest this node can read — `sha256:<64 hex>` or \
             `sha512:<128 hex>` — so there is nothing to verify what it downloads against"
        ))
    })?;
    if layout.image_dir.join(&name).exists() {
        return Ok(());
    }
    source.fetching.downloads.ask(Download {
        layout: layout.clone(),
        image: image.to_string(),
        digest: digest.to_string(),
        name,
        url: source.url.to_string(),
        size_bytes: source.size_bytes,
        within: time_for(source.size_bytes),
        local_roots: source.local_roots.to_vec(),
        fetcher: source.fetching.fetcher.clone(),
        reserve: source.fetching.reserve,
    })
}

fn time_for(size_bytes: u64) -> Duration {
    AT_LEAST + Duration::from_secs(size_bytes / A_SECOND_FOR)
}

/// What the texts of a download call the image. Another record of the same bytes may
/// ask for it as well, and each is answered with its own name.
const THE_IMAGE: &str = "the image";

/// One image to bring here, with all it takes to do that alone.
struct Download {
    layout: Layout,
    /// The record that asked first.
    image: String,
    digest: String,
    /// What the bytes are filed under.
    name: String,
    url: String,
    size_bytes: u64,
    /// For all of them to arrive.
    within: Duration,
    local_roots: Vec<PathBuf>,
    fetcher: Fetcher,
    reserve: u64,
}

impl Download {
    /// Fetch it into the incoming directory, then verify and publish it.
    ///
    /// **The digest is the integrity control, not the transport.** [`accept_image`]
    /// refuses anything that does not hash to it, so bytes that arrive over a plain
    /// connection still cannot make this node boot something other than what was
    /// registered.
    async fn run(&self) -> Result<()> {
        let incoming = &self.layout.incoming_dir;
        if incoming.join(&self.name).exists() {
            // Placed by hand, or by an earlier version that ended before it had
            // verified it.
            return publish_image(&self.layout, THE_IMAGE, &self.digest).await;
        }
        std::fs::create_dir_all(incoming)?;
        let mut landing =
            Landing::open(incoming, &self.name, self.size_bytes, self.reserve).await?;
        let all = tokio::time::timeout(self.within, self.fetch(&mut landing)).await;
        all.map_err(|_| {
            let minutes = self.within.as_secs() / 60;
            HostError::failed(format!(
                "{THE_IMAGE} did not arrive within the {minutes} minutes it has"
            ))
        })??;
        let arrived = landing.arrived().await?;
        accept_image(&self.layout, &arrived, THE_IMAGE, &self.digest).await
    }

    async fn fetch(&self, landing: &mut Landing) -> Result<()> {
        match self.url.strip_prefix("file://") {
            Some(path) => self.copy(Path::new(path), landing).await,
            None => self.download(landing).await,
        }
    }

    async fn download(&self, landing: &mut Landing) -> Result<()> {
        let failed = |failed: Failed| {
            tracing::warn!(
                image = self.image,
                url = self.url,
                why = failed.detail(),
                "an image was not fetched"
            );
            HostError::failed(failed.to_string())
        };
        let answer = self.fetcher.open(&self.url, self.size_bytes).await;
        let mut pieces = Box::pin(answer.map_err(failed)?);
        while let Some(piece) = pieces.next().await {
            landing.write(&piece.map_err(failed)?).await?;
        }
        Ok(())
    }

    /// Copy a `file://` image. Copied rather than linked: publishing renames, and
    /// that would move the operator's own file out from under them.
    ///
    /// One answer for whatever is wrong with the path.
    async fn copy(&self, path: &Path, landing: &mut Landing) -> Result<()> {
        let (roots, name) = (self.local_roots.clone(), self.name.clone());
        let file = on_file(path, move |path| Ok(below_a_root(path, &name, &roots)))
            .await?
            .ok_or_else(|| {
                HostError::failed(format!(
                    "{THE_IMAGE} names {}, and a file:// image is only read from a capture: a file \
                     below one of the cell's backup targets that is named after its digest",
                    path.display()
                ))
            })?;
        let failed = |e: String| {
            HostError::failed(format!("copying {THE_IMAGE} from {}: {e}", file.display()))
        };
        let mut from = tokio::time::timeout(STALLED_AFTER, tokio::fs::File::open(&file))
            .await
            .map_err(|_| failed("it does not answer".into()))?
            .map_err(|e| failed(e.to_string()))?;
        let mut buffer = vec![0u8; COPIED_AT_ONCE];
        loop {
            let read = tokio::time::timeout(STALLED_AFTER, from.read(&mut buffer))
                .await
                .map_err(|_| failed("it stopped answering".into()))?
                .map_err(|e| failed(e.to_string()))?;
            if read == 0 {
                return Ok(());
            }
            landing.write(&buffer[..read]).await?;
        }
    }
}

/// The file at `path`, when it really is below one of the roots and called
/// `name`, with links and `..` followed first.
///
/// A capture is named after its digest. A target has other files, and those are
/// not images.
fn below_a_root(path: &Path, name: &str, roots: &[PathBuf]) -> Option<PathBuf> {
    let file = std::fs::canonicalize(path).ok()?;
    if file.file_name()? != name {
        return None;
    }
    let is_below = |root: &PathBuf| {
        root.is_absolute()
            && std::fs::canonicalize(root)
                .is_ok_and(|root| root.parent().is_some() && file.starts_with(root))
    };
    (file.is_file() && roots.iter().any(is_below)).then_some(file)
}

#[cfg(test)]
mod tests;
