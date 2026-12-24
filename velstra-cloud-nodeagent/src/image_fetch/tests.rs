use std::sync::atomic::{AtomicUsize, Ordering};

use tokio::{io::AsyncWriteExt, net::TcpListener};

use super::*;
use crate::hostfs::sha256_file;

const ABC: &str = "sha256:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

/// A server on this machine that gives everybody the same answer.
async fn answering(answer: &'static str) -> std::net::SocketAddr {
    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let at = server.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let (mut client, _) = server.accept().await.unwrap();
            let _ = client.read(&mut [0u8; 1024]).await;
            let _ = client.write_all(answer.as_bytes()).await;
        }
    });
    at
}

/// One that says nothing, and how often it was asked.
async fn silent() -> (std::net::SocketAddr, Arc<AtomicUsize>) {
    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let at = server.local_addr().unwrap();
    let asked = Arc::new(AtomicUsize::new(0));
    let count = asked.clone();
    tokio::spawn(async move {
        let mut held = Vec::new();
        loop {
            held.push(server.accept().await.unwrap());
            count.fetch_add(1, Ordering::SeqCst);
        }
    });
    (at, asked)
}

fn allowing(at: &[std::net::SocketAddr]) -> Fetching {
    let servers = at.iter().map(|at| at.to_string().parse().unwrap());
    Fetching::new(Fetcher::new(servers.collect()), 0)
}

fn layout_in(node: &Path) -> Layout {
    Layout {
        image_dir: node.join("images"),
        incoming_dir: node.join("images/incoming"),
        ..Layout::default()
    }
}

fn source<'a>(url: &'a str, size_bytes: u64, fetching: &'a Fetching) -> ImageSource<'a> {
    ImageSource {
        url,
        size_bytes,
        local_roots: &[],
        fetching,
    }
}

/// Ask until there is an answer.
async fn brought(
    layout: &Layout,
    image: &str,
    digest: &str,
    source: ImageSource<'_>,
) -> Result<()> {
    loop {
        match fetch_image(layout, image, digest, source).await {
            Err(HostError::Waiting(_)) => {
                let ended = source.fetching.has_ended_one();
                let in_time = tokio::time::timeout(Duration::from_secs(20), ended).await;
                in_time.expect("it ends");
            }
            answer => return answer,
        }
    }
}

/// What is in the incoming directory.
fn left_in(layout: &Layout) -> Vec<String> {
    let left = std::fs::read_dir(&layout.incoming_dir).unwrap();
    left.map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect()
}

