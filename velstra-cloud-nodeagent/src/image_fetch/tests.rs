use tokio::net::TcpListener;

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

fn allowing(at: std::net::SocketAddr) -> Fetching {
    Fetching {
        fetcher: Fetcher::new(vec![at.to_string().parse().unwrap()]),
        reserve: 0,
    }
}

/// Fetch the three bytes "abc" from there, and say what is in the directory after
/// that beside the published image.
async fn fetched(url: &str, size_bytes: u64, fetching: &Fetching) -> (Result<()>, Vec<String>) {
    let node = tempfile::tempdir().unwrap();
    let layout = Layout {
        image_dir: node.path().join("images"),
        incoming_dir: node.path().join("incoming"),
        ..Layout::default()
    };
    let source = ImageSource {
        url,
        size_bytes,
        local_roots: &[],
        fetching,
    };
    let done = fetch_image(&layout, "images/i", ABC, source).await;
    let there = layout.image_dir.join(ABC.replace(':', "-"));
    assert_eq!(done.is_ok(), there.exists());
    let left = std::fs::read_dir(&layout.incoming_dir).unwrap();
    let left = left.map(|entry| entry.unwrap().file_name().into_string().unwrap());
    (done, left.collect())
}

const WHOLE: &str = "HTTP/1.1 200 OK\r\ncontent-length: 3\r\n\r\nabc";

#[tokio::test]
async fn an_image_comes_from_a_server_that_is_public_or_allowed() {
    let at = answering(WHOLE).await;
    let url = format!("http://{at}/image");
    let (done, left) = fetched(&url, 3, &allowing(at)).await;
    done.unwrap();
    assert_eq!(left, Vec::<String>::new());

    let nobody = Fetching {
        reserve: 0,
        ..Fetching::default()
    };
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
        let (done, left) = fetched(&format!("http://{at}/image"), 2, &allowing(at)).await;
        let why = done.unwrap_err().to_string();
        assert!(why.contains(says), "{answer:?}: {why}");
        assert!(!why.contains("404"), "{why}");
        assert_eq!(left, Vec::<String>::new(), "{answer:?}");
    }
}

/// Nor one that nobody waits for any more, as when the pass is dropped half way.
#[tokio::test]
async fn a_download_that_is_dropped_leaves_nothing() {
    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let at = server.local_addr().unwrap();
    let node = tempfile::tempdir().unwrap();
    let layout = Layout {
        image_dir: node.path().join("images"),
        incoming_dir: node.path().join("incoming"),
        ..Layout::default()
    };
    let (url, fetching) = (format!("http://{at}/image"), allowing(at));
    let source = ImageSource {
        url: &url,
        size_bytes: 3,
        local_roots: &[],
        fetching: &fetching,
    };
    let partial = layout
        .incoming_dir
        .join("sha256-ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad.partial");
    let half = async {
        let (mut client, _) = server.accept().await.unwrap();
        let _ = client.read(&mut [0u8; 1024]).await;
        let begun = b"HTTP/1.1 200 OK\r\ncontent-length: 3\r\n\r\na";
        client.write_all(begun).await.unwrap();
        while !std::fs::metadata(&partial).is_ok_and(|file| file.len() == 1) {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        client
    };
    tokio::select! {
        _ = fetch_image(&layout, "images/i", ABC, source) => panic!("it is not whole"),
        _ = half => {}
    }
    assert!(!partial.exists());
}

#[tokio::test]
async fn an_image_that_would_use_up_the_disk_is_not_begun() {
    let at = answering(WHOLE).await;
    let mut fetching = allowing(at);
    fetching.reserve = u64::MAX;
    let (done, left) = fetched(&format!("http://{at}/image"), 3, &fetching).await;
    let why = done.unwrap_err().to_string();
    assert!(why.contains("no room"), "{why}");
    assert_eq!(left, Vec::<String>::new());
}

/// Others write there too, so it is looked at again on the way.
#[tokio::test]
async fn a_disk_that_fills_up_meanwhile_ends_the_download() {
    let node = tempfile::tempdir().unwrap();
    let path = node.path().join("image.partial");
    let mut landing = Landing::open(path.clone(), LOOKED_AT_EVERY + 2, 0)
        .await
        .unwrap();
    landing.reserve = u64::MAX;
    landing.write(b"a").await.unwrap();
    landing.unlooked = LOOKED_AT_EVERY - 1;
    let why = landing.write(b"b").await.unwrap_err().to_string();
    assert!(why.contains("no room"), "{why}");
    drop(landing);
    assert!(!path.exists());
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
        let layout = Layout {
            image_dir: node.path().join("images"),
            incoming_dir: node.path().join("images/incoming"),
            ..Layout::default()
        };
        let source = ImageSource {
            url: &format!("file://{}", path.display()),
            size_bytes: 1,
            local_roots: roots,
            fetching: &Fetching {
                reserve: 0,
                ..Fetching::default()
            },
        };
        let done = fetch_image(&layout, "images/i", &digest, source).await;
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
