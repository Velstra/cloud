//! Which member of the etcd cluster a call goes to, and when to try another.
//!
//! etcd's client spreads requests over all the members it was given, and keeps
//! giving a member that is down its share: with one of three stopped, the cell
//! had its quorum and a good part of all writes failed. So this keeps one
//! client per member and one member in use. When that one stops answering, the
//! next is used, and it stays in use: a member that is down is asked again only
//! when the others are down too.
//!
//! A read can be repeated anywhere. A write can only be repeated when it is
//! certain that nobody has it ([`never_sent`]). A write whose answer was lost
//! may have been made, and making it again is the caller's decision.

use std::{
    error::Error as _,
    future::Future,
    hash::{BuildHasher, Hasher},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use etcd_client::Client;
use tokio::time::{Instant, sleep, timeout};

use crate::StoreError;

/// How long a call waits before its member is asked whether it is there at all.
///
/// The question is one a member answers by itself, without the others and
/// without its log. A busy member does that in milliseconds even while a write
/// waits for its quorum; one whose cable was pulled never does.
const PATIENCE: Duration = Duration::from_secs(1);

/// How long the answer may take before later calls go to another member. Being
/// wrong about this costs nothing: the call itself goes on waiting.
const HESITATION: Duration = Duration::from_millis(500);

/// How long it may take after that before the call is given up. Being wrong
/// about this loses the answer to a write, so it is long for a question that
/// needs no more than the member's processor.
const LAST_CHANCE: Duration = Duration::from_millis(1500);

/// How long to look for a member that takes the call. Longer than an election,
/// during which every member refuses, and short enough that an outage of the
/// whole store is an answer and not a wait.
const LOOK_FOR: Duration = Duration::from_secs(5);

const FIRST_PAUSE: Duration = Duration::from_millis(100);
const LONGEST_PAUSE: Duration = Duration::from_secs(1);

/// Why a call has no result.
#[derive(Debug)]
pub(super) enum Failed {
    Etcd(etcd_client::Error),
    /// The connection stands and nothing comes back on it.
    Silent,
}

impl Failed {
    /// Whether it is certain that no member has the request.
    fn never_sent(&self) -> bool {
        match self {
            Self::Etcd(error) => never_sent(error),
            Self::Silent => false,
        }
    }

    /// Whether another member may do better.
    ///
    /// Not when this one answered that the cluster was too slow for it: the
    /// others wait for the same leader, and one of them may be what is wrong.
    fn go_elsewhere(&self) -> bool {
        match self {
            Self::Etcd(error) => unavailable(error) && !waited_for_the_others(error),
            Self::Silent => true,
        }
    }

    /// Whether this is an outage, and not about the request.
    fn unavailable(&self) -> bool {
        match self {
            Self::Etcd(error) => unavailable(error),
            Self::Silent => true,
        }
    }
}

impl std::fmt::Display for Failed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Etcd(error) => write!(f, "{error}"),
            Self::Silent => write!(f, "the member stopped answering"),
        }
    }
}

impl From<Failed> for StoreError {
    fn from(failed: Failed) -> Self {
        if failed.unavailable() {
            Self::Unavailable {
                may_be_done: !failed.never_sent(),
                why: failed.to_string(),
            }
        } else {
            Self::Backend(failed.to_string())
        }
    }
}

/// The cluster, as one client per member. Clones share which one is in use.
#[derive(Clone)]
pub(super) struct Members {
    clients: Arc<[Client]>,
    in_use: Arc<AtomicUsize>,
}

impl Members {
    /// Starts anywhere, so that the processes of a cell do not all lean on the
    /// member its settings name first.
    pub fn new(clients: Vec<Client>) -> Self {
        let anywhere = std::hash::RandomState::new().build_hasher().finish() as usize;
        let start = anywhere % clients.len().max(1);
        Self {
            clients: clients.into(),
            in_use: Arc::new(AtomicUsize::new(start)),
        }
    }

