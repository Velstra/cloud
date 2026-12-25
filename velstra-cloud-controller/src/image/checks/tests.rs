use std::sync::atomic::{AtomicUsize, Ordering};

use tokio::sync::Semaphore;

use super::*;

/// A server for each word a URL may hold: `slow` answers once it is let, `broken`
/// panics, and any other is there at once.
struct Servers {
    slow: Semaphore,
    begun: AtomicUsize,
}

impl Verify for Servers {
    async fn verify(&self, url: &str, _: &Digest, size_bytes: u64, _: ImageFormat) -> Outcome {
        self.begun.fetch_add(1, Ordering::SeqCst);
        if url.contains("slow") {
            self.slow.acquire().await.unwrap().forget();
        }
        assert!(!url.contains("broken"));
        match url.contains("bad") {
            true => Err("not what it says".into()),
            false => Ok(size_bytes),
        }
    }
}

fn checks() -> Arc<Checks<Servers>> {
    Checks::new(Arc::new(Servers {
        slow: Semaphore::new(0),
        begun: AtomicUsize::new(0),
    }))
}

fn at(url: &str) -> Asked {
    Asked {
        url: url.into(),
        digest: Digest::parse(&format!("sha256:{}", "a".repeat(64))).unwrap(),
        size_bytes: 7,
        format: ImageFormat::Raw,
    }
}

/// Ask until this one has ended.
async fn outcome(checks: &Arc<Checks<Servers>>, name: &str, project: &str, url: &str) -> Outcome {
    let ended = async {
        loop {
            if let Standing::Ended(outcome) = checks.ask(name, project, at(url)) {
                return outcome;
            }
            checks.moved().await;
        }
    };
    let in_time = tokio::time::timeout(Duration::from_secs(20), ended).await;
    in_time.expect("it ends")
}

fn begun(checks: &Checks<Servers>) -> usize {
    checks.verifier.begun.load(Ordering::SeqCst)
}

#[tokio::test]
async fn a_project_with_slow_servers_waits_for_them_alone() {
    let checks = checks();
    let standing = |name: &str| checks.ask(name, "projects/p1", at("slow"));
    assert_eq!(standing("a"), Standing::Running);
    assert_eq!(standing("b"), Standing::Running);
    assert_eq!(standing("c"), Standing::Waiting);
    assert_eq!(standing("a"), Standing::Running);

    assert_eq!(outcome(&checks, "x", "projects/p2", "fast").await, Ok(7));
    assert_eq!(outcome(&checks, "y", "", "fast").await, Ok(7));
    assert_eq!(standing("c"), Standing::Waiting);

    // And the next of its own has its turn once one of them is there.
    checks.verifier.slow.add_permits(3);
    for name in ["a", "b", "c"] {
        assert_eq!(outcome(&checks, name, "projects/p1", "slow").await, Ok(7));
    }
    assert_eq!(begun(&checks), 5);
}

#[tokio::test]
async fn the_cell_reads_no_more_than_it_has_places_for() {
    let checks = checks();
    let ask = |n: usize, project: usize| {
        checks.ask(
            &format!("i{n}"),
            &format!("projects/p{project}"),
            at("slow"),
        )
    };
    for n in 0..IN_THE_CELL {
        assert_eq!(ask(n, n / OF_ONE_PROJECT), Standing::Running);
    }
    // One project asks for two, and then another for one.
    assert_eq!(ask(100, 100), Standing::Waiting);
    assert_eq!(ask(101, 100), Standing::Waiting);
    assert_eq!(ask(102, 102), Standing::Waiting);

    // The first that asked goes first, and then the one that has none yet.
    checks.forget("i0");
    assert_eq!(ask(100, 100), Standing::Running);
    checks.forget("i2");
    assert_eq!(ask(101, 100), Standing::Waiting);
    assert_eq!(ask(102, 102), Standing::Running);
}

/// What was read before the image changed says nothing about it now.
#[tokio::test]
async fn an_image_that_changes_is_read_anew() {
    let checks = checks();
    assert_eq!(checks.ask("a", "", at("slow")), Standing::Running);
    let bad = outcome(&checks, "a", "", "bad").await;
    assert_eq!(bad, Err("not what it says".into()));
    assert_eq!(outcome(&checks, "a", "", "fast").await, Ok(7));

    // Not even when the first ends after the second has begun.
    let first = checks.jobs().of["a"].nth;
    assert_eq!(checks.ask("a", "", at("slow")), Standing::Running);
    checks.has_ended("a".into(), first, Ok(1));
    assert_eq!(checks.ask("a", "", at("slow")), Standing::Running);
}

#[tokio::test(start_paused = true)]
async fn an_outcome_is_the_answer_for_a_while() {
    let checks = checks();
    for _ in 0..3 {
        assert!(outcome(&checks, "a", "", "bad").await.is_err());
    }
    assert_eq!(begun(&checks), 1);
    tokio::time::advance(REMEMBERED).await;
    assert!(outcome(&checks, "a", "", "bad").await.is_err());
    assert_eq!(begun(&checks), 2);
    assert!(REMEMBERED < crate::LoopConfig::default().resync);
}

#[tokio::test]
async fn one_that_breaks_off_gives_its_place_up() {
    let checks = checks();
    let broken = outcome(&checks, "a", "", "broken").await;
    assert!(broken.unwrap_err().contains("broken off"));
    assert!(checks.jobs().running().is_empty());
}

#[tokio::test]
async fn what_nobody_needs_any_more_is_stopped() {
    let checks = checks();
    for name in ["a", "b", "c"] {
        checks.ask(name, "", at("slow"));
    }
    let until_held_by = async |held: usize| {
        let there = async {
            while Arc::strong_count(&checks.verifier) != held {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        let in_time = tokio::time::timeout(Duration::from_secs(20), there).await;
        in_time.expect("the others have let go");
    };
    until_held_by(3).await;
    checks.forget_all();
    until_held_by(1).await;
    assert!(checks.jobs().of.is_empty());
}

/// All of them are asked about after a restart, and the loop has the other images of
/// the cell to look at. It takes well under a second, and minutes when what runs is
/// counted anew for each that waits.
#[tokio::test]
async fn thousands_of_one_project_do_not_hold_up_the_loop() {
    let checks = checks();
    let began = std::time::Instant::now();
    let ask = |n: usize| checks.ask(&format!("i{n}"), "projects/p1", at("slow"));
    let standing: Vec<_> = (0..3000).map(ask).collect();
    let took = began.elapsed();
    assert!(took < Duration::from_secs(20), "{took:?}");

    let running = |standing: &&Standing| **standing == Standing::Running;
    assert_eq!(standing.iter().filter(running).count(), OF_ONE_PROJECT);
    let other = checks.ask("x", "projects/p2", at("fast"));
    assert_eq!(other, Standing::Running);
}
