use std::sync::atomic::{AtomicUsize, Ordering};

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};

use super::*;

/// A server on this machine that gives everybody the same answer.
struct Server {
    at: SocketAddr,
    asked: Arc<AtomicUsize>,
}

impl Server {
    async fn answering(answer: impl Into<Vec<u8>>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let at = listener.local_addr().unwrap();
        let asked = Arc::new(AtomicUsize::new(0));
        let (count, answer) = (asked.clone(), answer.into());
        tokio::spawn(async move {
            loop {
                let (mut client, _) = listener.accept().await.unwrap();
                count.fetch_add(1, Ordering::SeqCst);
                let mut request = [0u8; 2048];
                let _ = client.read(&mut request).await;
                let _ = client.write_all(&answer).await;
            }
        });
        Self { at, asked }
    }

    async fn with(body: &str) -> Self {
        let length = body.len();
        Self::answering(format!(
            "HTTP/1.1 200 OK\r\ncontent-length: {length}\r\nconnection: close\r\n\r\n{body}"
        ))
        .await
    }

    async fn redirecting(to: &str) -> Self {
        Self::answering(format!(
            "HTTP/1.1 302 Found\r\nlocation: {to}\r\ncontent-length: 0\r\n\r\n"
        ))
        .await
    }

    fn url(&self) -> String {
        format!("http://{}/image", self.at)
    }

    fn named(&self, name: &str) -> InternalServer {
        format!("{name}:{}", self.at.port()).parse().unwrap()
    }

    fn was_asked(&self) -> usize {
        self.asked.load(Ordering::SeqCst)
    }
}

/// Every name is at `ip`.
fn at(ip: &str, internal: Vec<InternalServer>) -> Fetcher {
    let ip = ip.parse().unwrap();
    Fetcher::with_resolver(internal, move |_, port| {
        Box::pin(async move { Ok(vec![SocketAddr::new(ip, port)]) })
    })
}

async fn read(fetcher: &Fetcher, url: &str, most: u64) -> Result<Vec<u8>, Failed> {
    let mut pieces = Box::pin(fetcher.open(url, most).await?);
    let mut all = Vec::new();
    while let Some(piece) = pieces.next().await {
        all.extend_from_slice(&piece?);
    }
    Ok(all)
}

#[tokio::test]
async fn a_server_that_is_not_public_is_not_asked() {
    let server = Server::with("abc").await;
    let port = server.at.port();
    for ip in ["127.0.0.1", "::ffff:127.0.0.1", "::ffff:7f00:1"] {
        let failed = read(&at(ip, vec![]), &format!("http://images.test:{port}/"), 10).await;
        assert_eq!(failed.unwrap_err().why, Why::NotFetched, "{ip}");
    }
    for host in ["127.0.0.1", "localhost", "[::ffff:127.0.0.1]", "2130706433"] {
        let url = format!("http://{host}:{port}/");
        let failed = read(&Fetcher::new(vec![]), &url, 10).await;
        assert_eq!(failed.unwrap_err().why, Why::NotFetched, "{host}");
    }
    assert_eq!(server.was_asked(), 0);
}

/// One public address among them does not vouch for the rest.
#[tokio::test]
async fn every_address_of_a_name_counts() {
    let server = Server::with("abc").await;
    let port = server.at.port();
    let fetcher = Fetcher::with_resolver(vec![], |_, port| {
        let ips = ["1.1.1.1", "127.0.0.1"].map(|ip| ip.parse().unwrap());
        Box::pin(async move { Ok(ips.map(|ip| SocketAddr::new(ip, port)).to_vec()) })
    });
    let failed = read(&fetcher, &format!("http://images.test:{port}/"), 10).await;
    assert_eq!(failed.unwrap_err().why, Why::NotFetched);
    assert_eq!(server.was_asked(), 0);
}

#[tokio::test]
async fn a_server_the_operator_allows_is_asked() {
    let server = Server::with("abc").await;
    let fetcher = at("127.0.0.1", vec![server.named("images.internal")]);
    let url = format!("http://images.internal:{}/", server.at.port());
    assert_eq!(read(&fetcher, &url, 3).await.unwrap(), b"abc");
    // The same machine under another name.
    let url = format!("http://other.internal:{}/", server.at.port());
    assert!(read(&fetcher, &url, 3).await.is_err());
    assert_eq!(server.was_asked(), 1);
}

