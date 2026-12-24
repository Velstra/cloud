//! Bringing an image onto this machine.
//!
//! Only one the controller has verified, so what arrives is known before it is
//! asked for: how many bytes there are and what they hash to. The node and the
//! pool agents share this, the directory it goes to and the check at its end.

use std::path::{Path, PathBuf};

use futures_util::StreamExt;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use velstra_cloud_fetch::{Failed, Fetcher};
use velstra_cloud_model::resources::Image;

use crate::{
    file_calls::on_file,
    host::{HostError, Result},
    hostfs::{Layout, publish_image, stored_as},
};

/// How long a target may say nothing while a file is copied from it.
///
/// Each read by itself, as a download is: a large image on a slow line may take as
/// long as it needs, and a target that has stopped answering may not.
pub(crate) const STALLED_AFTER: std::time::Duration = std::time::Duration::from_secs(30);

const COPIED_AT_ONCE: usize = 1 << 20;

/// How much is written before the disk is looked at again. Others write there too.
const LOOKED_AT_EVERY: u64 = 64 << 20;

/// How this machine fetches images.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fetching {
    pub fetcher: Fetcher,
    /// What stays free on the disk the images are on, in bytes. The disks of the
    /// guests are often on it as well, and they grow.
    pub reserve: u64,
}

impl Default for Fetching {
    /// From public addresses only.
    fn default() -> Self {
        let fetcher = Fetcher::new(Vec::new());
        Self {
            fetcher,
            reserve: 5 << 30,
        }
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

/// Fetch an image from `source` into the incoming directory, then verify and
/// publish it.
///
/// **The digest is the integrity control, not the transport.** [`publish_image`]
/// refuses anything that does not hash to it, so bytes that arrive over a plain
/// connection still cannot make this node boot something other than what was
/// registered.
///
/// Nothing is fetched when a verified copy is already published — an image is
/// content-addressed, so "already here" is a complete answer.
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

    let incoming = layout.incoming_dir.join(&name);
    if incoming.exists() {
        // A copy is already here — from a previous attempt, or placed by hand.
        // Verification below is what decides whether it is usable.
        return publish_image(layout, image, digest).await;
    }
    std::fs::create_dir_all(&layout.incoming_dir)?;

    // Written under a private name and renamed into place, so a second agent
    // pass never reads a half-written file and calls it "already arrived".
    let partial = layout.incoming_dir.join(format!("{name}.partial"));
    let mut landing = Landing::open(partial, source.size_bytes, source.fetching.reserve).await?;
    match source.url.strip_prefix("file://") {
        Some(path) => copy_local(source, (image, &name), Path::new(path), &mut landing).await?,
        None => download(source, image, &mut landing).await?,
    }
    landing.arrive_as(&incoming).await?;
    publish_image(layout, image, digest).await
}

async fn download(source: ImageSource<'_>, image: &str, landing: &mut Landing) -> Result<()> {
    let failed = |failed: Failed| {
        tracing::warn!(
            image,
            url = source.url,
            why = failed.detail(),
            "an image was not fetched"
        );
        HostError::failed(format!("{image}: {failed}"))
    };
    let answer = source
        .fetching
        .fetcher
        .open(source.url, source.size_bytes)
        .await;
    let mut pieces = Box::pin(answer.map_err(failed)?);
    while let Some(piece) = pieces.next().await {
        landing.write(&piece.map_err(failed)?).await?;
    }
    Ok(())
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

/// Copy a `file://` image. Copied rather than linked: publishing renames, and
/// that would move the operator's own file out from under them.
///
/// One answer for whatever is wrong with the path.
async fn copy_local(
    source: ImageSource<'_>,
    (image, name): (&str, &str),
    path: &Path,
    landing: &mut Landing,
) -> Result<()> {
    let (roots, name) = (source.local_roots.to_vec(), name.to_string());
    let file = on_file(path, move |path| Ok(below_a_root(path, &name, &roots)))
        .await?
        .ok_or_else(|| {
            HostError::failed(format!(
                "{image} names {}, and a file:// image is only read from a capture: a file below \
                 one of the cell's backup targets that is named after its digest",
                path.display()
            ))
        })?;
    let failed =
        |e: String| HostError::failed(format!("copying {image} from {}: {e}", file.display()));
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

/// A file that is on its way here. It is gone again unless it arrives.
struct Landing {
    path: PathBuf,
    file: tokio::fs::File,
    /// How many bytes it may still have.
    left: u64,
    reserve: u64,
    unlooked: u64,
}

impl Landing {
    async fn open(path: PathBuf, size_bytes: u64, reserve: u64) -> Result<Self> {
        has_room(&path, size_bytes, reserve)?;
        // Also over what an agent has left that ended half way.
        let file = tokio::fs::File::create(&path)
            .await
            .map_err(|e| HostError::failed(format!("{}: {e}", path.display())))?;
        Ok(Self {
            path,
            file,
            left: size_bytes,
            reserve,
            unlooked: 0,
        })
    }

    async fn write(&mut self, piece: &[u8]) -> Result<()> {
        let size = piece.len() as u64;
        self.left = self.left.checked_sub(size).ok_or_else(|| {
            HostError::failed("the image is larger than it was when it was verified")
        })?;
        self.unlooked += size;
        if self.unlooked >= LOOKED_AT_EVERY {
            has_room(&self.path, self.left, self.reserve)?;
            self.unlooked = 0;
        }
        let written = self.file.write_all(piece).await;
        written.map_err(|e| HostError::failed(format!("writing {}: {e}", self.path.display())))
    }

    async fn arrive_as(mut self, place: &Path) -> Result<()> {
        let flushed = self.file.flush().await;
        flushed.map_err(|e| HostError::failed(format!("writing {}: {e}", self.path.display())))?;
        std::fs::rename(&self.path, place)?;
        Ok(())
    }
}

impl Drop for Landing {
    /// Also when the pass is dropped half way. Once it has arrived there is
    /// nothing under this name.
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Whether `more` bytes fit beside `path` and leave `reserve` free.
fn has_room(path: &Path, more: u64, reserve: u64) -> Result<()> {
    let dir = path.parent().unwrap_or(path);
    let disk = rustix::fs::statvfs(dir)
        .map_err(|e| HostError::failed(format!("{}: {e}", dir.display())))?;
    let free = disk.f_bavail.saturating_mul(disk.f_frsize);
    if free >= more.saturating_add(reserve) {
        return Ok(());
    }
    let gib = |bytes: u64| bytes.div_ceil(1 << 30);
    tracing::warn!(dir = %dir.display(), free, more, reserve, "no room for an image");
    Err(HostError::failed(format!(
        "there is no room for the image here: it needs {} GiB, and {} GiB stay free for the guests",
        gib(more),
        gib(reserve)
    )))
}

#[cfg(test)]
mod tests;