/// Until something is so, which another task brings about.
async fn until(so: impl Fn() -> bool) {
    let looked = async {
        while !so() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    let in_time = tokio::time::timeout(Duration::from_secs(20), looked).await;
    in_time.expect("it comes to be so");
}

/// Fetch the three bytes "abc" from there, and say what is left beside the image.
async fn fetched(url: &str, size_bytes: u64, fetching: &Fetching) -> (Result<()>, Vec<String>) {
    let node = tempfile::tempdir().unwrap();
    let layout = layout_in(node.path());
    let done = brought(&layout, "images/i", ABC, source(url, size_bytes, fetching)).await;
    let there = layout.image_dir.join(ABC.replace(':', "-"));
    assert_eq!(done.is_ok(), there.exists());
    let left = left_in(&layout);
    (done, left)
}

const WHOLE: &str = "HTTP/1.1 200 OK\r\ncontent-length: 3\r\n\r\nabc";

#[tokio::test]
async fn an_image_comes_from_a_server_that_is_public_or_allowed() {
    let at = answering(WHOLE).await;
    let url = format!("http://{at}/image");
    let (done, left) = fetched(&url, 3, &allowing(&[at])).await;
    done.unwrap();
    assert_eq!(left, Vec::<String>::new());

    let nobody = allowing(&[]);
    let (done, left) = fetched(&url, 3, &nobody).await;
    let why = done.unwrap_err().to_string();
    assert!(why.contains("public address"), "{why}");
    assert!(!why.contains("127.0.0.1"), "{why}");
    assert_eq!(left, Vec::<String>::new());
}

#[tokio::test]
async fn a_download_that_does_not_end_as_it_should_leaves_nothing() {
    for (answer, says) in [
        (WHOLE, "larger than the 2 bytes"),
        (
            "HTTP/1.1 200 OK\r\nconnection: close\r\n\r\nabc",
            "larger than the 2 bytes",
        ),
        (
            "HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\na",
            "could not be fetched",
        ),
        (
            "HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\n\r\n",
            "could not be fetched",
        ),
    ] {
        let at = answering(answer).await;
        let (done, left) = fetched(&format!("http://{at}/image"), 2, &allowing(&[at])).await;
        let why = done.unwrap_err().to_string();
        assert!(why.contains(says), "{answer:?}: {why}");
        assert!(!why.contains("404"), "{why}");
        assert_eq!(left, Vec::<String>::new(), "{answer:?}");
    }
}

/// Nor one that ends with its agent.
#[tokio::test]
async fn a_download_that_is_dropped_leaves_nothing() {
    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let at = server.local_addr().unwrap();
    let node = tempfile::tempdir().unwrap();
    let layout = layout_in(node.path());
    let url = format!("http://{at}/image");
    let fetching = allowing(&[at]);
    let begun = fetch_image(&layout, "images/i", ABC, source(&url, 3, &fetching)).await;
    let what = begun.unwrap_err().to_string();
    assert_eq!(what, "images/i is being fetched to this machine");

    let (mut client, _) = server.accept().await.unwrap();
    let _ = client.read(&mut [0u8; 1024]).await;
    let half = b"HTTP/1.1 200 OK\r\ncontent-length: 3\r\n\r\na";
    client.write_all(half).await.unwrap();
    let sizes = || {
        let left = std::fs::read_dir(&layout.incoming_dir)
            .into_iter()
            .flatten();
        left.map(|entry| entry.unwrap().metadata().unwrap().len())
            .collect::<Vec<_>>()
    };
    until(|| sizes() == [1]).await;
    // It is on its way, and is no image.
    let name = ABC.replace(':', "-");
    assert_eq!(
        crate::hostfs::arriving(&layout.incoming_dir).await,
        [name.clone()].into()
    );
    assert!(!layout.image_dir.join(&name).exists());
    assert!(!layout.incoming_dir.join(&name).exists());

    drop(fetching);
    until(|| sizes().is_empty()).await;
}

/// Whoever asked has other things to do, and others have images as well.
#[tokio::test]
async fn a_server_that_says_nothing_holds_up_nobody_else() {
    let (slow, asked) = silent().await;
    let quick = answering(WHOLE).await;
    let fetching = allowing(&[slow, quick]);
    let node = tempfile::tempdir().unwrap();
    let layout = layout_in(node.path());
    let digest = |n: usize| format!("sha256:{n:064x}");
    let slow = |n: usize| format!("http://{slow}/{n}");

    let ask = async |image: &str, digest: &str, url: &str| {
        let asked = fetch_image(&layout, image, digest, source(url, 3, &fetching));
        let answer = tokio::time::timeout(Duration::from_secs(5), asked).await;
        answer.expect("nobody waits here").unwrap_err().to_string()
    };
    for n in 0..4 {
        let image = format!("projects/a/images/{n}");
        let said = ask(&image, &digest(n), &slow(n)).await;
        // Two at once, and the same two when it is asked again.
        assert_eq!(said.contains("after others"), n >= 2, "{n}: {said}");
        assert_eq!(ask(&image, &digest(n), &slow(n)).await, said);
    }
    until(|| asked.load(Ordering::SeqCst) == 2).await;

    // The images of another project, and of the cell. Also the very same bytes.
    let url = format!("http://{quick}/image");
    for image in ["projects/b/images/i", "images/i"] {
        let node = tempfile::tempdir().unwrap();
        let layout = layout_in(node.path());
        brought(&layout, image, ABC, source(&url, 3, &fetching))
            .await
            .unwrap();
    }
    let same = ask("projects/c/images/i", ABC, &slow(9)).await;
    assert!(same.contains("being fetched"), "{same}");
    brought(
        &layout,
        "projects/d/images/i",
        ABC,
        source(&url, 3, &fetching),
    )
    .await
    .unwrap();
    assert_eq!(asked.load(Ordering::SeqCst), 3);
}

/// An attempt that failed is left alone for a while, and says why meanwhile.
#[tokio::test]
async fn a_server_that_fails_is_asked_again_after_a_pause() {
    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let at = server.local_addr().unwrap();
    let asked = Arc::new(AtomicUsize::new(0));
    let count = asked.clone();
    tokio::spawn(async move {
        loop {
            let (mut client, _) = server.accept().await.unwrap();
            let _ = client.read(&mut [0u8; 1024]).await;
            let answer = match count.fetch_add(1, Ordering::SeqCst) {
                0 => "HTTP/1.1 503 Service Unavailable\r\ncontent-length: 0\r\n\r\n",
                _ => WHOLE,
            };
            let _ = client.write_all(answer.as_bytes()).await;
        }
    });
    let node = tempfile::tempdir().unwrap();
    let layout = layout_in(node.path());
    let (url, other) = (format!("http://{at}/image"), format!("http://{at}/other"));
    let fetching = allowing(&[at]);
    let bring = |url| brought(&layout, "images/i", ABC, source(url, 3, &fetching));
    for _ in 0..3 {
        let why = bring(&url).await.unwrap_err().to_string();
        assert!(why.contains("could not be fetched"), "{why}");
    }
    // Whoever asks reads its own name and no other.
    let theirs = "projects/p2/images/i";
    let why = brought(&layout, theirs, ABC, source(&url, 3, &fetching)).await;
    let why = why.unwrap_err().to_string();
    assert!(why.starts_with(theirs), "{why}");
    assert_eq!(why.matches("images/i").count(), 1, "{why}");
    assert_eq!(asked.load(Ordering::SeqCst), 1);

    tokio::time::pause();
    tokio::time::advance(downloads::FIRST_PAUSE).await;
    tokio::time::resume();
    bring(&url).await.unwrap();
    assert_eq!(asked.load(Ordering::SeqCst), 2);

    // A record that names another server is another attempt.
    std::fs::remove_file(layout.image_dir.join(ABC.replace(':', "-"))).unwrap();
    bring(&other).await.unwrap();
}

/// Each piece it sends is in time by itself, and all of them never are.
#[tokio::test]
async fn an_image_has_a_time_to_arrive_in() {
    assert_eq!(time_for(3), AT_LEAST);
    let large = Duration::from_secs(100 << 10);
    assert_eq!(time_for(100 << 30), AT_LEAST + large);

    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let at = server.local_addr().unwrap();
    tokio::spawn(async move {
        let (mut client, _) = server.accept().await.unwrap();
        let _ = client.read(&mut [0u8; 1024]).await;
        let _ = client.write_all(b"HTTP/1.1 200 OK\r\n\r\n").await;
        while client.write_all(b"a").await.is_ok() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    });
    let node = tempfile::tempdir().unwrap();
    let layout = layout_in(node.path());
    let download = Download {
        layout: layout.clone(),
        image: "images/i".into(),
        digest: ABC.into(),
        name: ABC.replace(':', "-"),
        url: format!("http://{at}/image"),
        size_bytes: 1 << 20,
        within: Duration::from_millis(300),
        local_roots: vec![],
        fetcher: allowing(&[at]).fetcher,
        reserve: 0,
    };
    let done = tokio::time::timeout(Duration::from_secs(20), download.run()).await;
    let why = done.expect("it is left").unwrap_err().to_string();
    assert!(why.contains("did not arrive"), "{why}");
    assert!(left_in(&layout).is_empty());
}

/// Two servers with the same bytes: what the slow one sends later is nothing that
/// is here by then.
#[tokio::test]
async fn an_image_that_is_here_is_not_written_to_any_more() {
    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (slow, quick) = (server.local_addr().unwrap(), answering(WHOLE).await);
    let fetching = allowing(&[slow, quick]);
    let node = tempfile::tempdir().unwrap();
    let layout = layout_in(node.path());
    let (from_slow, from_quick) = (format!("http://{slow}/i"), format!("http://{quick}/i"));
    let begun = fetch_image(&layout, "images/a", ABC, source(&from_slow, 3, &fetching)).await;
    assert!(matches!(begun, Err(HostError::Waiting(_))));
    let (mut client, _) = server.accept().await.unwrap();
    let _ = client.read(&mut [0u8; 1024]).await;

    let quick = source(&from_quick, 3, &fetching);
    brought(&layout, "images/b", ABC, quick).await.unwrap();
    let wrong = b"HTTP/1.1 200 OK\r\ncontent-length: 3\r\n\r\nxyz";
    client.write_all(wrong).await.unwrap();
    fetching.has_ended_one().await;
    let here = std::fs::read(layout.image_dir.join(ABC.replace(':', "-"))).unwrap();
    assert_eq!(here, b"abc");
    let rejected = format!("{}.rejected", ABC.replace(':', "-"));
    assert_eq!(left_in(&layout), [rejected]);
}

#[tokio::test]
async fn an_image_that_would_use_up_the_disk_is_not_begun() {
    let at = answering(WHOLE).await;
    let mut fetching = allowing(&[at]);
    fetching.reserve = u64::MAX;
    let (done, left) = fetched(&format!("http://{at}/image"), 3, &fetching).await;
    let why = done.unwrap_err().to_string();
    assert!(why.contains("no room"), "{why}");
    assert_eq!(left, Vec::<String>::new());
}

/// A `file://` image comes from where captures are written, and from
/// nowhere else on the machine.
#[tokio::test]
async fn a_local_image_is_only_fetched_from_below_a_target() {
    let dir = tempfile::tempdir().unwrap();
    let (target, other) = (dir.path().join("target"), dir.path().join("other"));
    std::fs::create_dir_all(target.join("inner")).unwrap();
    std::fs::create_dir_all(&other).unwrap();
    std::fs::write(other.join("made"), b"x").unwrap();
    // The right one for every file here, so nothing else is what refuses.
    let digest = format!("sha256:{}", sha256_file(&other.join("made")).await.unwrap());
    let image = digest.replace(':', "-");
    std::fs::rename(other.join("made"), other.join(&image)).unwrap();
    std::fs::write(target.join(&image), b"x").unwrap();
    std::fs::write(target.join("a-backup"), b"x").unwrap();
    std::fs::create_dir(target.join("links")).unwrap();
    std::os::unix::fs::symlink(other.join(&image), target.join("links").join(&image)).unwrap();
    std::os::unix::fs::symlink(&target, dir.path().join("mounted")).unwrap();

    let fetch = async |path: std::path::PathBuf, roots: &[std::path::PathBuf]| {
        let node = tempfile::tempdir().unwrap();
        let layout = layout_in(node.path());
        let url = format!("file://{}", path.display());
        let fetching = allowing(&[]);
        let source = ImageSource {
            local_roots: roots,
            ..source(&url, 1, &fetching)
        };
        let done = brought(&layout, "images/i", &digest, source).await;
        let there = layout.image_dir.join(digest.replace(':', "-"));
        assert_eq!(done.is_ok(), there.exists());
        done.map_err(|e| e.to_string())
    };
    let roots = [dir.path().join("mounted")];
    for allowed in [
        target.join(&image),
        target.join("inner/..").join(&image),
        dir.path().join("mounted").join(&image),
    ] {
        fetch(allowed, &roots).await.unwrap();
    }
    for refused in [
        other.join(&image),
        target.join("../other").join(&image),
        target.join("links").join(&image),
        target.join("a-backup"),
        target.join("inner"),
        target.join("missing"),
    ] {
        let why = fetch(refused, &roots).await.unwrap_err();
        assert!(why.contains("backup targets"), "{why}");
    }
    // No targets, and targets that would be the whole machine.
    for roots in [vec![], vec!["/".into()], vec!["".into()], vec![".".into()]] {
        let why = fetch(target.join(&image), &roots).await.unwrap_err();
        assert!(why.contains("backup targets"), "{roots:?}: {why}");
    }
    // A file with other bytes is refused, by what the record says.
    std::fs::write(target.join(&image), b"y").unwrap();
    let why = fetch(target.join(&image), &roots).await.unwrap_err();
    let really = sha256_file(&target.join(&image)).await.unwrap();
    assert!(!why.contains(&really) && why.contains(&digest), "{why}");
}
