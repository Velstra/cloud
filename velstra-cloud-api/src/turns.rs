//! Changes to a cell are judged one after another.
//!
//! Whether a create or a change is allowed is counted from what exists: a
//! quota, a disk's holder, a free address. So each one is committed against a
//! watermark over all of that, and of two that were judged against the same
//! cell only the first goes through. The second has to be judged again, from the
//! beginning, against the cell the first one left.
//!
//! That is what this does. It used to be the client's to do, who was told that
//! "the object has moved on" about an object nobody had touched: of six machines
//! registered at once, three were refused.
//!
//! Within one process the attempts take turns, so that they are not each
//! other's reason to fail. The other API servers of the cell are not in the
//! line, and neither are its controllers, so an attempt can still be outpaced.

use std::{
    hash::{BuildHasher, Hasher},
    time::Duration,
};

use tokio::time::{Instant, sleep, timeout};

use crate::error::ApiResult;

/// How long to wait for a turn. After that the attempt is made without one: the
/// line may be standing behind a store that does not answer, and whoever is in
/// it should find that out at the same time and not one after the other.
const TURN: Duration = Duration::from_secs(3);

/// How long a change is judged again before its sender is told to come back.
const PATIENCE: Duration = Duration::from_secs(15);

const FIRST_PAUSE_MS: u64 = 8;
const LONGEST_PAUSE_MS: u64 = 250;

#[derive(Default)]
pub(crate) struct Turns(tokio::sync::Mutex<()>);

impl Turns {
    /// The answer of `attempt`, made again for as long as other changes come
    /// first. Every other error, a conflict on the object itself among them, is
    /// the answer.
    pub async fn judged<T, F>(&self, attempt: impl Fn() -> F) -> ApiResult<T>
    where
        F: Future<Output = ApiResult<T>>,
    {
        let started = Instant::now();
        let mut pause = FIRST_PAUSE_MS;
        loop {
            let answer = {
                let _turn = timeout(TURN, self.0.lock()).await.ok();
                attempt().await
            };
            match answer {
                Err(e) if e.outpaced && started.elapsed() < PATIENCE => {
                    // Two servers that lost to each other must not meet again.
                    sleep(Duration::from_millis(1 + anything() % pause)).await;
                    pause = (pause * 2).min(LONGEST_PAUSE_MS);
                }
                answer => return answer,
            }
        }
    }
}

fn anything() -> u64 {
    std::hash::RandomState::new().build_hasher().finish()
}