#[tokio::test]
async fn a_redirect_is_judged_like_the_url_itself() {
    let inside = Server::with("abc").await;
    let first = Server::redirecting(&inside.url()).await;
    let fetcher = Fetcher::new(vec![first.named("127.0.0.1")]);
    let failed = read(&fetcher, &first.url(), 10).await.unwrap_err();
    assert_eq!(failed.why, Why::NotFetched);
    assert_eq!((first.was_asked(), inside.was_asked()), (1, 0));

    let both = vec![first.named("127.0.0.1"), inside.named("127.0.0.1")];
    let read = read(&Fetcher::new(both), &first.url(), 10).await;
    assert_eq!(read.unwrap(), b"abc");
}

#[tokio::test]
async fn redirects_come_to_an_end() {
    let server = Server::redirecting("/image").await;
    let fetcher = Fetcher::new(vec![server.named("127.0.0.1")]);
    let failed = read(&fetcher, &server.url(), 10).await.unwrap_err();
    assert_eq!(failed.why, Why::NotFetched);
    assert_eq!(server.was_asked(), MOST_REDIRECTS + 1);
}

#[test]
fn https_does_not_go_on_as_http() {
    let from = |url: &str| Url::parse(url).unwrap();
    let https = from("https://images.test/a");
    assert!(next(&https, "http://images.test/a").is_err());
    assert!(next(&https, "file:///etc/hostname").is_err());
    for to in ["/b", "//other.test/b", "https://other.test/b"] {
        assert_eq!(next(&https, to).unwrap().scheme(), "https", "{to}");
    }
    let http = from("http://images.test/a");
    assert!(next(&http, "https://images.test/a").is_ok());
}

#[tokio::test]
async fn other_schemes_are_not_opened() {
    for url in ["file:///etc/hostname", "ftp://images.test/a", "images", ""] {
        let failed = read(&Fetcher::new(vec![]), url, 10).await.unwrap_err();
        assert_eq!(failed.why, Why::NotAUrl, "{url:?}");
    }
}

#[tokio::test]
async fn more_than_allowed_is_an_error() {
    // Announced, and not.
    let announced = Server::with("abcdef").await;
    let endless = Server::answering("HTTP/1.1 200 OK\r\nconnection: close\r\n\r\nabcdef").await;
    for server in [announced, endless] {
        let fetcher = Fetcher::new(vec![server.named("127.0.0.1")]);
        let failed = read(&fetcher, &server.url(), 5).await.unwrap_err();
        assert_eq!(failed.why, Why::TooLarge(5));
        assert_eq!(read(&fetcher, &server.url(), 6).await.unwrap(), b"abcdef");
    }
}

/// Whoever wrote the URL learns the same from all of these.
#[tokio::test]
async fn what_a_server_does_is_not_told() {
    let missing = Server::answering("HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\n\r\n").await;
    let short = Server::answering("HTTP/1.1 200 OK\r\ncontent-length: 9\r\n\r\nabc").await;
    let other = Server::answering("SSH-2.0-OpenSSH_10.0\r\n").await;
    let closed = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let closed = closed.local_addr().unwrap();
    let mut internal = [&missing, &short, &other]
        .map(|s| s.named("127.0.0.1"))
        .to_vec();
    internal.push(format!("127.0.0.1:{}", closed.port()).parse().unwrap());
    let fetcher = Fetcher::new(internal);

    let nowhere = Fetcher::with_resolver(vec![], |_, _| {
        Box::pin(async { Err(io::Error::other("no such name")) })
    });
    let mut said = Vec::new();
    for url in [
        missing.url(),
        short.url(),
        other.url(),
        format!("http://{closed}/"),
    ] {
        let failed = read(&fetcher, &url, 100).await.unwrap_err();
        assert!(!failed.detail().is_empty());
        said.push(failed.to_string());
    }
    let refused = read(&Fetcher::new(vec![]), &missing.url(), 100).await;
    said.push(refused.unwrap_err().to_string());
    let unknown = read(&nowhere, "http://images.test/", 100).await;
    said.push(unknown.unwrap_err().to_string());
    for one in &said {
        assert_eq!(one, &said[0]);
        assert!(!one.contains("127.0.0.1") && !one.contains("404"), "{one}");
    }
}