    pub fn current(&self) -> (usize, Client) {
        let index = self.in_use.load(Ordering::Relaxed);
        (index, self.clients[index].clone())
    }

    /// Use the member after `index`, unless somebody already moved on from it.
    pub fn leave(&self, index: usize) {
        let next = (index + 1) % self.clients.len();
        let moved = self
            .in_use
            .compare_exchange(index, next, Ordering::Relaxed, Ordering::Relaxed);
        if moved.is_ok() && next != index {
            tracing::warn!(from = index, to = next, "using another member of the store");
        }
    }

    /// A call that changes nothing when it is made twice.
    pub async fn repeatable<T, F, Fut>(&self, call: F) -> Result<T, Failed>
    where
        F: FnMut(Client) -> Fut,
        Fut: Future<Output = Result<T, etcd_client::Error>>,
    {
        self.find(call, Failed::unavailable).await
    }

    /// A call that must be made once at most.
    pub async fn once<T, F, Fut>(&self, call: F) -> Result<T, Failed>
    where
        F: FnMut(Client) -> Fut,
        Fut: Future<Output = Result<T, etcd_client::Error>>,
    {
        self.find(call, Failed::never_sent).await
    }

    async fn find<T, F, Fut>(
        &self,
        mut call: F,
        may_repeat: impl Fn(&Failed) -> bool,
    ) -> Result<T, Failed>
    where
        F: FnMut(Client) -> Fut,
        Fut: Future<Output = Result<T, etcd_client::Error>>,
    {
        let started = Instant::now();
        let mut pause = FIRST_PAUSE;
        let mut asked = 0;
        loop {
            let (index, client) = self.current();
            let failed = match self.ask(index, &client, call(client.clone())).await {
                Ok(answer) => return Ok(answer),
                Err(failed) => failed,
            };
            if failed.go_elsewhere() {
                self.leave(index);
            }
            if !may_repeat(&failed) || started.elapsed() >= LOOK_FOR {
                return Err(failed);
            }
            tracing::debug!(error = %failed, "asking the store again");
            // The others at once, and only then a pause: with one member down
            // there is nothing to wait for.
            asked += 1;
            if asked % self.clients.len() == 0 {
                sleep(pause).await;
                pause = (pause * 2).min(LONGEST_PAUSE);
            }
        }
    }

    /// Wait for `call`, for as long as its member shows that it is there.
    async fn ask<T>(
        &self,
        index: usize,
        client: &Client,
        call: impl Future<Output = Result<T, etcd_client::Error>>,
    ) -> Result<T, Failed> {
        tokio::pin!(call);
        loop {
            if let Ok(answer) = timeout(PATIENCE, &mut call).await {
                return answer.map_err(Failed::Etcd);
            }
            tokio::select! {
                biased;
                answer = &mut call => return answer.map_err(Failed::Etcd),
                there = self.is_there(index, client) => if !there {
                    return Err(Failed::Silent);
                },
            }
        }
    }

    /// Whether the member answers for itself. Later calls stop going to it
    /// before that is certain.
    async fn is_there(&self, index: usize, client: &Client) -> bool {
        let answer = says_anything(client);
        tokio::pin!(answer);
        if let Ok(there) = timeout(HESITATION, &mut answer).await {
            return there;
        }
        self.leave(index);
        timeout(LAST_CHANCE, answer).await.unwrap_or(false)
    }
}

/// Whether an answer comes back, a refusal included.
async fn says_anything(client: &Client) -> bool {
    match client.maintenance_client().status().await {
        Ok(_) => true,
        // A status that came over the wire has no cause on this side.
        Err(etcd_client::Error::GRpcStatus(status)) => status.source().is_none(),
        Err(_) => false,
    }
}

/// gRPC's stable wire codes.
const DEADLINE_EXCEEDED: i32 = 4;
const UNAVAILABLE: i32 = 14;

