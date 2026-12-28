//! One member of three goes away while the cell is writing.
//!
//! The cluster keeps its quorum throughout, so whatever fails here fails on
//! this side of the connection. Each member is taken in turn: which one the
//! store is using and which one leads are not the same question, and a test that
//! took a member at random would mostly ask neither.
//!
//! Every write goes to a key of its own, and afterwards the store's history is
//! read back. That is what shows a write made twice, which reading the keys
//! alone never would.

use std::{
    collections::BTreeMap,
    fs::File,
    net::TcpListener,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use velstra_cloud_store::{Event, Expect, Store, StoreError, etcd::EtcdStore};

/// One cluster at a time: these measure delays.
static ALONE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

const WRITERS: usize = 8;

/// What every write has in it.
const VALUE: &[u8] = b"written as a whole or not at all";

struct Member {
    child: Child,
    args: Vec<String>,
    endpoint: String,
    /// Where it writes what is wrong.
    log: PathBuf,
}

/// Ask until it is so, for twenty seconds, or what was wrong the last time.
async fn in_time(ask: impl AsyncFn() -> Result<(), String>) -> Result<(), String> {
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut last = String::new();
    while Instant::now() < deadline {
        last = match tokio::time::timeout(Duration::from_secs(2), ask()).await {
            Ok(Ok(())) => return Ok(()),
            Ok(Err(wrong)) => wrong,
            Err(_) => "no answer".into(),
        };
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Err(last)
}

impl Member {
    /// A connection to this member alone.
    async fn client(&self) -> Result<etcd_client::Client, String> {
        etcd_client::Client::connect([&self.endpoint], None)
            .await
            .map_err(|e| format!("{e:?}"))
    }

    /// Whether it comes up and knows a leader, or what it answered instead.
    async fn answers(&self) -> Result<(), String> {
        in_time(async || {
            let status = self.client().await?.status().await;
            match status.map_err(|e| format!("{e:?}"))? {
                status if status.leader() != 0 => Ok(()),
                status => Err(format!("it knows no leader: {status:?}")),
            }
        })
        .await
    }

    /// Whether it is a part of the cluster again, or what it said to a write.
    ///
    /// That it answers does not show it. A member that was paused still has its
    /// leader and its log in memory and tells them as they were before the pause.
    /// Until it notices, it also takes writes, and those may never reach the
    /// leader: such a one ends after seven seconds as "request timed out". When it
    /// has missed so much that it is sent a snapshot, it can refuse every client
    /// after that, until somebody writes to another member (see [`keep_writing`]).
    /// A round that starts in that time measures this member and not the one it
    /// takes away.
    ///
    /// The answer to a write does show it: a member gives it when it has applied
    /// that write, and so everything before it.
    async fn takes_a_write(&self) -> Result<(), String> {
        in_time(async || {
            let put = self.client().await?.put("/back", "", None).await;
            put.map(|_| ()).map_err(|e| format!("{e:?}"))
        })
        .await
    }

    /// Whether its process is there, and what it said last.
    fn why(&mut self) -> String {
        let state = match self.child.try_wait() {
            Ok(None) => "it is running".to_string(),
            Ok(Some(status)) => format!("it ended with {status}"),
            Err(e) => format!("its process cannot be asked: {e}"),
        };
        let log = std::fs::read_to_string(&self.log).unwrap_or_default();
        let lines: Vec<&str> = log.lines().collect();
        let last = lines[lines.len().saturating_sub(20)..].join("\n");
        format!("{state}, and said:\n{last}")
    }
}

struct Cluster {
    members: Vec<Member>,
    dir: PathBuf,
}

fn run(args: &[String], log: &Path) -> std::io::Result<Child> {
    let log = File::options().create(true).append(true).open(log)?;
    Command::new("etcd")
        .args(args)
        .stdout(Stdio::null())
        .stderr(log)
        .spawn()
}

/// Ports that no connection is given as its own end.
///
/// A member that is away leaves its ports free for some seconds. One out of the
/// range the kernel takes for connections can be in use when it comes back, and
/// etcd then ends with "address already in use".
fn ports(wanted: usize) -> Vec<TcpListener> {
    let range = std::fs::read_to_string("/proc/sys/net/ipv4/ip_local_port_range").unwrap();
    let mut ends = range.split_whitespace().map(|n| n.parse::<u16>().unwrap());
    let (first, last) = (ends.next().unwrap(), ends.next().unwrap());
    let mut outside: Vec<u16> = (10_000..=u16::MAX)
        .filter(|port| !(first..=last).contains(port))
        .collect();
    assert!(
        outside.len() >= wanted,
        "connections may use {first}-{last}"
    );
    // Not the same ones as a run beside this one.
    let start = std::process::id() as usize * 97 % outside.len();
    outside.rotate_left(start);
    let free = outside
        .into_iter()
        .filter_map(|port| TcpListener::bind(("127.0.0.1", port)).ok());
    let held: Vec<_> = free.take(wanted).collect();
    assert_eq!(held.len(), wanted, "no free ports outside {first}-{last}");
    held
}

/// Write now and then, as a cell always does.
///
/// A member that was away for long is sent a snapshot, and etcd 3.6 counts what
/// came with it as applied only when it applies the next entry. Until then it
/// refuses its own announcement ("too many requests") and serves no client. In a
/// cluster in which nobody writes that has no end.
async fn keep_writing(endpoint: String) {
    let mut client = etcd_client::Client::connect([endpoint], None)
        .await
        .expect("a member that was there all the time");
    loop {
        // One may fail, when the member that comes back starts an election.
        if let Err(e) = client.put("/in-use", "", None).await {
            println!("a write beside the member that comes back: {e}");
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

impl Cluster {
    /// `None` only without an etcd, and only when that was said to be fine.
    async fn start() -> Option<Self> {
        for attempt in 0..10 {
            let dir = std::env::temp_dir().join(format!(
                "velstra-outage-{}-{attempt}-{:?}",
                std::process::id(),
                Instant::now()
            ));
            // Held together, so that no two of them are the same port.
            let held = ports(6);
            let port = |i: usize| held[i].local_addr().unwrap().port();
            let peers = [port(3), port(4), port(5)];
            let clients = [port(0), port(1), port(2)];
            drop(held);
            let cluster: Vec<String> = peers
                .iter()
                .enumerate()
                .map(|(i, p)| format!("m{i}=http://127.0.0.1:{p}"))
                .collect();
            std::fs::create_dir_all(&dir).unwrap();
            let mut members = Vec::new();
            for i in 0..3 {
                let log = dir.join(format!("m{i}.log"));
                let endpoint = format!("http://127.0.0.1:{}", clients[i]);
                let peer = format!("http://127.0.0.1:{}", peers[i]);
                let args = vec![
                    format!("--name=m{i}"),
                    format!("--data-dir={}", dir.join(format!("m{i}")).display()),
                    format!("--listen-client-urls={endpoint}"),
                    format!("--advertise-client-urls={endpoint}"),
                    format!("--listen-peer-urls={peer}"),
                    format!("--initial-advertise-peer-urls={peer}"),
                    format!("--initial-cluster={}", cluster.join(",")),
                    format!("--initial-cluster-token={}", dir.display()),
                    "--log-level=error".into(),
                    "--unsafe-no-fsync".into(),
                ];
                match run(&args, &log) {
                    Ok(child) => members.push(Member {
                        child,
                        args,
                        endpoint,
                        log,
                    }),
                    Err(e) if std::env::var_os("VELSTRA_ETCD_OPTIONAL").is_some() => {
                        eprintln!("skipped: no etcd to run: {e}");
                        return None;
                    }
                    Err(e) => panic!(
                        "these need etcd on PATH ({e}); VELSTRA_ETCD_OPTIONAL=1 accepts the gap"
                    ),
                }
            }
            let cluster = Self { members, dir };
            if cluster.all_answer().await {
                return Some(cluster);
            }
        }
        panic!("no three-member etcd came up in ten attempts");
    }

    async fn all_answer(&self) -> bool {
        for member in &self.members {
            if member.answers().await.is_err() {
                return false;
            }
        }
        true
    }

    async fn store(&self) -> EtcdStore {
        let endpoints: Vec<&str> = self.members.iter().map(|m| m.endpoint.as_str()).collect();
        EtcdStore::connect(endpoints)
            .await
            .expect("all three answer")
    }

    fn signal(&self, member: usize, signal: &str) {
        let pid = self.members[member].child.id().to_string();
        let sent = Command::new("kill").args([signal, &pid]).status().unwrap();
        assert!(sent.success(), "kill {signal} {pid}");
    }

    /// Where another member is reached whose process is there.
    fn running_beside(&mut self, member: usize) -> String {
        let others = self.members.iter_mut().enumerate();
        let mut others = others.filter(|(i, _)| *i != member).map(|(_, m)| m);
        others
            .find_map(|m| {
                m.child
                    .try_wait()
                    .unwrap()
                    .is_none()
                    .then(|| m.endpoint.clone())
            })
            .expect("another member runs")
    }

    /// Undo what `signal` did.
    async fn bring_back(&mut self, member: usize, signal: &str) {
        if signal == "-STOP" {
            self.signal(member, "-CONT");
        } else {
            let member = &mut self.members[member];
            member.child.wait().unwrap();
            member.child = run(&member.args, &member.log).unwrap();
        }
        let beside = self.running_beside(member);
        let back = tokio::select! {
            back = self.members[member].takes_a_write() => back,
            () = keep_writing(beside) => unreachable!("it writes until it is dropped"),
        };
        if let Err(last) = back {
            let why = self.members[member].why();
            panic!("m{member} did not come back: {last}; {why}");
        }
    }
}

impl Drop for Cluster {
    fn drop(&mut self) {
        for member in &mut self.members {
            let _ = member.child.kill();
            let _ = member.child.wait();
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[derive(Default, Debug)]
struct Written {
    made: Vec<String>,
    unsure: Vec<String>,
    /// The most of those that one writer has.
    unsure_of_one: usize,
    refused: Vec<String>,
    longest: Duration,
    /// When the last write that failed was begun.
    last_failed: Option<Instant>,
    /// How long after the member went that was.
    settled: Duration,
}

impl Written {
    fn assert_open_at_most(&self, each: usize) {
        assert!(
            self.unsure_of_one <= each,
            "one writer has {} open: {:?}",
            self.unsure_of_one,
            self.unsure
        );
    }
}

/// Write until told to stop, half of it with a compare and half without.
async fn write(store: EtcdStore, prefix: String, stop: Arc<AtomicBool>) -> Written {
    let mut written = Written::default();
    for n in 0.. {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let key = format!("{prefix}{n}");
        let expect = if n % 2 == 0 {
            Expect::Absent
        } else {
            Expect::Any
        };
        let started = Instant::now();
        let result = store.put(&key, VALUE.to_vec(), expect).await;
        written.longest = written.longest.max(started.elapsed());
        if result.is_err() {
            written.last_failed = Some(started);
        }
        match result {
            Ok(_) => written.made.push(key),
            Err(StoreError::Unavailable {
                may_be_done: true,
                why,
            }) => {
                println!("{key} may be done: {why}");
                written.unsure.push(key);
            }
            Err(StoreError::Unavailable {
                may_be_done: false, ..
            }) => written.refused.push(key),
            Err(other) => panic!("{key}: {other}"),
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    written
}

/// How often a round is made again that measured something else.
const ROUNDS: usize = 5;

/// [`through`], in a round in which nothing but that member went away.
///
/// On a machine that has too much to do, one of the two that are left can stand
/// still as well, and then there is no majority for a while. That is another
/// outage, with a time to settle of its own. What a round says about the writes
/// holds in any case; how long they may take is judged in one without.
async fn alone_through(
    cluster: &mut Cluster,
    round: &str,
    member: usize,
    signal: &str,
    long: u64,
) -> Written {
    for again in 0..ROUNDS {
        let round = format!("{round}-{again}");
        let (written, steady) = through(cluster, &round, member, signal, long).await;
        if steady {
            assert!(
                written.settled < SETTLED,
                "a write begun {:?} later still failed",
                written.settled
            );
            return written;
        }
        println!("{round} m{member}: the two that are left stood still as well, so once more");
        cluster.bring_back(member, signal).await;
    }
    panic!(
        "in {ROUNDS} rounds the two that were left stood still as well: this machine is too slow"
    );
}

/// How long etcd's members wait for their leader before they elect another.
const ELECTION: Duration = Duration::from_secs(1);

/// The leader and the term this member has from two elections after `gone` on, if
/// it answers all the time and they stay the same.
///
/// Over a connection of its own: this is about etcd and not about the store.
async fn one_leader(endpoint: String, gone: Instant, stop: Arc<AtomicBool>) -> Option<(u64, u64)> {
    let connected = etcd_client::Client::connect([&endpoint], None);
    let mut client = tokio::time::timeout(ELECTION, connected).await.ok()?.ok()?;
    let mut has = None;
    while !stop.load(Ordering::Relaxed) || has.is_none() {
        let answer = tokio::time::timeout(ELECTION, client.status());
        let status = answer.await.ok()?.ok()?;
        let says = (status.leader(), status.raft_term());
        if gone.elapsed() > 3 * ELECTION && (says.0 == 0 || *has.get_or_insert(says) != says) {
            return None;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    has
}

/// Write through one member going away, then hold what was said against what
/// the store has. And whether the other two were there all the time.
async fn through(
    cluster: &mut Cluster,
    round: &str,
    member: usize,
    signal: &str,
    long: u64,
) -> (Written, bool) {
    let store = cluster.store().await;
    let prefix = format!("/{round}/{member}/");
    let from = store.revision().await.unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let writers: Vec<_> = (0..WRITERS)
        .map(|w| tokio::spawn(write(store.clone(), format!("{prefix}{w}-"), stop.clone())))
        .collect();
    tokio::time::sleep(Duration::from_millis(500)).await;
    cluster.signal(member, signal);
    // Told to stop, a leader first looks for a successor, for up to seven
    // seconds, and serves until it has one. It is gone when its process is.
    if signal != "-STOP" {
        let child = &mut cluster.members[member].child;
        while child.try_wait().unwrap().is_none() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
    let gone = Instant::now();
    let seen_enough = Arc::new(AtomicBool::new(false));
    let beside = cluster.members.iter().enumerate();
    let left: Vec<_> = beside
        .filter(|(i, _)| *i != member)
        .map(|(_, m)| one_leader(m.endpoint.clone(), gone, seen_enough.clone()))
        .map(tokio::spawn)
        .collect();
    tokio::time::sleep(Duration::from_secs(long)).await;
    stop.store(true, Ordering::Relaxed);
    let mut all = Written::default();
    for writer in writers {
        let one = writer.await.unwrap();
        all.made.extend(one.made);
        all.unsure_of_one = all.unsure_of_one.max(one.unsure.len());
        all.unsure.extend(one.unsure);
        all.refused.extend(one.refused);
        all.longest = all.longest.max(one.longest);
        all.last_failed = all.last_failed.max(one.last_failed);
    }
    println!(
        "{round} m{member}: {} made, {} unsure, {} refused, longest {:?}",
        all.made.len(),
        all.unsure.len(),
        all.refused.len(),
        all.longest
    );

    // Watched until the last write has ended.
    seen_enough.store(true, Ordering::Relaxed);
    let mut leaders = Vec::new();
    for member in left {
        leaders.push(member.await.unwrap());
    }
    let steady = leaders[0].is_some() && leaders[0] == leaders[1];
    // What matters most: the outage of one member ends for its clients while the
    // member is still away.
    all.settled = all
        .last_failed
        .map(|at| at.saturating_duration_since(gone))
        .unwrap_or_default();
    let times = history(&store, &prefix, from).await;
    for key in &all.made {
        assert_eq!(times.get(key), Some(&1), "{key} was reported as written");
    }
    for key in &all.unsure {
        assert!(
            times.get(key).is_none_or(|n| *n == 1),
            "{key} was written twice"
        );
    }
    for key in &all.refused {
        assert_eq!(times.get(key), None, "{key} was reported as not written");
    }
    (all, steady)
}

/// How often each key under `prefix` was written since `from`.
async fn history(
    store: &EtcdStore,
    prefix: &str,
    from: velstra_cloud_model::meta::Revision,
) -> BTreeMap<String, usize> {
    let end = format!("{prefix}~end");
    store.put(&end, vec![], Expect::Any).await.unwrap();
    let mut times = BTreeMap::new();
    let mut at = from;
    'watching: loop {
        // A long history overruns a watcher, which then starts where it was.
        let mut events = store.watch(prefix, Some(at));
        while let Some(event) = events.recv().await {
            at = event.revision();
            let Event::Put(entry) = event else {
                panic!("nothing here is deleted")
            };
            if entry.key == end {
                break 'watching;
            }
            assert_eq!(entry.value, VALUE, "{} was written in part", entry.key);
            *times.entry(entry.key).or_insert(0) += 1;
        }
    }
    times
}

/// What a member that is gone at once may leave open, for each writer: the write
/// that was on the connection, and when that member led, the next one, which another
/// member passed on to a leader it did not yet know was gone. Nobody can tell what
/// became of those. They are reported as such, and nothing after them.
const LEFT_OPEN: usize = 2;

/// And one that is stopped: the write that was on the connection.
const LEFT_OPEN_WHEN_STOPPED: usize = 1;

/// When nothing may fail any more: past etcd's election, which takes one to two
/// seconds, and past giving up on a silent member, which takes three.
const SETTLED: Duration = Duration::from_secs(5);

/// A member that stops first finishes what it has, so hardly anything is left open.
///
/// One write of each writer may be. When that member led, etcd drops what reaches it
/// during the hand-over and says so as "request timed out". When it did not, it may
/// close the connection under a write that has just been sent, and whether that was
/// still made cannot be told from here. "May be done" is then the true answer. What
/// is not allowed is a second one, or one that is said to have failed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_member_that_is_stopped_leaves_one_write_of_each_writer_open_at_most() {
    let _alone = ALONE.lock().await;
    let Some(mut cluster) = Cluster::start().await else {
        return;
    };
    for member in 0..3 {
        let written = alone_through(&mut cluster, "stopped", member, "-TERM", 8).await;
        assert!(written.made.len() > 100);
        assert_eq!(written.refused.len(), 0);
        written.assert_open_at_most(LEFT_OPEN_WHEN_STOPPED);
        cluster.bring_back(member, "-TERM").await;
    }
}

/// Killed, it takes with it what it had not answered.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_member_that_is_killed_costs_no_more_than_the_writes_it_had() {
    let _alone = ALONE.lock().await;
    let Some(mut cluster) = Cluster::start().await else {
        return;
    };
    for member in 0..3 {
        let written = alone_through(&mut cluster, "killed", member, "-KILL", 10).await;
        written.assert_open_at_most(LEFT_OPEN);
        assert_eq!(written.refused.len(), 0);
        assert!(
            written.longest < Duration::from_secs(9),
            "{:?}",
            written.longest
        );
        cluster.bring_back(member, "-KILL").await;
    }
}

/// Paused, it is a member behind a pulled cable: connected and silent.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_member_that_goes_silent_delays_a_write_and_does_not_hold_it() {
    let _alone = ALONE.lock().await;
    let Some(mut cluster) = Cluster::start().await else {
        return;
    };
    for member in 0..3 {
        let written = alone_through(&mut cluster, "paused", member, "-STOP", 12).await;
        written.assert_open_at_most(LEFT_OPEN);
        assert_eq!(written.refused.len(), 0);
        assert!(
            written.longest < Duration::from_secs(9),
            "{:?}",
            written.longest
        );
        cluster.bring_back(member, "-STOP").await;
    }
}

/// Without a majority nobody can write, and that is said and not waited for.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn without_a_majority_a_write_is_refused_and_nothing_is_written() {
    let _alone = ALONE.lock().await;
    let Some(mut cluster) = Cluster::start().await else {
        return;
    };
    let store = cluster.store().await;
    cluster.signal(0, "-TERM");
    cluster.signal(1, "-TERM");
    // A member finishes what it has before it goes, and until then there is a
    // majority. Then long enough for the last one to notice that it is alone.
    for member in &mut cluster.members[..2] {
        member.child.wait().unwrap();
    }
    tokio::time::sleep(Duration::from_secs(4)).await;
    let started = Instant::now();
    let error = store
        .put("/alone", b"x".to_vec(), Expect::Absent)
        .await
        .unwrap_err();
    assert!(
        matches!(
            error,
            StoreError::Unavailable {
                may_be_done: false,
                ..
            }
        ),
        "{error}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(8),
        "{:?}",
        started.elapsed()
    );
    cluster.bring_back(0, "-TERM").await;
    assert_eq!(store.get("/alone").await.unwrap(), None);
    store
        .put("/alone", b"x".to_vec(), Expect::Absent)
        .await
        .unwrap();
}

/// A watch on a member that goes silent ends, so that its reader lists again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_watch_does_not_outlive_its_member() {
    let _alone = ALONE.lock().await;
    let Some(mut cluster) = Cluster::start().await else {
        return;
    };
    for signal in ["-TERM", "-STOP"] {
        for member in 0..3 {
            let store = cluster.store().await;
            let writer = cluster.store().await;
            let from = store.revision().await.unwrap();
            let mut events = store.watch("/watched/", Some(from));
            cluster.signal(member, signal);
            let started = Instant::now();
            let mut n = 0;
            // Either it was another member's and goes on, or it ends.
            let ended = loop {
                n += 1;
                let key = format!("/watched/{signal}/{member}/{n}");
                let _ = writer.put(&key, vec![], Expect::Any).await;
                match tokio::time::timeout(Duration::from_secs(1), events.recv()).await {
                    Ok(None) => break true,
                    Ok(Some(_)) if started.elapsed() > Duration::from_secs(4) => break false,
                    _ => {}
                }
                assert!(
                    started.elapsed() < Duration::from_secs(20),
                    "a watch neither delivers nor ends"
                );
                tokio::time::sleep(Duration::from_millis(100)).await;
            };
            println!(
                "watch, m{member} {signal}: ended={ended} after {:?}",
                started.elapsed()
            );
            cluster.bring_back(member, signal).await;
        }
    }
}
