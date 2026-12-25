//! Verify image bytes as soon as an image is published.

mod checks;

use std::{net::IpAddr, sync::Arc, time::Duration};

use futures::{Stream, StreamExt, TryStreamExt, future::BoxFuture};
use sha2::{Digest as _, Sha256, Sha512};
use velstra_cloud_fetch::{Failed, Fetcher, Found};
use velstra_cloud_model::{
    ConditionStatus,
    backup::{BackupTargetSpec, BackupTargetStatus},
    capture::{self, CaptureSpec, CaptureStatus},
    disk_image::{HEAD_BYTES, check_image},
    images::{Algorithm, Digest},
    meta::{Condition, set_condition},
    resources::{
        BackupTarget, Capture, Image, ImageFormat, ImageSpec, ImageStatus, Node, NodeSpec,
        NodeStatus, Resource,
    },
};
use velstra_cloud_store::{Store, TypedStore};

use self::checks::{Asked, Checks, Standing};
use crate::{Result, runner::Reconciler, status::StatusWriter};

pub const READY: &str = "Ready";

pub trait Verify: Send + Sync + 'static {
    fn verify(
        &self,
        url: &str,
        digest: &Digest,
        size_bytes: u64,
        format: ImageFormat,
    ) -> impl std::future::Future<Output = std::result::Result<u64, String>> + Send;
}

pub struct ImageController<V: Verify> {
    status: StatusWriter<ImageSpec, ImageStatus>,
    checks: Arc<Checks<V>>,
    captures: Captures,
    targets: Targets,
}

/// What there is to say about an image.
struct Verdict {
    status: ConditionStatus,
    reason: &'static str,
    message: String,
    /// How many there are, once they are verified.
    bytes: Option<u64>,
}

impl Verdict {
    fn new(status: ConditionStatus, reason: &'static str, message: impl Into<String>) -> Self {
        let message = message.into();
        Self {
            status,
            reason,
            message,
            bytes: None,
        }
    }

    fn verified(reason: &'static str, bytes: u64, message: String) -> Self {
        Self {
            bytes: Some(bytes),
            ..Self::new(ConditionStatus::True, reason, message)
        }
    }
}

impl<V: Verify> ImageController<V> {
    pub fn new(
        status: StatusWriter<ImageSpec, ImageStatus>,
        verifier: Arc<V>,
        captures: Captures,
        targets: Targets,
    ) -> Self {
        Self {
            status,
            checks: Checks::new(verifier),
            captures,
            targets,
        }
    }

    async fn verdict(&self, name: &str, image: &Image) -> Result<Verdict> {
        use ConditionStatus::{False, Unknown};
        if let Some(verdict) = self.without_reading(image).await? {
            self.checks.forget(name);
            return Ok(verdict);
        }
        let spec = &image.spec;
        let Some(digest) = Digest::parse(&spec.digest) else {
            self.checks.forget(name);
            let why = format!("{} is not a supported content digest", spec.digest);
            return Ok(Verdict::new(False, "InvalidDigest", why));
        };
        let against = digest.value();
        let asked = Asked {
            url: spec.source_url.clone(),
            digest,
            size_bytes: spec.size_bytes,
            format: spec.format,
        };
        let project = image.meta.name.parent();
        let project = project.map_or_else(String::new, |project| project.to_string());
        Ok(match self.checks.ask(name, &project, asked) {
            Standing::Waiting => {
                let turn = "its bytes are read and verified after those of other images";
                Verdict::new(Unknown, "Verifying", turn)
            }
            Standing::Running => {
                let now = "its bytes are being read and verified";
                Verdict::new(Unknown, "Verifying", now)
            }
            Standing::Ended(Ok(bytes)) => {
                let message = format!("verified {bytes} bytes against {against}");
                Verdict::verified("Verified", bytes, message)
            }
            Standing::Ended(Err(why)) => Verdict::new(False, "VerificationFailed", why),
        })
    }

    /// What there is to say when its bytes are not to be read by this process.
    async fn without_reading(&self, image: &Image) -> Result<Option<Verdict>> {
        let spec = &image.spec;
        if image.status.covers(spec) {
            // For one verified before the format was written down. The place its bytes
            // came from may be long gone, and a node holds its own copy against the
            // format before it uses it.
            let bytes = image.status.verified_size_bytes;
            let message = format!("verified {bytes} bytes against {}", spec.digest);
            return Ok(Some(Verdict::verified("Verified", bytes, message)));
        }
        if spec.source_url.is_empty() {
            let why = "the image has no source URL whose bytes can be checked";
            return Ok(Some(Verdict::new(ConditionStatus::False, "NoSource", why)));
        }
        if spec.source_url.starts_with("file://") {
            return self.captured(image).await.map(Some);
        }
        Ok(None)
    }