/// What a member says when it turns a request away without looking at it: it
/// knows no leader (which it only checks when asked to, see `with_require_leader`
/// in [`super::options`]), it came back and is still catching up, or it does not
/// vote yet. Another member will take the request.
///
/// By their words, because the second arrives with the code "unknown".
const TURNED_AWAY: [&str; 3] = [
    "etcdserver: no leader",
    "etcdserver: too many requests",
    "etcdserver: rpc not supported for learner",
];

fn turned_away(status: &tonic::Status) -> bool {
    status.source().is_none() && TURNED_AWAY.contains(&status.message())
}

/// The member took the request and the cluster did not finish it in time. These
/// are the answers during an election.
fn waited_for_the_others(error: &etcd_client::Error) -> bool {
    let etcd_client::Error::GRpcStatus(status) = error else {
        return false;
    };
    status.source().is_none()
        && [
            "etcdserver: request timed out",
            "etcdserver: leader changed",
        ]
        .iter()
        .any(|words| status.message().starts_with(words))
}

fn unavailable(error: &etcd_client::Error) -> bool {
    match error {
        etcd_client::Error::GRpcStatus(status) => {
            matches!(status.code() as i32, DEADLINE_EXCEEDED | UNAVAILABLE)
                // A connection that broke under the call. tonic has no one code
                // for that, and an answer from etcd never has a cause here.
                || status.source().is_some()
                || turned_away(status)
        }
        etcd_client::Error::TransportError(_) | etcd_client::Error::IoError(_) => true,
        _ => false,
    }
}