/// The environment is of a process, so this one is another.
#[tokio::test]
async fn no_proxy_is_taken_from_the_environment() {
    const INSIDE: &str = "VELSTRA_FETCH_TEST_URL";
    if let Ok(url) = std::env::var(INSIDE) {
        let port = Url::parse(&url).unwrap().port().unwrap();
        let server = format!("127.0.0.1:{port}").parse().unwrap();
        let read = read(&Fetcher::new(vec![server]), &url, 10).await;
        assert_eq!(read.unwrap(), b"server");
        return;
    }
    let server = Server::with("server").await;
    let proxy = Server::with("proxy").await;
    let mut child = tokio::process::Command::new(std::env::current_exe().unwrap());
    child.args(["--exact", "tests::no_proxy_is_taken_from_the_environment"]);
    for name in ["http_proxy", "HTTP_PROXY", "ALL_PROXY", "all_proxy"] {
        child.env(name, format!("http://{}", proxy.at));
    }
    let done = child.env(INSIDE, server.url()).output().await.unwrap();
    assert!(done.status.success(), "{done:?}");
    assert_eq!((server.was_asked(), proxy.was_asked()), (1, 0));
}

/// Public, and of the cell: its ranges, its machines, what it talks to, itself.
#[tokio::test]
async fn an_address_of_the_cell_is_not_asked() {
    let refused = async |fetcher: Fetcher, why: &str| {
        let failed = fetcher.addresses("images.test", 443).await.unwrap_err();
        assert_eq!(failed.why, Why::NotFetched);
        assert!(failed.detail().contains(why), "{}", failed.detail());
    };
    for ip in [
        "8.8.4.4",
        "::ffff:8.8.4.4",
        "64:ff9b::808:404",
        "2002:808:404::1",
    ] {
        let cell = |allowed| at(ip, allowed);
        let found = cell(vec![]).addresses("images.test", 443).await;
        assert_eq!(found.unwrap().len(), 1, "{ip}");

        let range = || vec![Cidr::parse("8.8.0.0/16").unwrap()];
        refused(cell(vec![]).reserving(range()), "reserved").await;
        let node = |ip: IpAddr| async move {
            let is_node = ip == IpAddr::from([8, 8, 4, 4]);
            Ok(is_node.then(|| "node hv-1".to_string()))
        };
        refused(cell(vec![]).keeping_off(node), "node hv-1").await;
        let unknown = |_| async { Err("the store is away".to_string()) };
        refused(cell(vec![]).keeping_off(unknown), "the store is away").await;
        let store = vec!["9.9.9.9:2379".to_string(), "8.8.4.4:2379".to_string()];
        let off = cell(vec![]).keeping_off_endpoints(store).await;
        refused(off, "8.8.4.4:2379").await;
        let mut own = cell(vec![]);
        own.is_own = |ip| ip == IpAddr::from([8, 8, 4, 4]);
        refused(own, "this machine").await;

        // The operator says so on purpose.
        let allowed = cell(vec!["images.test".parse().unwrap()]);
        let allowed = allowed.reserving(range()).keeping_off(node);
        assert!(allowed.addresses("images.test", 443).await.is_ok());
    }
    let elsewhere = at("9.9.9.9", vec![]).reserving(vec![Cidr::parse("8.8.0.0/16").unwrap()]);
    assert!(elsewhere.addresses("images.test", 443).await.is_ok());
}

/// Three controllers with a name each, and the resolver forgets one of them.
#[tokio::test]
async fn an_endpoint_counts_for_where_it_was_while_its_name_does_not_resolve() {
    const ALL: [(&str, [u8; 4]); 3] = [
        ("a", [8, 8, 4, 1]),
        ("b", [8, 8, 4, 2]),
        ("c", [8, 8, 4, 3]),
    ];
    let forgotten = Arc::new(AtomicUsize::new(0));
    let fetcher = || {
        let forgotten = forgotten.clone();
        let fetcher = Fetcher::with_resolver(vec![], move |host, port| {
            let known = match ALL.iter().position(|(name, _)| *name == host) {
                Some(n) if forgotten.load(Ordering::SeqCst) == n + 1 => None,
                Some(n) => Some(ALL[n].1.into()),
                None => host.parse::<IpAddr>().ok(),
            };
            let known = known.map(|ip| vec![SocketAddr::new(ip, port)]);
            Box::pin(async move { known.ok_or(io::ErrorKind::NotFound.into()) })
        });
        let named = ALL.map(|(name, _)| format!("{name}:50052"));
        fetcher.keeping_off_endpoints(named.to_vec())
    };
    let why = async |fetcher: &Fetcher, ip: IpAddr| {
        let asked = fetcher.addresses(&ip.to_string(), 443).await;
        asked.err().map(|failed| failed.detail().to_string())
    };
    let elsewhere = IpAddr::from([9, 9, 9, 9]);

    // Whichever of them it is, and although no image was asked for before.
    let from_the_start = fetcher().await;
    for lost in 0..=3 {
        forgotten.store(lost, Ordering::SeqCst);
        for (name, ip) in ALL {
            let why = why(&from_the_start, ip.into()).await.expect(name);
            assert!(why.contains(&format!("{name}:50052")), "{why}");
        }
        assert_eq!(why(&from_the_start, elsewhere).await, None);
    }

    // Nobody can tell where one is that never resolved, until it does.
    forgotten.store(2, Ordering::SeqCst);
    let without = fetcher().await;
    for (name, ip) in [ALL[0], ALL[2]] {
        let why = why(&without, ip.into()).await.expect(name);
        assert!(why.contains(&format!("{name}:50052")), "{why}");
    }
    for ip in [ALL[1].1.into(), elsewhere] {
        let why = why(&without, ip).await.unwrap();
        assert!(why.contains("b:50052 does not resolve"), "{why}");
    }
    forgotten.store(0, Ordering::SeqCst);
    assert_eq!(why(&without, elsewhere).await, None);
}