    /// Whether a `file://` image is what a capture wrote.
    ///
    /// Not read here: the file is on a target, which this process may not
    /// reach. The node that wrote it hashed it, and every node that fetches it
    /// does so again.
    async fn captured(&self, image: &Image) -> Result<Verdict> {
        let captures = self.captures.list().await?;
        let targets = self.targets.list().await?;
        Ok(match captured_size(image, &captures, &targets) {
            Some(bytes) => {
                let message = format!("{bytes} bytes that a capture wrote and hashed");
                Verdict::verified("Captured", bytes, message)
            }
            None => Verdict::new(
                ConditionStatus::False,
                "NotCaptured",
                "a file:// source is what a capture wrote, and there is no capture in this \
                 image's project that wrote this one: capture the guest again, or give an \
                 http(s) source",
            ),
        })
    }
}

impl<V: Verify> Reconciler for ImageController<V> {
    type Spec = ImageSpec;
    type Status = ImageStatus;

    fn name(&self) -> &'static str {
        "images"
    }

    /// What is being read may go on without the loop, and says here that it has ended.
    async fn woken(&self) -> String {
        self.checks.moved().await
    }

    fn stand_down(&self) {
        self.checks.forget_all();
    }

    async fn reconcile(
        &self,
        name: &str,
        object: Option<&Resource<ImageSpec, ImageStatus>>,
    ) -> Result<()> {
        let Some(image) = object else {
            self.checks.forget(name);
            return Ok(());
        };
        if is_settled(image) {
            self.checks.forget(name);
            return Ok(());
        }
        let verdict = self.verdict(name, image).await?;
        if verdict.status == ConditionStatus::Unknown && has_failed(image) {
            // Tried again, and still what it was found to be until that is over.
            return Ok(());
        }
        let mut next = image.clone();
        next.status.observed_generation = image.meta.generation;
        if let Some(bytes) = verdict.bytes {
            next.status.was_verified(&image.spec, bytes);
        }
        set_condition(
            &mut next.status.conditions,
            Condition::new(
                READY,
                verdict.status,
                verdict.reason,
                &verdict.message,
                image.meta.generation,
            ),
        );
        self.status.write(image, &next).await.map(|_| ())
    }
}

/// Whether this image, as it is now, was verified and says so.
fn is_settled(image: &Image) -> bool {
    image.status.observed_generation == image.meta.generation
        && image.status.covers(&image.spec)
        && image.status.verified_format.is_some()
        && image.status.conditions.iter().any(|c| c.kind == READY)
}

/// Whether this image, as it is now, was found not to be what it says.
fn has_failed(image: &Image) -> bool {
    image.status.conditions.iter().any(|c| {
        c.kind == READY
            && c.status == ConditionStatus::False
            && c.observed_generation == image.meta.generation
    })
}

type Captures = TypedStore<CaptureSpec, CaptureStatus>;
type Targets = TypedStore<BackupTargetSpec, BackupTargetStatus>;

/// How many bytes the capture wrote that `image` was made of, if there is one.
///
/// Everything has to agree: the guest, the digest, where a capture puts such
/// bytes, and the project. An image can say anything about itself.
fn captured_size(image: &Image, captures: &[Capture], targets: &[BackupTarget]) -> Option<u64> {
    let guest = image.spec.source_instance.as_deref()?;
    let project = image.meta.name.parent();
    let capture = captures.iter().find(|capture| {
        capture.status.digest.as_deref() == Some(image.spec.digest.as_str())
            && capture.spec.instance == guest
            // An image of the cell itself was put there by its operator.
            && (project.is_none() || capture.meta.name.parent() == project)
            && targets.iter().any(|target| {
                target.meta.name.to_string() == capture.spec.target
                    && capture::image_url(&target.spec.path, &image.spec.digest)
                        == image.spec.source_url
            })
    })?;
    let bytes = capture.status.size_bytes;
    let is_as_recorded = image.spec.format == ImageFormat::Raw
        && (image.spec.size_bytes == 0 || image.spec.size_bytes == bytes);
    is_as_recorded.then_some(bytes)
}