/// Whether `error` proves that etcd never had the request.
///
/// Three cases, and everything else counts as sent. There was no connection to
/// send it on; the connection closed before the request was put on it; or the
/// member turned it away unread. "Connection reset" and
/// "timed out" are not among them: those are the ones where it may be done.
pub(super) fn never_sent(error: &etcd_client::Error) -> bool {
    let etcd_client::Error::GRpcStatus(status) = error else {
        return false;
    };
    if status.source().is_none() {
        return turned_away(status);
    }
    let mut cause = status.source();
    while let Some(error) = cause {
        let canceled = error
            .downcast_ref::<hyper::Error>()
            .is_some_and(hyper::Error::is_canceled);
        if canceled || error.is::<tonic::ConnectError>() {
            return true;
        }
        cause = error.source();
    }
    false
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use etcd_client::Error;
    use tonic::Status;

    use super::*;

    async fn members(n: usize) -> Members {
        let mut clients = Vec::new();
        for _ in 0..n {
            // Port 1 answers nobody. The calls below never use the client.
            clients.push(Client::connect(["127.0.0.1:1"], None).await.unwrap());
        }
        Members::new(clients)
    }

    fn refused() -> Error {
        let io = std::io::Error::from(std::io::ErrorKind::ConnectionRefused);
        Error::GRpcStatus(Status::from_error(Box::new(tonic::ConnectError(io.into()))))
    }

    /// The connection broke with the request on it.
    fn lost() -> Error {
        let io = std::io::Error::from(std::io::ErrorKind::ConnectionReset);
        Error::GRpcStatus(Status::from_error(Box::new(io)))
    }

    fn said(code: tonic::Code, message: &str) -> Error {
        Error::GRpcStatus(Status::new(code, message))
    }

    /// Answers in this order, and the members that were asked.
    async fn play(
        members: &Members,
        write: bool,
        answers: Vec<Result<u8, Error>>,
    ) -> (Result<u8, Failed>, Vec<usize>) {
        let answers = Mutex::new(answers.into_iter());
        let asked = Mutex::new(Vec::new());
        let call = |_: Client| {
            asked.lock().unwrap().push(members.current().0);
            std::future::ready(answers.lock().unwrap().next().expect("asked too often"))
        };
        let result = if write {
            members.once(call).await
        } else {
            members.repeatable(call).await
        };
        (result, asked.into_inner().unwrap())
    }

    #[tokio::test]
    async fn a_refused_write_goes_to_the_next_member_and_stays_there() {
        let members = members(3).await;
        let start = members.current().0;
        let next = (start + 1) % 3;
        let (result, asked) = play(&members, true, vec![Err(refused()), Ok(1)]).await;
        assert_eq!(result.unwrap(), 1);
        assert_eq!(asked, [start, next]);
        let (_, asked) = play(&members, true, vec![Ok(2)]).await;
        assert_eq!(asked, [next], "the member that is down was asked again");
    }

    #[tokio::test]
    async fn a_write_that_may_be_done_is_not_made_again() {
        for (error, moves_on) in [
            (lost(), true),
            (
                said(tonic::Code::Unavailable, "etcdserver: server stopped"),
                true,
            ),
            (
                said(tonic::Code::DeadlineExceeded, "context deadline exceeded"),
                true,
            ),
            (
                said(tonic::Code::Unavailable, "etcdserver: request timed out"),
                false,
            ),
            (
                said(
                    tonic::Code::Unavailable,
                    "etcdserver: request timed out, possibly due to previous leader failure",
                ),
                false,
            ),
        ] {
            let members = members(3).await;
            let start = members.current().0;
            let (result, asked) = play(&members, true, vec![Err(error)]).await;
            let failed = result.unwrap_err();
            assert_eq!(asked.len(), 1);
            assert_eq!(members.current().0 != start, moves_on, "{failed}");
            assert!(
                matches!(
                    StoreError::from(failed),
                    StoreError::Unavailable {
                        may_be_done: true,
                        ..
                    }
                ),
                "the caller is told that it may be done"
            );
        }
    }

    #[tokio::test]
    async fn a_read_is_repeated_whatever_became_of_it() {
        let members = members(3).await;
        let answers = vec![Err(lost()), Err(refused()), Ok(7)];
        assert_eq!(play(&members, false, answers).await.0.unwrap(), 7);
    }

    #[tokio::test]
    async fn a_refusal_that_is_about_the_request_is_final() {
        for write in [true, false] {
            let members = members(3).await;
            let start = members.current().0;
            let error = said(
                tonic::Code::ResourceExhausted,
                "etcdserver: database space exceeded",
            );
            let (result, _) = play(&members, write, vec![Err(error)]).await;
            assert!(matches!(
                StoreError::from(result.unwrap_err()),
                StoreError::Backend(_)
            ));
            assert_eq!(members.current().0, start);
        }
    }

    /// A member that came back is one of these for a while, so a write that
    /// stopped there would fail after the outage and not during it.
    #[tokio::test]
    async fn a_write_that_was_turned_away_unread_is_repeated() {
        for (code, words) in [
            (tonic::Code::Unavailable, TURNED_AWAY[0]),
            (tonic::Code::Unknown, TURNED_AWAY[1]),
            (tonic::Code::FailedPrecondition, TURNED_AWAY[2]),
        ] {
            let members = members(3).await;
            let start = members.current().0;
            let (result, asked) = play(&members, true, vec![Err(said(code, words)), Ok(3)]).await;
            assert_eq!(result.unwrap(), 3);
            assert_eq!(asked, [start, (start + 1) % 3], "{words}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_store_that_is_gone_is_an_answer_and_not_a_wait() {
        let members = members(3).await;
        let started = Instant::now();
        let failed = members
            .once(|_| std::future::ready(Err::<(), _>(refused())))
            .await
            .unwrap_err();
        assert!(started.elapsed() < LOOK_FOR + LONGEST_PAUSE + LONGEST_PAUSE);
        assert!(matches!(
            StoreError::from(failed),
            StoreError::Unavailable {
                may_be_done: false,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn one_member_is_a_cluster_too() {
        let members = members(1).await;
        let answers = vec![Err(refused()), Ok(1)];
        assert_eq!(play(&members, true, answers).await.0.unwrap(), 1);
    }
}