/// What the API says of a source before anybody asks for it.
#[test]
fn a_source_is_judged_by_what_its_url_says() {
    let allowed = ["10.0.0.5:8080", "images.internal"].map(|s| s.parse().unwrap());
    let cell = Fetcher::new(allowed.to_vec()).reserving(vec![Cidr::parse("8.8.0.0/16").unwrap()]);
    for url in [
        "https://images.test/a.raw",
        "http://1.1.1.1/a.raw",
        "http://[2606:4700::1111]/a.raw",
        "http://10.0.0.5:8080/a.raw",
        "http://images.internal/a.raw",
    ] {
        assert_eq!(cell.may_name(url), Ok(()), "{url}");
    }
    for url in [
        "http://10.0.0.5/a.raw",
        "http://127.0.0.1/a.raw",
        "http://2130706433/a.raw",
        "http://0x7f.1/a.raw",
        "http://[::1]/a.raw",
        "http://[::ffff:10.0.0.5]:8080/a.raw",
        "http://169.254.169.254/latest",
        "http://8.8.8.8/a.raw",
    ] {
        assert_eq!(
            cell.may_name(url).unwrap_err().why,
            Why::NotFetched,
            "{url}"
        );
    }
    for url in [
        "ftp://images.test/a",
        "file:///etc/hostname",
        "images",
        "http://",
    ] {
        assert_eq!(cell.may_name(url).unwrap_err().why, Why::NotAUrl, "{url}");
    }
}

const KIB: usize = 1 << 10;

/// An answer whose pieces have these sizes, each this long after the one before.
fn sending(pieces: impl IntoIterator<Item = (Duration, usize)>) -> Response {
    let pieces: Vec<_> = pieces.into_iter().collect();
    let body = stream::iter(pieces).then(|(after, size)| async move {
        tokio::time::sleep(after).await;
        Ok::<_, io::Error>(Bytes::from(vec![0u8; size]))
    });
    http::Response::new(reqwest::Body::wrap_stream(body)).into()
}

/// How much arrives, for somebody who needs this long for each piece.
async fn arrives(answer: Response, each: Duration) -> Result<usize, Failed> {
    let from = answer.url().clone();
    let body = Box::pin(answer.bytes_stream());
    let mut pieces = Box::pin(no_more_than(u64::MAX, from, body));
    let mut all = 0;
    while let Some(piece) = pieces.next().await {
        all += piece?.len();
        tokio::time::sleep(each).await;
    }
    Ok(all)
}

#[tokio::test(start_paused = true)]
async fn a_source_that_only_trickles_is_left_after_a_minute() {
    let began = Instant::now();
    let answer = sending(vec![(Duration::from_secs(1), 255 * KIB); 600]);
    let failed = arrives(answer, Duration::ZERO).await.unwrap_err();
    assert_eq!(failed.why, Why::TooSlow);
    let took = began.elapsed();
    assert!(took >= MEASURED_OVER, "{took:?}");
    assert!(took < MEASURED_OVER + Duration::from_secs(2), "{took:?}");
}

#[tokio::test(start_paused = true)]
async fn a_slow_line_is_fast_enough() {
    let answer = sending(vec![(Duration::from_secs(1), 256 * KIB); 1200]);
    let all = arrives(answer, Duration::ZERO).await;
    assert_eq!(all, Ok(1200 * 256 * KIB));
}