/// Finds the machines of the cell by their addresses, for a fetcher to keep off them.
pub fn nodes_at(
    store: Arc<dyn Store>,
    cell: &str,
) -> impl Fn(IpAddr) -> BoxFuture<'static, Found> + Send + Sync + 'static {
    let nodes: TypedStore<NodeSpec, NodeStatus> = TypedStore::new(store, cell, "nodes");
    let nodes = Arc::new(nodes);
    move |ip| {
        let nodes = nodes.clone();
        Box::pin(async move {
            let nodes = nodes.list_accounted().await.map_err(|e| e.to_string())?;
            let has_it = |node: &&Node| node.status.addresses().any(|at| at.to_canonical() == ip);
            if let Some(node) = nodes.objects.iter().find(has_it) {
                return Ok(Some(node.meta.name.to_string()));
            }
            match nodes.unreadable.is_empty() {
                true => Ok(None),
                false => Err(format!("{:?} cannot be read", nodes.unreadable)),
            }
        })
    }
}

const READ_WITHIN: Duration = Duration::from_secs(30 * 60);

/// Reads an image from where its record says it is.
#[derive(Clone)]
pub struct HttpVerifier {
    fetcher: Fetcher,
    /// For an image whose record does not say how large it is, and the most that
    /// one may say.
    largest: u64,
    /// For the whole of one image. Others of its project wait for it.
    within: Duration,
}

impl HttpVerifier {
    pub fn new(fetcher: Fetcher, largest: u64) -> Self {
        Self {
            fetcher,
            largest,
            within: READ_WITHIN,
        }
    }
}

impl Verify for HttpVerifier {
    async fn verify(
        &self,
        url: &str,
        digest: &Digest,
        size_bytes: u64,
        format: ImageFormat,
    ) -> std::result::Result<u64, String> {
        let log = |failed: Failed| {
            tracing::warn!(url, why = failed.detail(), "an image could not be read");
            failed
        };
        let most = match size_bytes {
            0 => self.largest,
            declared if declared > self.largest => {
                return Err(format!(
                    "the image declares {declared} bytes, and this cell takes images of up to {}",
                    self.largest
                ));
            }
            declared => declared,
        };
        let reading = async {
            let answer = self.fetcher.open(url, most).await;
            let answer = answer.map_err(log).map_err(|e| e.to_string())?;
            judge(answer.map_err(log), url, digest, size_bytes, format).await
        };
        let read = tokio::time::timeout(self.within, reading).await;
        read.unwrap_or_else(|_| {
            let minutes = self.within.as_secs() / 60;
            Err(format!(
                "reading the image took longer than {minutes} minutes"
            ))
        })
    }
}

/// Read an image once and hold it against everything its record says: its size,
/// its digest, its format, and that it is self-contained.
///
/// `what` is what the image is called in the answer.
async fn judge<B: AsRef<[u8]>, E: std::fmt::Display>(
    stream: impl Stream<Item = std::result::Result<B, E>>,
    what: &str,
    expected: &Digest,
    size_bytes: u64,
    format: ImageFormat,
) -> std::result::Result<u64, String> {
    let mut stream = std::pin::pin!(stream);
    let mut bytes = 0u64;
    let mut sha256 = Sha256::new();
    let mut sha512 = Sha512::new();
    let mut head = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| e.to_string())?;
        let chunk = chunk.as_ref();
        bytes = bytes.saturating_add(chunk.len() as u64);
        let missing = HEAD_BYTES - head.len();
        head.extend_from_slice(&chunk[..chunk.len().min(missing)]);
        match expected.algorithm {
            Algorithm::Sha256 => sha256.update(chunk),
            Algorithm::Sha512 => sha512.update(chunk),
        }
    }
    if size_bytes != 0 && bytes != size_bytes {
        return Err(format!(
            "{what} is not the {size_bytes} bytes that the image declares"
        ));
    }
    let actual = match expected.algorithm {
        Algorithm::Sha256 => lower_hex(&sha256.finalize()),
        Algorithm::Sha512 => lower_hex(&sha512.finalize()),
    };
    if actual != expected.hex {
        // The answer is about the record, and names the digest that is in it.
        return Err(format!("{what} does not match {}", expected.value()));
    }
    // After the digest, so this is about the image that was meant.
    check_image(&head, bytes, format)?;
    Ok(bytes)
}

/// A digest as lowercase hex, the form an image's declared checksum takes.
fn lower_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use velstra_cloud_model::{
        meta::{Meta, Placement, ResourceName},
        resources::ImageState,
    };
    use velstra_cloud_store::{MemoryStore, Store};

    use super::*;

    /// The smallest qcow2 that holds an empty disk of 1 MiB, and optionally
    /// says that some of it is in another file.
    fn qcow2(needs_another_file: bool) -> Vec<u8> {
        let mut head = vec![0u8; 512];
        head[..4].copy_from_slice(b"QFI\xfb");
        head[4..8].copy_from_slice(&3u32.to_be_bytes());
        if needs_another_file {
            head[8..16].copy_from_slice(&256u64.to_be_bytes());
            head[16..20].copy_from_slice(&4u32.to_be_bytes());
            head[256..260].copy_from_slice(b"base");
        }
        head[20..24].copy_from_slice(&9u32.to_be_bytes());
        head[24..32].copy_from_slice(&(1u64 << 20).to_be_bytes());
        head[100..104].copy_from_slice(&104u32.to_be_bytes());
        head
    }

    /// `bytes` in pieces, as they come off a network, under their own digest.
    async fn judged(
        bytes: &[u8],
        size_bytes: u64,
        format: ImageFormat,
    ) -> std::result::Result<u64, String> {
        let digest = Digest::parse(&format!("sha256:{}", lower_hex(&Sha256::digest(bytes))));
        let pieces = bytes.chunks(7).map(Ok::<_, String>);
        judge(
            futures::stream::iter(pieces),
            "the image",
            &digest.unwrap(),
            size_bytes,
            format,
        )
        .await
    }

    #[tokio::test]
    async fn the_bytes_are_held_against_the_whole_record() {
        let image = qcow2(false);
        assert_eq!(judged(&image, 0, ImageFormat::Qcow2).await, Ok(512));
        assert_eq!(judged(&image, 512, ImageFormat::Qcow2).await, Ok(512));
        assert_eq!(judged(b"a disk", 0, ImageFormat::Raw).await, Ok(6));

        for (bytes, size, format, why) in [
            (&image[..], 511, ImageFormat::Qcow2, "not the 511 bytes"),
            (&image[..], 0, ImageFormat::Raw, "recorded as raw"),
            (b"a disk", 0, ImageFormat::Qcow2, "recorded as qcow2"),
            (&qcow2(true)[..], 0, ImageFormat::Qcow2, "self-contained"),
        ] {
            let said = judged(bytes, size, format).await.unwrap_err();
            assert!(said.contains(why), "{said}");
        }

        let other = Digest::parse(&format!("sha256:{}", "a".repeat(64))).unwrap();
        let bytes = futures::stream::iter([Ok::<_, String>(image.clone())]);
        let said = judge(bytes, "the image", &other, 0, ImageFormat::Qcow2)
            .await
            .unwrap_err();
        assert!(said.contains("does not match"), "{said}");

        // By its first byte too many or too few, and without saying how many.
        assert!(
            !judged(&image, 511, ImageFormat::Qcow2)
                .await
                .unwrap_err()
                .contains("512")
        );

        let broken = futures::stream::iter([Err::<Vec<u8>, _>("reset")]);
        let said = judge(broken, "the image", &other, 0, ImageFormat::Qcow2)
            .await
            .unwrap_err();
        assert!(said.contains("reset"), "{said}");
    }

    /// One that no server is allowed for.
    fn verifier() -> HttpVerifier {
        HttpVerifier::new(Fetcher::new(vec![]), 1 << 30)
    }

    #[tokio::test]
    async fn an_image_is_read_from_allowed_servers_and_up_to_its_limit() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let at = server.local_addr().unwrap();
        let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = asked.clone();
        tokio::spawn(async move {
            loop {
                let (mut client, _) = server.accept().await.unwrap();
                count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let _ = client.read(&mut [0u8; 1024]).await;
                let answer = b"HTTP/1.1 200 OK\r\nconnection: close\r\n\r\na disk";
                let _ = client.write_all(answer).await;
            }
        });
        let url = format!("http://{at}/image");
        let digest = Digest::parse(&format!("sha256:{}", lower_hex(&Sha256::digest(b"a disk"))));
        let digest = digest.unwrap();
        let read = async |verifier: HttpVerifier, declared| {
            let raw = ImageFormat::Raw;
            verifier.verify(&url, &digest, declared, raw).await
        };
        let said = read(verifier(), 0).await.unwrap_err();
        assert!(said.contains("public address"), "{said}");
        assert_eq!(asked.load(std::sync::atomic::Ordering::SeqCst), 0);

        let allowed = |largest| {
            let server = at.to_string().parse().unwrap();
            HttpVerifier::new(Fetcher::new(vec![server]), largest)
        };
        assert_eq!(read(allowed(6), 0).await, Ok(6));
        assert_eq!(read(allowed(6), 6).await, Ok(6));
        assert!(
            read(allowed(6), 5)
                .await
                .unwrap_err()
                .contains("the 5 bytes")
        );
        assert!(
            read(allowed(5), 0)
                .await
                .unwrap_err()
                .contains("the 5 bytes")
        );
        assert!(read(allowed(5), 6).await.unwrap_err().contains("up to 5"));
    }

    /// At a public address or not, and also when a record of one cannot be read.
    #[tokio::test]
    async fn a_node_of_the_cell_is_found_by_its_address() {
        use velstra_cloud_model::{Writer, meta::Placement};
        use velstra_cloud_store::{Expect, MemoryStore, key_for};

        let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let nodes: TypedStore<NodeSpec, NodeStatus> =
            TypedStore::new(store.clone(), "cell-1", "nodes");
        let meta = velstra_cloud_model::Meta::new(
            "nodes/hv-1".parse().unwrap(),
            Placement::new("eu", "cell-1"),
        );
        let mut node = Node::new(meta, NodeSpec::default(), NodeStatus::default());
        node.status.reached_at = vec!["hv-1.example".into(), "8.8.4.4".into()];
        let writer = Writer::controller("test");
        nodes.create(&node, &writer).await.unwrap();

        let look = nodes_at(store.clone(), "cell-1");
        let (its, other) = (IpAddr::from([8, 8, 4, 4]), IpAddr::from([9, 9, 9, 9]));
        assert_eq!(look(its).await, Ok(Some("nodes/hv-1".into())));
        assert_eq!(look(other).await, Ok(None));

        let key = key_for("cell-1", "nodes", "nodes/hv-2");
        store
            .put(&key, b"{}".to_vec(), Expect::Absent)
            .await
            .unwrap();
        assert!(look(other).await.is_err());
        assert_eq!(look(its).await, Ok(Some("nodes/hv-1".into())));
    }

    /// Only a few images are read at once, so a server that never comes to an end
    /// is left some time. Each piece it sends is in time by itself.
    #[tokio::test]
    async fn a_server_that_goes_on_for_ever_does_not_hold_up_the_others() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let at = server.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut client, _) = server.accept().await.unwrap();
            let _ = client.read(&mut [0u8; 1024]).await;
            let _ = client.write_all(b"HTTP/1.1 200 OK\r\n\r\n").await;
            while client.write_all(b"a").await.is_ok() {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        });
        let fetcher = Fetcher::new(vec![at.to_string().parse().unwrap()]);
        let mut verifier = HttpVerifier::new(fetcher, 1 << 30);
        verifier.within = std::time::Duration::from_millis(300);
        let digest = Digest::parse(&format!("sha256:{}", "a".repeat(64))).unwrap();
        let url = format!("http://{at}/image");
        let reading = verifier.verify(&url, &digest, 0, ImageFormat::Raw);
        let read = tokio::time::timeout(std::time::Duration::from_secs(20), reading).await;
        let said = read.expect("it is left").unwrap_err();
        assert!(said.contains("took longer"), "{said}");
    }

    struct Answer(std::result::Result<u64, String>);

    impl Verify for Answer {
        fn verify(
            &self,
            _url: &str,
            _digest: &Digest,
            _size_bytes: u64,
            _format: ImageFormat,
        ) -> impl std::future::Future<Output = std::result::Result<u64, String>> + Send {
            std::future::ready(self.0.clone())
        }
    }

    type Images = TypedStore<ImageSpec, ImageStatus>;

    fn image() -> Resource<ImageSpec, ImageStatus> {
        Resource::new(
            Meta::new(
                ResourceName::parse(&format!("images/sha256-{}", "a".repeat(64))).unwrap(),
                Placement::new("eu", "cell-1"),
            ),
            ImageSpec {
                family: "debian-13".into(),
                digest: format!("sha256:{}", "a".repeat(64)),
                format: ImageFormat::Qcow2,
                size_bytes: 12,
                source_url: "https://example.invalid/debian.qcow2".into(),
                state: ImageState::Active,
                ..ImageSpec::default()
            },
            ImageStatus::default(),
        )
    }

    /// What is stored once it has been looked at, by a verifier that answers `answer`.
    async fn pass(
        store: &Arc<dyn Store>,
        answer: std::result::Result<u64, String>,
    ) -> Resource<ImageSpec, ImageStatus> {
        pass_with(store, Answer(answer)).await
    }

    async fn pass_with(
        store: &Arc<dyn Store>,
        verifier: impl Verify,
    ) -> Resource<ImageSpec, ImageStatus> {
        let images: Images = TypedStore::new(store.clone(), "cell-1", "images");
        let controller = controller(store, verifier);
        loop {
            let stored = images.list().await.unwrap().remove(0);
            controller.reconcile("image", Some(&stored)).await.unwrap();
            let now = images.list().await.unwrap().remove(0);
            let ready = now.status.conditions.iter().find(|c| c.kind == READY);
            if ready.is_some_and(|c| c.status != ConditionStatus::Unknown) && now == stored {
                return now;
            }
            if now == stored {
                let woken = controller.woken();
                let in_time = tokio::time::timeout(Duration::from_secs(20), woken).await;
                in_time.expect("it ends");
            }
        }
    }

    fn controller<V: Verify>(store: &Arc<dyn Store>, verifier: V) -> ImageController<V> {
        ImageController::new(
            StatusWriter::new(store.clone(), "cell-1", "images", "image-verifier"),
            Arc::new(verifier),
            TypedStore::new(store.clone(), "cell-1", "captures"),
            TypedStore::new(store.clone(), "cell-1", "backup-targets"),
        )
    }

    async fn stored(image: &Resource<ImageSpec, ImageStatus>) -> Arc<dyn Store> {
        let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
        Images::new(store.clone(), "cell-1", "images")
            .create(image, &velstra_cloud_model::Writer::controller("test"))
            .await
            .unwrap();
        store
    }

    async fn checked(answer: std::result::Result<u64, String>) -> Resource<ImageSpec, ImageStatus> {
        pass(&stored(&image()).await, answer).await
    }

    fn is_ready(image: &Resource<ImageSpec, ImageStatus>) -> bool {
        let mut conditions = image.status.conditions.iter();
        conditions.any(|c| c.kind == READY && c.status == ConditionStatus::True)
    }

    /// The nodes hold their copy against the format too, so an image that is
    /// ready under another one would fail on every one of them.
    #[tokio::test]
    async fn an_image_whose_format_is_corrected_is_verified_again() {
        let store = stored(&image()).await;
        assert!(is_ready(&pass(&store, Ok(12)).await));
        // Nothing changed, so nothing is read again.
        let image = pass(&store, Err("it was read again".into())).await;
        assert!(is_ready(&image));

        let images: Images = TypedStore::new(store.clone(), "cell-1", "images");
        let mut other = image.clone();
        other.spec.format = ImageFormat::Raw;
        other.meta.generation += 1;
        images
            .update(&other, &velstra_cloud_model::Writer::controller("test"))
            .await
            .unwrap();
        let image = pass(&store, Err("it is a qcow2".into())).await;
        assert!(!is_ready(&image), "{:?}", image.status);
    }

    /// Verified by a release that did not write the format down, and maybe from
    /// a mirror that has moved on since.
    #[tokio::test]
    async fn an_image_verified_before_stays_ready_and_gets_its_format() {
        let mut old = image();
        old.status.verified_digest = old.spec.digest.clone();
        old.status.verified_source_url = old.spec.source_url.clone();
        old.status.verified_size_bytes = 12;
        let image = pass(&stored(&old).await, Err("it was read again".into())).await;
        assert!(is_ready(&image));
        assert_eq!(image.status.verified_format, Some(ImageFormat::Qcow2));
    }

    /// A finished capture on a target, and the image the platform makes of it.
    async fn a_captured_image() -> Arc<dyn Store> {
        let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let who = velstra_cloud_model::Writer::controller("test");
        let named = |name: &str| {
            Meta::new(
                ResourceName::parse(name).unwrap(),
                Placement::new("eu", "cell-1"),
            )
        };
        let targets: Targets = TypedStore::new(store.clone(), "cell-1", "backup-targets");
        let target = BackupTargetSpec {
            kind: velstra_cloud_model::backup::TargetKind::Directory,
            path: "/srv/images".into(),
            accepting: true,
            agent: String::new(),
            verify_every_hours: 0,
        };
        let target = Resource::new(
            named("backup-targets/shared"),
            target,
            BackupTargetStatus::default(),
        );
        targets.create(&target, &who).await.unwrap();

        let capture = Resource::new(
            named("projects/p1/captures/golden"),
            CaptureSpec {
                instance: "projects/p1/instances/golden".into(),
                target: "backup-targets/shared".into(),
                node: "node-a".into(),
                label: "golden".into(),
            },
            CaptureStatus {
                digest: Some(format!("sha256:{}", "c".repeat(64))),
                size_bytes: 1 << 20,
                ..CaptureStatus::default()
            },
        );
        let captures: Captures = TypedStore::new(store.clone(), "cell-1", "captures");
        captures.create(&capture, &who).await.unwrap();
        let images: Images = TypedStore::new(store.clone(), "cell-1", "images");
        crate::capture::CaptureController::new(images, targets)
            .reconcile("golden", Some(&capture))
            .await
            .unwrap();
        store
    }

    /// Its bytes are on a target, where this process may not be able to read,
    /// and the node that wrote them has already said what they are.
    #[tokio::test]
    async fn an_image_made_by_a_capture_becomes_ready() {
        let store = a_captured_image().await;
        let image = pass_with(&store, verifier()).await;
        assert!(is_ready(&image), "{:?}", image.status);
        assert_eq!(image.status.verified_digest, image.spec.digest);
        assert_eq!(image.status.verified_source_url, image.spec.source_url);
        assert_eq!(image.status.verified_size_bytes, 1 << 20);
        // However often it is looked at.
        assert_eq!(image.status.conditions[0].reason, "Captured");

        // And stays so when the capture is tidied away.
        let captures: Captures = TypedStore::new(store.clone(), "cell-1", "captures");
        let who = velstra_cloud_model::Writer::controller("test");
        let golden = "projects/p1/captures/golden";
        let revision = captures.get(golden).await.unwrap().unwrap().meta.revision;
        captures.delete(golden, revision, &who).await.unwrap();
        assert!(is_ready(&pass_with(&store, verifier()).await));
    }

    /// Only that image, though: a file is not vouched for by an image saying
    /// it was captured.
    #[tokio::test]
    async fn a_file_that_no_capture_wrote_is_not_ready() {
        type Change = fn(&mut Resource<ImageSpec, ImageStatus>);
        let changes: [Change; 8] = [
            |i| i.spec.source_url = String::new(),
            |i| i.spec.digest = format!("sha256:{}", "d".repeat(64)),
            |i| i.spec.source_url = "file:///srv/images/something-else".into(),
            |i| i.spec.source_url = format!("file:///srv/other/sha256-{}", "c".repeat(64)),
            |i| i.spec.source_instance = None,
            |i| i.spec.source_instance = Some("projects/p1/instances/other".into()),
            |i| i.spec.format = ImageFormat::Qcow2,
            |i| i.spec.size_bytes = 5,
        ];
        for (n, change) in changes.into_iter().enumerate() {
            let store = a_captured_image().await;
            let images: Images = TypedStore::new(store.clone(), "cell-1", "images");
            let mut image = images.list().await.unwrap().remove(0);
            change(&mut image);
            image.meta.generation += 1;
            let who = velstra_cloud_model::Writer::controller("test");
            images.update(&image, &who).await.unwrap();
            let image = pass_with(&store, verifier()).await;
            assert!(!is_ready(&image), "change {n}: {:?}", image.spec);
        }

        // Another project's capture says nothing about an image of this one.
        let store = a_captured_image().await;
        let images: Images = TypedStore::new(store.clone(), "cell-1", "images");
        let mut image = images.list().await.unwrap().remove(0);
        image.meta.name = ResourceName::parse("projects/p2/images/copy").unwrap();
        let captures: Captures = TypedStore::new(store.clone(), "cell-1", "captures");
        let targets: Targets = TypedStore::new(store.clone(), "cell-1", "backup-targets");
        let captures = captures.list().await.unwrap();
        let targets = targets.list().await.unwrap();
        assert_eq!(captured_size(&image, &captures, &targets), None);
    }

    #[tokio::test]
    async fn an_image_is_ready_only_after_its_bytes_match() {
        let image = checked(Ok(12)).await;
        let ready = image
            .status
            .conditions
            .iter()
            .find(|condition| condition.kind == READY)
            .unwrap();
        assert_eq!(ready.status, ConditionStatus::True);
        assert_eq!(ready.reason, "Verified");
    }

    /// Answers for a URL with `slow` in it once it is let.
    struct SomeSlow(Arc<tokio::sync::Semaphore>);

    impl Verify for SomeSlow {
        async fn verify(
            &self,
            url: &str,
            _: &Digest,
            size_bytes: u64,
            _: ImageFormat,
        ) -> std::result::Result<u64, String> {
            // Held for as long as it reads.
            let _reading = self.0.clone();
            if url.contains("slow") {
                self.0.acquire().await.unwrap().forget();
            }
            Ok(size_bytes)
        }
    }

    fn named(name: &str, url: &str) -> Image {
        let mut image = image();
        image.meta.name = ResourceName::parse(name).unwrap();
        image.spec.source_url = format!("https://example.invalid/{url}");
        image
    }

    /// Until this image says so.
    async fn says(images: &Images, name: &str, status: ConditionStatus, message: &str) {
        let said = async {
            loop {
                let image = images.get(name).await.unwrap().unwrap();
                let mut ready = image.status.conditions.iter();
                if ready
                    .any(|c| c.kind == READY && c.status == status && c.message.contains(message))
                {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        let in_time = tokio::time::timeout(Duration::from_secs(20), said).await;
        in_time.unwrap_or_else(|_| panic!("{name} never says {message:?}"));
    }

    /// Two servers of one project that do not answer hold up its third image, and no
    /// image of anybody else. Who no longer leads stops reading.
    #[tokio::test]
    async fn a_slow_server_holds_up_no_other_project() {
        use ConditionStatus::{True, Unknown};
        let who = velstra_cloud_model::Writer::controller("test");
        let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let images: Images = TypedStore::new(store.clone(), "cell-1", "images");
        let slow = ["a", "b", "c"].map(|id| format!("projects/p1/images/{id}"));
        for name in &slow {
            images.create(&named(name, "slow"), &who).await.unwrap();
        }
        let let_go = Arc::new(tokio::sync::Semaphore::new(0));
        let (_stop, stopped) = tokio::sync::watch::channel(false);
        let (lead, leads) = tokio::sync::watch::channel(true);
        let running = tokio::spawn(crate::run_when_leading(
            Arc::new(controller(&store, SomeSlow(let_go.clone()))),
            TypedStore::new(store.clone(), "cell-1", "images"),
            store.clone(),
            crate::LoopConfig::default(),
            crate::Metrics::default(),
            stopped,
            leads,
        ));
        says(&images, &slow[0], Unknown, "being read").await;
        says(&images, &slow[1], Unknown, "being read").await;
        says(&images, &slow[2], Unknown, "after those of other").await;

        let other = "projects/p2/images/x";
        images.create(&named(other, "fast"), &who).await.unwrap();
        says(&images, other, True, "verified 12 bytes").await;

        // The third is read once one of the others is there, and says so.
        let_go.add_permits(1);
        says(&images, &slow[2], Unknown, "being read").await;

        lead.send(false).unwrap();
        let stopped = async {
            while Arc::strong_count(&let_go) > 2 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(20), stopped)
            .await
            .unwrap();
        lead.send(true).unwrap();
        // One that was read, and whose end nobody wrote down any more, is read again.
        let_go.add_permits(3);
        for name in &slow {
            says(&images, name, True, "verified 12 bytes").await;
        }
        running.abort();
    }

    /// While it is tried again, an image is still what it was found to be.
    #[tokio::test]
    async fn a_failed_image_says_so_until_it_is_verified() {
        let store = stored(&image()).await;
        let failed = pass(&store, Err("a bad mirror".into())).await;
        let slow = Arc::new(tokio::sync::Semaphore::new(0));
        let mut url = failed.clone();
        url.spec.source_url = "https://example.invalid/slow".into();
        let again = controller(&store, SomeSlow(slow));
        again.reconcile("image", Some(&url)).await.unwrap();
        let images: Images = TypedStore::new(store.clone(), "cell-1", "images");
        assert_eq!(images.list().await.unwrap().remove(0), failed);

        // One that was changed since is another one, and nothing is known of it yet.
        let mut changed = failed.clone();
        changed.spec.source_url = "https://example.invalid/slow".into();
        changed.meta.generation += 1;
        let who = velstra_cloud_model::Writer::controller("test");
        images.update(&changed, &who).await.unwrap();
        let changed = images.list().await.unwrap().remove(0);
        again.reconcile("image", Some(&changed)).await.unwrap();
        let now = images.list().await.unwrap().remove(0);
        let ready = now.status.conditions.iter().find(|c| c.kind == READY);
        assert_eq!(ready.unwrap().status, ConditionStatus::Unknown);
        assert_eq!(ready.unwrap().observed_generation, now.meta.generation);
    }

    #[tokio::test]
    async fn a_bad_digest_is_reported_on_the_image() {
        let image = checked(Err("computed a different digest".into())).await;
        let ready = image
            .status
            .conditions
            .iter()
            .find(|condition| condition.kind == READY)
            .unwrap();
        assert_eq!(ready.status, ConditionStatus::False);
        assert_eq!(ready.reason, "VerificationFailed");
        assert!(ready.message.contains("different digest"));
    }
}