#[tokio::test(start_paused = true)]
async fn a_fast_beginning_does_not_count_for_later() {
    let began = Instant::now();
    let first = [(Duration::ZERO, 64 << 20)];
    let rest = vec![(Duration::from_secs(20), 1); 600];
    let answer = sending(first.into_iter().chain(rest));
    let failed = arrives(answer, Duration::ZERO).await.unwrap_err();
    assert_eq!(failed.why, Why::TooSlow);
    assert!(began.elapsed() < 3 * MEASURED_OVER);
}

#[tokio::test(start_paused = true)]
async fn what_takes_less_than_a_minute_may_be_small() {
    let answer = sending(vec![(Duration::from_secs(5), 1); 11]);
    assert_eq!(arrives(answer, Duration::ZERO).await, Ok(11));
}

/// A disk that is slow here says nothing about the server.
#[tokio::test(start_paused = true)]
async fn only_the_waiting_for_the_source_counts() {
    let answer = sending(vec![(Duration::ZERO, KIB); 100]);
    let all = arrives(answer, Duration::from_secs(10)).await;
    assert_eq!(all, Ok(100 * KIB));
}

/// What a server says, and how long before each part of it.
type Said = Vec<(Duration, String)>;

/// A server that takes its time and does not hang up.
async fn slow_server(says: impl Fn(SocketAddr) -> Said) -> Server {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let at = listener.local_addr().unwrap();
    let asked = Arc::new(AtomicUsize::new(0));
    let (count, says) = (asked.clone(), says(at));
    tokio::spawn(async move {
        loop {
            let (mut client, _) = listener.accept().await.unwrap();
            count.fetch_add(1, Ordering::SeqCst);
            let says = says.clone();
            tokio::spawn(async move {
                let mut request = [0u8; 2048];
                let _ = client.read(&mut request).await;
                for (after, part) in says {
                    tokio::time::sleep(after).await;
                    let _ = client.write_all(part.as_bytes()).await;
                }
                std::future::pending::<()>().await;
            });
        }
    });
    Server { at, asked }
}

fn patient_for(limit: Duration, server: &Server) -> Fetcher {
    let mut fetcher = Fetcher::new(vec![server.named("127.0.0.1")]);
    fetcher.begins_within = limit;
    fetcher
}

#[tokio::test(start_paused = true)]
async fn a_name_that_nobody_answers_for_is_left_after_a_minute() {
    let fetcher = Fetcher::with_resolver(vec![], |_, _| Box::pin(std::future::pending()));
    let began = Instant::now();
    let failed = read(&fetcher, "http://images.test/a", 10).await;
    assert_eq!(failed.unwrap_err().why, Why::NotFetched);
    assert_eq!(began.elapsed(), Duration::from_secs(60));
}

/// Each redirect is quick enough by itself.
#[tokio::test]
async fn redirects_share_one_limit() {
    let server = slow_server(|at| {
        let to =
            format!("HTTP/1.1 302 Found\r\nlocation: http://{at}/\r\ncontent-length: 0\r\n\r\n");
        vec![(Duration::from_millis(400), to)]
    })
    .await;
    let fetcher = patient_for(Duration::from_secs(1), &server);
    let failed = read(&fetcher, &server.url(), 10).await.unwrap_err();
    assert_eq!(failed.why, Why::NotFetched);
    assert!(failed.detail().contains("within"), "{}", failed.detail());
    assert!(server.was_asked() <= MOST_REDIRECTS / 2 + 1);
}

#[tokio::test]
async fn the_first_byte_of_the_file_counts_and_not_the_rest() {
    let head = "HTTP/1.1 200 OK\r\ncontent-length: 3\r\n\r\n".to_string();
    let limit = Duration::from_secs(2);
    let later = limit + Duration::from_millis(500);

    let says = |parts: Said| move |_| parts.clone();
    let silent = slow_server(says(vec![(Duration::ZERO, head.clone())])).await;
    let failed = read(&patient_for(limit, &silent), &silent.url(), 10).await;
    let failed = failed.unwrap_err();
    assert_eq!(failed.why, Why::NotFetched);
    assert!(failed.detail().contains("within"), "{}", failed.detail());

    let parts = vec![(Duration::ZERO, head + "a"), (later, "bc".into())];
    let slow = slow_server(says(parts)).await;
    let all = read(&patient_for(limit, &slow), &slow.url(), 10).await;
    assert_eq!(all.unwrap(), b"abc");
}

#[tokio::test]
async fn an_empty_file_is_one() {
    let server = Server::with("").await;
    let fetcher = Fetcher::new(vec![server.named("127.0.0.1")]);
    assert_eq!(read(&fetcher, &server.url(), 10).await.unwrap(), b"");
}
