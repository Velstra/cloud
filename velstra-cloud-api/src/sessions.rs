//! Signing in, signing out, and the identity a request carries afterwards.
//!
//! ## Why this is not another collection
//!
//! [`Credential`] and [`Session`] are stored objects that the API deliberately
//! never serves. They are not in `COLLECTIONS`, so there is no `GET`, no `LIST`,
//! no `WATCH` and no proxy hop that can reach them — a password hash and a live
//! session cannot leak through a route that does not exist. Everything here
//! reaches them through a typed store directly, and every function that does is
//! in this file, which is a short enough list to audit.
//!
//! ## What a request costs
//!
//! One store read per request, for the session, plus one for the user — and the
//! user read is what makes disabling an account take effect immediately rather
//! than at the next expiry. That is two reads on a path that already does at
//! least one, and it is the price of revocation being a fact rather than a
//! promise. A cell that outgrows it caches the pair with a short TTL, and the
//! TTL is then exactly the window in which a disabled account still works —
//! which is a decision to make deliberately, not to arrive at by accident.
//!
//! ## What is deliberately not here
//!
//! **No refresh tokens.** A session that can mint another session is a
//! credential with a longer life than the one it came from, and the reason to
//! want one — not making people sign in again — is better served by a longer
//! session that can be revoked.
//!
//! **No lockout after N failures.** It is the obvious next thing and it is a
//! denial-of-service primitive: anyone who knows a username can lock its owner
//! out. Rate limiting the *caller* is the right shape and belongs in front of
//! the API, where it can see an address.

use std::sync::Arc;

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use velstra_cloud_model::{
    Observed,
    assignment::Assignee,
    identity::{
        AgentKind, Credential, CredentialSpec, CredentialStatus, NodeCredential,
        NodeCredentialSpec, NodeCredentialStatus, SESSION_LIFETIME_MS, SessionSpec, SessionStatus,
        User, UserSpec, UserStatus, check_password_strength, hash_password, new_node_token,
        new_session_token, session_is_live, token_digest, verify_password,
    },
    meta::{Meta, Placement, Timestamp},
    place::CellName,
    resources::Resource,
};
use velstra_cloud_store::{Store, StoreError, TypedStore, typed::TypedError};

use crate::{
    auth::{Account, Identity, TokenVerifier},
    error::{ApiError, ApiResult, Code},
};

/// The claim that says a subject may act anywhere in the cell.
///
/// Resolved once, at authentication, and carried on the [`Identity`] — rather
/// than read from the user record on every authorisation check. Authorisation
/// runs at the top of every entry point; a store read there would put one on the
/// hot path of every request, to answer a question whose answer cannot change
/// between the start and the end of the same request.
pub const CELL_ADMIN_SCOPE: &str = "cell-admin";

/// Whether an authenticated caller holds cell-wide authority.
pub fn is_cell_admin(who: &Identity) -> bool {
    who.scopes.iter().any(|s| s == CELL_ADMIN_SCOPE)
}

/// The prefix of the scope a node agent's token carries: `agent:node-a`.
///
/// A node token is not a cell operator and not a project subject — it is *the
/// agent for one node*, and that is the only thing it may act as. Carrying the
/// node in the scope, resolved once at authentication, is what lets the write
/// path build `Writer::agent(node)` without a second store read.
const NODE_SCOPE_PREFIX: &str = "agent:";

/// The same for the agent of a storage pool: `pool-agent:nvme`.
///
/// A scope of its own, because a pool and a node may have the same name and are
/// two machines' work: neither reports on what is the other's.
const POOL_SCOPE_PREFIX: &str = "pool-agent:";

/// The prefix of the scope a console ticket carries: `console:projects/p/instances/i`.
///
/// A ticket is **not** a way to act as the person it was minted for. It opens one
/// guest's serial line for one minute and can do nothing else — so it is written
/// as its own scope rather than by rebuilding that person's powers, which would
/// turn a ticket in a URL into a session key for the whole cell.
///
/// This is also why the ticket path does not carry `cell-admin` even when the
/// person who asked holds it. The permission question was answered at mint time,
/// against one machine; carrying it forward as "who they are" would answer a
/// different, much larger question.
pub const CONSOLE_SCOPE_PREFIX: &str = "console:";

/// The one guest an identity may stream, if it authenticated with a ticket.
///
/// `None` for every other caller, which is what makes the stream handler ask the
/// ordinary read question of them instead.
pub fn console_instance(who: &Identity) -> Option<&str> {
    who.scopes
        .iter()
        .find_map(|s| s.strip_prefix(CONSOLE_SCOPE_PREFIX))
}

/// The node or the pool an identity is the agent for, if it authenticated with the
/// token of one.
///
/// `None` for a person, a service account or an operator — none of which may
/// write status, and all of which read `None` here so the status path refuses
/// them by construction rather than by a second check.
pub fn agent(who: &Identity) -> Option<Assignee> {
    who.scopes.iter().find_map(|scope| {
        let node = scope.strip_prefix(NODE_SCOPE_PREFIX);
        let pool = scope.strip_prefix(POOL_SCOPE_PREFIX);
        node.map(|id| Assignee::Node(id.to_string()))
            .or_else(|| pool.map(|id| Assignee::Pool(id.to_string())))
    })
}

/// Whether an identity is an agent of either kind.
pub fn is_agent(who: &Identity) -> bool {
    agent(who).is_some()
}

/// Which kind of agent this is the name of.
fn kind_of(agent: &CellName) -> ApiResult<AgentKind> {
    [AgentKind::Node, AgentKind::Pool]
        .into_iter()
        .find(|kind| kind.collection() == agent.kind())
        .ok_or_else(|| ApiError::invalid(format!("{agent} has no agent")))
}

/// The scope of the agent a credential was made for.
fn scope_of(credential: &NodeCredentialSpec) -> String {
    let prefix = match credential.kind {
        AgentKind::Node => NODE_SCOPE_PREFIX,
        AgentKind::Pool => POOL_SCOPE_PREFIX,
    };
    format!("{prefix}{}", credential.node)
}

/// What a successful sign-in hands back.
///
/// camelCase on the wire, like every other body this API serves. A field that
/// arrived as `cell_admin` where the contract says `cellAdmin` reads as absent
/// to a console, and "absent" for this one means "not an operator" — so the
/// spelling decides what somebody is shown.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SignedIn {
    /// The bearer token. Returned **once**; only its digest is stored, so it
    /// cannot be recovered from the cell afterwards.
    pub token: String,
    pub subject: String,
    pub display_name: String,
    pub cell_admin: bool,
    pub expires_at: u64,
    /// For the audit line. Whoever signed in is not told.
    #[serde(skip)]
    pub account: Option<Account>,
}

/// The store handles for the two collections the API does not serve.
///
/// Cloned into the verifier and into the API, so both reach exactly the same
/// objects and neither can hold a stale idea of the other's.
#[derive(Clone)]
pub struct IdentityStore {
    users: TypedStore<UserSpec, UserStatus>,
    credentials: TypedStore<CredentialSpec, CredentialStatus>,
    sessions: TypedStore<SessionSpec, SessionStatus>,
    /// Per-node agent tokens, keyed by digest — the third collection the API
    /// stores and never serves, beside `credentials` and `sessions`.
    node_credentials: TypedStore<NodeCredentialSpec, NodeCredentialStatus>,
    service_credentials: TypedStore<
        velstra_cloud_model::identity::ServiceCredentialSpec,
        velstra_cloud_model::identity::ServiceCredentialStatus,
    >,
    /// To look up whom an agent's token was made for.
    store: Arc<dyn Store>,
    placement: Placement,
    /// Failed sign-ins, per username, for the throttle below. Behind an `Arc`
    /// because this store is cloned per request and the throttle has to be one
    /// count, not one per clone.
    attempts: Arc<std::sync::Mutex<std::collections::HashMap<String, Failures>>>,
}

/// How often one username has been guessed at wrong, and when.
#[derive(Clone, Copy)]
struct Failures {
    count: u32,
    last: std::time::Instant,
}

/// Failures older than this are forgotten: a wrong password this morning must
/// not slow an honest person down this afternoon.
const FORGET_AFTER: std::time::Duration = std::time::Duration::from_secs(15 * 60);
/// How many wrong answers cost nothing. Enough for a person with two passwords
/// in their head and a caps-lock key.
const FREE_TRIES: u32 = 5;
/// The longest anybody waits. Long enough to make guessing hopeless, short
/// enough that a locked-out operator is not locked out of an incident.
const LONGEST_WAIT: std::time::Duration = std::time::Duration::from_secs(300);
/// How many usernames the throttle remembers at once. A spray against ten
/// thousand invented names must not become a memory leak; past this the
/// oldest entries go, which costs those names their count and nothing else.
const MOST_TRACKED: usize = 10_000;

/// How long this username must wait, given how often it has been wrong.
///
/// Doubling from one second: the sixth wrong answer costs a second, the tenth
/// sixteen, and it is capped. A person who mistypes twice notices nothing; a
/// script gets four attempts a minute within a minute of starting, which is
/// the difference between guessing a password and not.
fn wait_after(count: u32) -> std::time::Duration {
    if count <= FREE_TRIES {
        return std::time::Duration::ZERO;
    }
    let doublings = (count - FREE_TRIES - 1).min(16);
    LONGEST_WAIT.min(std::time::Duration::from_secs(1u64 << doublings))
}

impl IdentityStore {
    pub fn new(store: Arc<dyn Store>, region: &str, cell: &str) -> Self {
        Self {
            users: TypedStore::new(store.clone(), cell, "users"),
            credentials: TypedStore::new(store.clone(), cell, "credentials"),
            sessions: TypedStore::new(store.clone(), cell, "sessions"),
            node_credentials: TypedStore::new(store.clone(), cell, "node-credentials"),
            service_credentials: TypedStore::new(store.clone(), cell, "service-credentials"),
            store,
            placement: Placement::new(region, cell),
            attempts: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
        }
    }

    /// Whether this username may be tried again yet, and how long if not.
    ///
    /// Keyed on the username as submitted, existing or not, so it tells an
    /// attacker nothing about which accounts are real. It is per username
    /// rather than per address on purpose: the address is not visible from
    /// here, and the attack this stops — guessing one account's password — is
    /// keyed on the account either way.
    fn too_soon(&self, username: &str) -> Option<std::time::Duration> {
        let mut attempts = self.attempts.lock().unwrap_or_else(|p| {
            self.attempts.clear_poison();
            p.into_inner()
        });
        let now = std::time::Instant::now();
        attempts.retain(|_, f| now.duration_since(f.last) < FORGET_AFTER);
        let f = attempts.get(username)?;
        let wait = wait_after(f.count);
        let waited = now.duration_since(f.last);
        (waited < wait).then(|| wait - waited)
    }

    /// Note a wrong answer for this username.
    fn note_failure(&self, username: &str) {
        let mut attempts = self.attempts.lock().unwrap_or_else(|p| {
            self.attempts.clear_poison();
            p.into_inner()
        });
        let now = std::time::Instant::now();
        if attempts.len() >= MOST_TRACKED && !attempts.contains_key(username) {
            attempts.retain(|_, f| now.duration_since(f.last) < FORGET_AFTER);
            if attempts.len() >= MOST_TRACKED {
                let oldest = attempts
                    .iter()
                    .min_by_key(|(_, f)| f.last)
                    .map(|(k, _)| k.clone());
                if let Some(k) = oldest {
                    attempts.remove(&k);
                }
            }
        }
        let entry = attempts.entry(username.to_string()).or_insert(Failures {
            count: 0,
            last: now,
        });
        entry.count = entry.count.saturating_add(1);
        entry.last = now;
    }

    /// Forget this username's failures. Called on a sign-in that worked.
    fn note_success(&self, username: &str) {
        let mut attempts = self.attempts.lock().unwrap_or_else(|p| {
            self.attempts.clear_poison();
            p.into_inner()
        });
        attempts.remove(username);
    }

    fn now() -> Timestamp {
        Timestamp::now()
    }

    /// Exchange a username and password for a session token.
    ///
    /// Every failure returns the same message. "No such user", "wrong password"
    /// and "this account is disabled" are three different facts, and telling
    /// them apart tells whoever is asking which usernames exist — so the caller
    /// gets one sentence and the operator gets the detail in the log.
    pub async fn sign_in(&self, username: &str, password: &str) -> ApiResult<SignedIn> {
        // Before anything is read or hashed. Without this the only cost of a
        // guess is one Argon2 hash, and a cell reachable on a network can be
        // sprayed at line rate for as long as somebody cares to.
        if let Some(wait) = self.too_soon(username) {
            return Err(ApiError::new(
                Code::ResourceExhausted,
                format!(
                    "too many sign-ins have been refused for this username. Try again in {} seconds.",
                    wait.as_secs().max(1)
                ),
            ));
        }
        let verdict = self.sign_in_inner(username, password).await;
        match &verdict {
            Ok(_) => self.note_success(username),
            // Only a rejected password counts. A store that is down is not a
            // wrong guess, and throttling on it would lock everybody out of a
            // cell exactly when they need to reach it.
            Err(e) if e.code == Code::Unauthenticated => self.note_failure(username),
            Err(_) => {}
        }
        verdict
    }

    async fn sign_in_inner(&self, username: &str, password: &str) -> ApiResult<SignedIn> {
        let rejected = || {
            ApiError::new(
                Code::Unauthenticated,
                "that username and password were not accepted",
            )
        };

        let user = self
            .users
            .get(&stored("users", username))
            .await
            .map_err(store_error)?;
        let Some(user) = user else {
            // Hash anyway. Returning early on an unknown username makes the
            // response measurably faster than for a known one, and that
            // difference is a username oracle — the one thing the identical
            // message above exists to prevent.
            let _ = verify_password(password, DUMMY_HASH);
            tracing::info!(user = username, "sign-in refused: no such user");
            return Err(rejected());
        };
        if user.spec.disabled {
            let _ = verify_password(password, DUMMY_HASH);
            tracing::info!(user = username, "sign-in refused: account disabled");
            return Err(rejected());
        }
        // A program does not sign in. The same sentence as every other refusal,
        // and the same hash before it: which accounts are service accounts is
        // not something this door should teach somebody guessing.
        if user.spec.service {
            let _ = verify_password(password, DUMMY_HASH);
            tracing::info!(user = username, "sign-in refused: service account");
            return Err(rejected());
        }
        let credential = self
            .credentials
            .get(&stored("credentials", username))
            .await
            .map_err(store_error)?;
        let Some(credential) = credential else {
            let _ = verify_password(password, DUMMY_HASH);
            tracing::warn!(user = username, "sign-in refused: account has no password");
            return Err(rejected());
        };
        if !credential.spec.is_for(&user.meta) {
            let _ = verify_password(password, DUMMY_HASH);
            tracing::warn!(
                user = username,
                "sign-in refused: the password was set for an earlier account of this name"
            );
            return Err(rejected());
        }
        if !verify_password(password, &credential.spec.password_hash) {
            tracing::info!(user = username, "sign-in refused: wrong password");
            return Err(rejected());
        }

        let now = Self::now();
        let token = new_session_token();
        let session = Resource {
            meta: Meta::new(
                name_of("sessions", &token_digest(&token))?,
                self.placement.clone(),
            ),
            spec: SessionSpec {
                subject: username.to_string(),
                expires_at: Timestamp(now.0 + SESSION_LIFETIME_MS),
                issued_at: now,
                user_uid: user.meta.uid.clone(),
            },
            status: SessionStatus::default(),
        };
        self.sessions
            .create(
                &session,
                &velstra_cloud_model::access::Writer::controller("sessions"),
            )
            .await
            .map_err(store_error)?;

        // Best-effort: a sign-in that worked must not fail because the record of
        // it could not be written.
        let mut touched = user.clone();
        touched.status.last_login = now;
        if let Err(e) = self
            .users
            .update(
                &touched,
                &velstra_cloud_model::Writer::controller("sign-in"),
            )
            .await
        {
            tracing::warn!(user = username, "could not record the sign-in: {e}");
        }

        tracing::info!(user = username, "signed in");
        Ok(SignedIn {
            token,
            subject: username.to_string(),
            display_name: user.spec.display_name.clone(),
            cell_admin: user.spec.cell_admin,
            expires_at: session.spec.expires_at.0,
            account: Identity::of(&user).account,
        })
    }

    /// Revoke one session. Idempotent: signing out twice is signing out once,
    /// and a token that was already gone is not an error to the person holding
    /// it — they wanted it gone and it is.
    pub async fn sign_out(&self, token: &str) -> ApiResult<()> {
        let digest = token_digest(token);
        let existing = self
            .sessions
            .get(&stored("sessions", &digest))
            .await
            .map_err(store_error)?;
        if let Some(session) = existing {
            take_away(&self.sessions, &session.meta).await?;
            tracing::info!(user = session.spec.subject, "signed out");
        }
        Ok(())
    }

    /// Mint a per-node agent token, store its digest, and return the token once.
    ///
    /// Called when a node is registered. The token is 256 bits from the OS,
    /// returned to the caller a single time; only its digest reaches the store,
    /// keyed under `node-credentials/<digest>` with the node's name in the spec.
    /// So a node's credential cannot be recovered from the cell afterwards, and a
    /// store dump yields digests nobody can present.
    ///
    /// The record is written as a controller: it is a `spec`, which the node
    /// itself may never write, in a collection with no route — which is what
    /// makes it a credential the node cannot rotate.
    pub async fn mint_node_credential(&self, node: &CellName) -> ApiResult<String> {
        self.mint_agent_credential(node, None, "").await
    }

    /// The same, for a storage pool.
    ///
    /// A pool needs one for the same reason a node does, and until it had one it
    /// could not run anywhere but on the control plane's own machine: the agent
    /// wrote straight to the store, and a machine with no etcd has no store to
    /// write to. Reading through the API it already did; authenticating is what
    /// was missing.
    pub async fn mint_pool_credential(&self, pool: &CellName) -> ApiResult<String> {
        self.mint_agent_credential(pool, None, "").await
    }

    async fn mint_agent_credential(
        &self,
        agent: &CellName,
        expires_at: Option<Timestamp>,
        purpose: &str,
    ) -> ApiResult<String> {
        let kind = kind_of(agent)?;
        let Some(machine) = self.machine_named(kind, agent.id()).await? else {
            return Err(ApiError::not_found(agent));
        };
        let token = new_node_token();
        let now = Self::now();
        let credential = NodeCredential {
            meta: Meta::new(
                name_of("node-credentials", &token_digest(&token))?,
                self.placement.clone(),
            ),
            spec: NodeCredentialSpec {
                node: agent.id().to_string(),
                agent_uid: machine.uid,
                kind,
                issued_at: now,
                expires_at,
                purpose: purpose.to_string(),
            },
            status: NodeCredentialStatus::default(),
        };
        self.node_credentials
            .create(
                &credential,
                &velstra_cloud_model::Writer::controller("register-node"),
            )
            .await
            .map_err(store_error)?;
        tracing::info!(
            agent = agent.id(),
            kind = kind.subject_prefix(),
            "minted a per-agent token"
        );
        Ok(token)
    }

    /// The same, with an expiry and a note about what it is for.
    ///
    /// The path `:issueCredential` takes, so an operator issuing a second
    /// credential in order to rotate can say which is which and, if they want,
    /// put an end date on the one they are handing to somebody else.
    pub async fn mint_agent_credential_for(
        &self,
        agent: &CellName,
        expires_at: Option<Timestamp>,
        purpose: &str,
    ) -> ApiResult<String> {
        self.mint_agent_credential(agent, expires_at, purpose).await
    }

    /// What names the node or the pool a credential was made for, as it is now.
    async fn machine(&self, credential: &NodeCredentialSpec) -> ApiResult<Option<Meta>> {
        self.machine_named(credential.kind, &credential.node).await
    }

    /// Only the `meta` is asked for, so an agent whose object has a `spec` this
    /// version cannot read is still the agent of it.
    async fn machine_named(&self, kind: AgentKind, id: &str) -> ApiResult<Option<Meta>> {
        #[derive(Deserialize)]
        struct Named {
            meta: Meta,
        }
        let name = stored(kind.collection(), id);
        let key = velstra_cloud_store::key_for(&self.placement.cell, kind.collection(), &name);
        let entry = self
            .store
            .get(&key)
            .await
            .map_err(|e| store_error(e.into()))?;
        let Some(entry) = entry else {
            return Ok(None);
        };
        let named: Named = serde_json::from_slice(&entry.value).map_err(|error| {
            tracing::error!(name, %error, "whose agent this is cannot be read");
            ApiError::internal(format!("{name} cannot be read"))
        })?;
        Ok(Some(named.meta))
    }

    /// Every credential an agent holds, without the tokens.
    ///
    /// There was no way to ask this at all, which made rotation impossible to
    /// do safely: issuing is additive by design, so an operator who had issued
    /// three had three live ways in and no way to see or remove two of them.
    pub async fn agent_credentials_for(
        &self,
        agent: &CellName,
    ) -> ApiResult<Vec<velstra_cloud_model::identity::NodeCredential>> {
        let kind = kind_of(agent)?;
        let all = self.node_credentials.list().await.map_err(store_error)?;
        let mut mine: Vec<_> = all
            .into_iter()
            .filter(|c| c.spec.speaks_for(kind, agent.id()))
            .collect();
        mine.sort_by_key(|c| c.spec.issued_at.0);
        Ok(mine)
    }

    /// Take one agent credential out of use.
    ///
    /// By id — the token's digest, which is what the store keys it by — and
    /// only for the agent it belongs to, so an operator revoking one machine's
    /// credential cannot name another's by accident. Already gone is not an
    /// error: a revocation whose answer was lost has to be safe to repeat.
    pub async fn revoke_agent_credential(&self, agent: &CellName, id: &str) -> ApiResult<()> {
        let kind = kind_of(agent)?;
        let key = stored("node-credentials", id);
        let Some(credential) = self.node_credentials.get(&key).await.map_err(store_error)? else {
            return Ok(());
        };
        if !credential.spec.speaks_for(kind, agent.id()) {
            return Err(ApiError::new(
                Code::NotFound,
                "there is no such credential for this machine",
            ));
        }
        take_away(&self.node_credentials, &credential.meta).await?;
        tracing::info!(%agent, "revoked an agent credential");
        Ok(())
    }

    /// Mint a token for a service account.
    ///
    /// Shown once and stored only as a digest, exactly like a node's — so an
    /// operator who loses it mints another rather than reading the first back,
    /// and a store somebody walks off with holds no usable credential.
    pub async fn mint_service_credential(&self, user: &str, purpose: &str) -> ApiResult<String> {
        let Some(account) = self.user(user).await? else {
            return Err(ApiError::not_found(format!("users/{user}")));
        };
        let token = new_node_token();
        let credential = velstra_cloud_model::identity::ServiceCredential {
            meta: Meta::new(
                name_of("service-credentials", &token_digest(&token))?,
                self.placement.clone(),
            ),
            spec: velstra_cloud_model::identity::ServiceCredentialSpec {
                user: user.to_string(),
                purpose: purpose.to_string(),
                issued_at: Self::now(),
                user_uid: account.meta.uid,
            },
            status: Default::default(),
        };
        self.service_credentials
            .create(
                &credential,
                &velstra_cloud_model::Writer::controller("sessions"),
            )
            .await
            .map_err(store_error)?;
        tracing::info!(user, purpose, "minted a service account token");
        Ok(token)
    }

    /// Every token minted for this account, without the tokens.
    ///
    /// The id is the credential's own name — the token's digest. A digest is
    /// not the token and cannot be turned back into one; it is here because
    /// revoking needs something to name, and inventing a second identifier for
    /// a thing the store already keys would be two names for one row.
    pub async fn service_credentials_for(
        &self,
        user: &str,
    ) -> ApiResult<Vec<velstra_cloud_model::identity::ServiceCredential>> {
        let all = self.service_credentials.list().await.map_err(store_error)?;
        let mut mine: Vec<_> = all.into_iter().filter(|c| c.spec.user == user).collect();
        mine.sort_by_key(|c| c.spec.issued_at.0);
        Ok(mine)
    }

    /// Take one token out of use.
    ///
    /// By id, and only for the account it belongs to: an operator revoking a
    /// leaked CI token must not be able to name somebody else's row by
    /// accident. A token that is already gone is not an error — a revocation
    /// whose answer was lost has to be safe to ask again.
    pub async fn revoke_service_credential(&self, user: &str, id: &str) -> ApiResult<()> {
        let key = stored("service-credentials", id);
        let Some(credential) = self
            .service_credentials
            .get(&key)
            .await
            .map_err(store_error)?
        else {
            return Ok(());
        };
        if credential.spec.user != user {
            return Err(ApiError::new(
                Code::NotFound,
                "there is no such token for this account",
            ));
        }
        take_away(&self.service_credentials, &credential.meta).await?;
        tracing::info!(user, purpose = %credential.spec.purpose, "revoked a service account token");
        Ok(())
    }

    /// Who a bearer token speaks for, if it is a service account's.
    ///
    /// The account is read back on every request rather than trusted from the
    /// credential, because that is what makes disabling one work: an operator
    /// who sets `disabled` expects the tokens to stop, and a credential carrying
    /// its own copy of the answer would keep working until somebody remembered
    /// to delete it.
    pub async fn identify_service(&self, token: &str) -> ApiResult<Identity> {
        let refused = || ApiError::new(Code::Unauthenticated, "the bearer token was not accepted");
        let digest = token_digest(token);
        let Some(credential) = self
            .service_credentials
            .get(&stored("service-credentials", &digest))
            .await
            .map_err(store_error)?
        else {
            return Err(refused());
        };
        let user = &credential.spec.user;
        let Some(account) = self.user(user).await? else {
            return Err(refused());
        };
        if !credential.spec.is_for(&account.meta) || account.spec.disabled || !account.spec.service
        {
            return Err(refused());
        }
        let mut identity = Identity::of(&account);
        if account.spec.cell_admin {
            identity.scopes.push(CELL_ADMIN_SCOPE.to_string());
        }
        Ok(identity)
    }

    /// The node a bearer token is the agent for, if it is a node token.
    ///
    /// A single keyed read on the digest — the same O(1) shape as a session
    /// lookup, and the reason the credential is keyed by digest rather than by
    /// node id. The identity carries the node in its scope so the write path can
    /// build `Writer::agent(node)` without reading anything again.
    pub async fn identify_node(&self, token: &str) -> ApiResult<Identity> {
        let digest = token_digest(token);
        let Some(credential) = self
            .node_credentials
            .get(&stored("node-credentials", &digest))
            .await
            .map_err(store_error)?
        else {
            return Err(ApiError::new(
                Code::Unauthenticated,
                "the bearer token was not accepted",
            ));
        };
        // Past its expiry, if it was given one. Deleted here as well as
        // refused: a credential nobody can use is a row nothing will ever come
        // back for, and the sweep that would otherwise be needed is this line.
        if !credential.spec.live_at(Self::now()) {
            let _ = self
                .node_credentials
                .delete(
                    &stored("node-credentials", &digest),
                    credential.meta.revision,
                    &velstra_cloud_model::Writer::controller("sessions"),
                )
                .await;
            return Err(ApiError::new(
                Code::Unauthenticated,
                "the bearer token was not accepted",
            ));
        }
        let machine = self.machine(&credential.spec).await?;
        if !machine.is_some_and(|machine| credential.spec.is_for(&machine)) {
            return Err(ApiError::new(
                Code::Unauthenticated,
                "the bearer token was not accepted",
            ));
        }
        // `node:` or `pool:`, so that a refusal in a log says which kind was
        // refused.
        let mut identity = Identity::new(format!(
            "{}:{}",
            credential.spec.kind.subject_prefix(),
            credential.spec.node
        ));
        identity.scopes.push(scope_of(&credential.spec));
        Ok(identity)
    }

    /// Remove the credentials of a node or of a pool. Called when it is deleted, so a
    /// token keeps working no longer than what it speaks for.
    ///
    /// Listed and filtered by node rather than keyed, because the store key is
    /// the token digest and a deletion names the node — the rare, deliberate cost
    /// of keying by digest for a fast verify. There is normally one.
    pub async fn forget_node(&self, agent: &CellName) -> ApiResult<()> {
        let its = self.agent_credentials_for(agent).await?;
        take_all_away(&self.node_credentials, its.iter().map(|c| &c.meta)).await?;
        Ok(())
    }

    /// Revoke every session a subject holds.
    pub async fn revoke_all(&self, subject: &str) -> ApiResult<usize> {
        self.revoke_all_except(subject, None).await
    }

    /// Delete every session that has expired as of `now`.
    ///
    /// The request path already sweeps a session it is handed once it has
    /// expired — see [`Self::identify`] — but that only reaches a token that is
    /// presented again. A token issued and never used once more, a tab closed
    /// without a sign-out, leaves a record that expires and is then read by
    /// nothing, so without this the store grows one row per such sign-in for
    /// ever. This is the periodic counterpart: it lists the sessions and deletes
    /// the ones past their `expires_at`.
    ///
    /// **Expiry only, and deliberately.** A live session belonging to a disabled
    /// account is already refused on every request by
    /// [`session_is_live`], which reads the user; sweeping it here would mean
    /// this loop reading a user per session to second-guess a decision the
    /// request path already makes. What actually leaks without a sweeper is
    /// *expired* tokens, and that is exactly what this reaches — nothing more, so
    /// it stays a one-list-one-delete pass and needs no user read at all.
    ///
    /// Takes `now` rather than reading the clock, so the decision is a pure
    /// function of the sessions and the time — testable with an injected clock,
    /// with the periodic task the only thing that has to know what time it is.
    pub async fn sweep_expired_sessions(&self, now: Timestamp) -> ApiResult<usize> {
        let sessions = self.sessions.list().await.map_err(store_error)?;
        let mut swept = 0;
        for session in sessions.iter().filter(|s| s.spec.expires_at.0 <= now.0) {
            // A delete that lost a race — the token was presented and swept on
            // the request path in between — is not a failure of this sweep: the
            // row is gone, which is all it wanted.
            if self
                .sessions
                .delete(
                    &session.meta.name.to_string(),
                    session.meta.revision,
                    &velstra_cloud_model::access::Writer::controller("sessions"),
                )
                .await
                .is_ok()
            {
                swept += 1;
            }
        }
        if swept > 0 {
            tracing::info!(swept, "swept expired sessions");
        }
        Ok(swept)
    }

    /// Revoke every session a subject holds **except** the one presented.
    ///
    /// What a password change needs: leaving the old sessions alive would mean
    /// the change did not take effect for whoever already had a token, which is
    /// precisely the person it was aimed at. Keeping the *current* one is not a
    /// hole in that — it belongs to whoever just proved they know the new
    /// password — and ending it would sign an operator out of the console at the
    /// moment they finished a routine task.
    ///
    /// `keep` is a raw token, not a digest, because that is what the caller has.
    pub async fn revoke_all_except(&self, subject: &str, keep: Option<&str>) -> ApiResult<usize> {
        let spare = keep.map(token_digest);
        let sessions = self.sessions.list().await.map_err(store_error)?;
        let theirs = sessions
            .iter()
            .filter(|s| s.spec.subject == subject)
            .filter(|s| Some(s.meta.name.id()) != spare.as_deref());
        let revoked = take_all_away(&self.sessions, theirs.map(|s| &s.meta)).await?;
        if revoked > 0 {
            tracing::info!(user = subject, revoked, "revoked sessions");
        }
        Ok(revoked)
    }

    /// Set (or replace) a user's password, ending every session it replaces.
    pub async fn set_password(&self, username: &str, password: &str) -> ApiResult<()> {
        self.set_password_keeping(username, password, None).await
    }

    /// The same, keeping the session `keep` belongs to.
    ///
    /// Used when somebody changes their own password from the console: every
    /// other session ends, and the one they are sitting in does not.
    pub async fn set_password_keeping(
        &self,
        username: &str,
        password: &str,
        keep: Option<&str>,
    ) -> ApiResult<()> {
        check_password_strength(password).map_err(ApiError::invalid)?;
        let Some(user) = self.user(username).await? else {
            return Err(ApiError::not_found(format!("users/{username}")));
        };
        if !self.keep_password(&user.meta, password).await? {
            return Err(ApiError::new(
                Code::Aborted,
                "The password was changed by somebody else at the same moment, and not by this \
                 request. Send it again to set yours.",
            ));
        }
        // The new password is not in force for anyone still holding a token
        // issued under the old one, unless those tokens stop working.
        self.revoke_all_except(username, keep).await.map_err(|e| {
            let why = e.of_the_store();
            let what = format!(
                "The password is changed, but sessions opened under the old one may still be \
                 good, because {why}. Set it again to end them."
            );
            ApiError::new(e.code, what)
        })?;
        tracing::info!(user = username, "password changed");
        Ok(())
    }

    /// Store the password of this user, who need not be there yet. `false` when somebody
    /// else stored one in the same moment.
    async fn keep_password(&self, user: &Meta, password: &str) -> ApiResult<bool> {
        let username = user.name.id();
        let password_hash = hash_password(password)
            .map_err(|_| ApiError::new(Code::Internal, "the password could not be hashed"))?;
        let spec = CredentialSpec {
            password_hash,
            updated_at: Self::now(),
            user_uid: user.uid.clone(),
        };
        let writer = velstra_cloud_model::access::Writer::controller("set-password");
        let key = stored("credentials", username);
        let stored = match self.credentials.get(&key).await.map_err(store_error)? {
            Some(mut credential) => {
                credential.spec = spec;
                credential.meta.generation += 1;
                self.credentials.update(&credential, &writer).await
            }
            None => {
                let credential = Credential {
                    meta: Meta::new(name_of("credentials", username)?, self.placement.clone()),
                    spec,
                    status: CredentialStatus::default(),
                };
                self.credentials.create(&credential, &writer).await
            }
        };
        match stored {
            Ok(_) => Ok(true),
            Err(TypedError::Store(StoreError::Exists { .. } | StoreError::Conflict { .. })) => {
                Ok(false)
            }
            Err(e) => Err(store_error(e)),
        }
    }

    /// Remove a user's password, sessions and tokens. Called when the user is deleted.
    ///
    /// Each is tried, whatever becomes of the others.
    pub async fn forget(&self, user: &CellName) -> ApiResult<()> {
        let username = user.id();
        let password = self.forget_password(username).await;
        let tokens = self.forget_tokens(username).await;
        self.revoke_all(username).await?;
        password.and(tokens)
    }

    async fn forget_tokens(&self, username: &str) -> ApiResult<()> {
        let theirs = self.service_credentials_for(username).await?;
        take_all_away(&self.service_credentials, theirs.iter().map(|c| &c.meta)).await?;
        Ok(())
    }

    async fn forget_password(&self, username: &str) -> ApiResult<()> {
        let key = stored("credentials", username);
        if let Some(credential) = self.credentials.get(&key).await.map_err(store_error)? {
            take_away(&self.credentials, &credential.meta).await?;
        }
        Ok(())
    }

    /// Create the first administrator, if and only if there is no user at all.
    ///
    /// A cell with no users is a cell nobody can sign into, and an installer
    /// that leaves one is an installer that did not finish. The guard is "no
    /// users **at all**", not "this user is missing": re-running a bootstrap
    /// against a populated cell must never resurrect a deleted administrator or
    /// reset a live one's password, which is an unauthenticated way back in for
    /// anyone who can restart the process.
    ///
    /// The password is stored before the user. The other way round, a start that was cut
    /// off between the two left an administrator nobody can sign in as, and every later
    /// start found a user and did nothing. A password without a user is of no use to
    /// anybody, and the next start writes it again.
    ///
    /// A password says whose it is. Of two processes that start at once, one makes the
    /// user and the other may have stored the password last, so each looks once more.
    ///
    /// Returns whether it created anything.
    pub async fn bootstrap_admin(&self, username: &str, password: &str) -> ApiResult<bool> {
        if !self.users.list().await.map_err(store_error)?.is_empty() {
            return Ok(false);
        }
        check_password_strength(password).map_err(ApiError::invalid)?;
        let meta = Meta::new(name_of("users", username)?, self.placement.clone());
        if !self.keep_password(&meta, password).await? {
            // Another process is making one at this moment.
            return Ok(false);
        }
        let user = User {
            meta: meta.clone(),
            spec: UserSpec {
                service: false,
                display_name: username.to_string(),
                cell_admin: true,
                ..UserSpec::default()
            },
            status: UserStatus::default(),
        };
        match self
            .users
            .create(
                &user,
                &velstra_cloud_model::access::Writer::controller("sessions"),
            )
            .await
        {
            Ok(_) => {}
            // Two API replicas can both find the cell empty and both try to
            // create the first administrator; the store lets exactly one win.
            // The loser is not an error — the cell got its administrator, which
            // is all a bootstrap promised — so it steps aside idempotently
            // rather than aborting an otherwise healthy start.
            Err(TypedError::Store(StoreError::Exists { .. })) => {
                self.give_back_the_password(&meta, password).await?;
                return Ok(false);
            }
            Err(e) => return Err(store_error(e)),
        }
        self.give_back_the_password(&meta, password).await?;
        tracing::info!(user = username, "created the first administrator");
        Ok(true)
    }

    /// See that the first administrator has a password that is theirs, after a start that
    /// tried to make them as `made`. One that neither this start nor its user has to do
    /// with is left as it is.
    async fn give_back_the_password(&self, made: &Meta, password: &str) -> ApiResult<()> {
        let username = made.name.id();
        let key = stored("credentials", username);
        let credential = self.credentials.get(&key).await.map_err(store_error)?;
        let (Some(user), Some(credential)) = (self.user(username).await?, credential) else {
            return Ok(());
        };
        let is_ours = user.meta.uid == made.uid || credential.spec.user_uid == made.uid;
        if is_ours && !credential.spec.is_for(&user.meta) {
            // When another write gets in between, it is the other start's, to the same end.
            self.keep_password(&user.meta, password).await?;
        }
        Ok(())
    }

    /// The identity a bearer token stands for, or `Unauthenticated`.
    async fn identify(&self, token: &str) -> ApiResult<Identity> {
        let refused = || ApiError::new(Code::Unauthenticated, "the bearer token was not accepted");

        let digest = token_digest(token);
        let Some(session) = self
            .sessions
            .get(&stored("sessions", &digest))
            .await
            .map_err(store_error)?
        else {
            return Err(refused());
        };
        let user = self
            .users
            .get(&stored("users", &session.spec.subject))
            .await
            .map_err(store_error)?;
        if !session_is_live(&session.spec, user.as_ref(), Self::now()) {
            // Sweep it on the way past. An expired session that stays in the
            // store is answered correctly every time and still grows without
            // bound, and the cheapest place to notice one is where it is read.
            //
            // Known limit: this only sweeps sessions that are *presented* again.
            // A token issued and never used once more — a tab closed without a
            // sign-out — leaves a record that expires but is never read, so
            // nothing here reaches it. The bound is small (one row per such
            // sign-in until a periodic sweeper exists), and the fix when it is
            // wanted is a timer that lists and deletes expired sessions, not a
            // change to this path.
            let _ = self
                .sessions
                .delete(
                    &stored("sessions", &digest),
                    session.meta.revision,
                    &velstra_cloud_model::access::Writer::controller("sessions"),
                )
                .await;
            return Err(refused());
        }
        let user = user.expect("session_is_live refuses a session with no user");
        let mut identity = Identity::of(&user);
        if user.spec.cell_admin {
            identity.scopes.push(CELL_ADMIN_SCOPE.to_string());
        }
        Ok(identity)
    }

    /// The person behind a subject, as their account is now: `None` once it is
    /// disabled, and with the cell's scope only while they hold it.
    ///
    /// A subject without an account is one another verifier answers for, and
    /// what it may do is written in the bindings.
    /// `uid` is that of the account the subject was, or empty. Another account that
    /// has the name by now is another person, and so is one that is gone.
    pub async fn as_they_are(&self, subject: &str, uid: &str) -> ApiResult<Option<Identity>> {
        let Some(user) = self.user(subject).await? else {
            return Ok(uid.is_empty().then(|| Identity::new(subject)));
        };
        if user.spec.disabled || !(uid.is_empty() || uid == user.meta.uid) {
            return Ok(None);
        }
        let mut identity = Identity::of(&user);
        if user.spec.cell_admin {
            identity.scopes.push(CELL_ADMIN_SCOPE.to_string());
        }
        Ok(Some(identity))
    }

    /// Read a user, for the API's own `users` handling.
    pub async fn user(&self, username: &str) -> ApiResult<Option<User>> {
        self.users
            .get(&stored("users", username))
            .await
            .map_err(store_error)
    }

    /// Whether the presented token is backed by a live session record.
    ///
    /// A static token or a service-account credential is verified by the
    /// fallback and has no session behind it, so there is nothing for a sign-out
    /// to end. The console asks this to decide whether to offer one — a button
    /// that ends a session there is not is a button that does nothing.
    ///
    /// Liveness is checked the same way the request path checks it, so an
    /// expired or disabled session reads as absent rather than present.
    pub async fn session_present(&self, token: &str) -> bool {
        let digest = token_digest(token);
        let Ok(Some(session)) = self.sessions.get(&stored("sessions", &digest)).await else {
            return false;
        };
        let user = self
            .users
            .get(&stored("users", &session.spec.subject))
            .await
            .ok()
            .flatten();
        session_is_live(&session.spec, user.as_ref(), Self::now())
    }

    /// Confirm a user's current password.
    ///
    /// For a self-service password change: proving the old password is what
    /// separates the account's owner from someone holding a stolen session, so a
    /// change made from a hijacked token cannot be made permanent. Verifies
    /// against [`DUMMY_HASH`] when there is no credential, so a missing password
    /// takes the same time as a wrong one.
    pub async fn verify_current(&self, username: &str, password: &str) -> ApiResult<bool> {
        let credential = self
            .credentials
            .get(&stored("credentials", username))
            .await
            .map_err(store_error)?;
        let user = self.user(username).await?;
        let theirs = credential.filter(|c| user.is_some_and(|u| c.spec.is_for(&u.meta)));
        Ok(match theirs {
            Some(credential) => verify_password(password, &credential.spec.password_hash),
            None => {
                let _ = verify_password(password, DUMMY_HASH);
                false
            }
        })
    }
}

/// An Argon2id hash of a value nobody knows, verified against when a username
/// does not exist so that the refusal takes the same time as a wrong password.
///
/// A constant rather than a hash computed at start-up, because the point is the
/// *work*, and the work is in `verify_password` either way.
const DUMMY_HASH: &str = "$argon2id$v=19$m=19456,t=2,p=1$\
                          c29tZXNhbHRzb21lc2FsdA$\
                          3n9Q8Zy9Q1n0Yy1Yq6Yq6Yq6Yq6Yq6Yq6Yq6Yq6Yq6Y";

/// A resource name in the platform's own form — `collection/id` — refusing
/// anything a name cannot hold.
///
/// A username arrives from outside and the store keys on it, so this parse is
/// the boundary check rather than a formatting convenience: a name with a slash
/// in it would otherwise address a different collection.
fn name_of(kind: &str, id: &str) -> ApiResult<velstra_cloud_model::meta::ResourceName> {
    velstra_cloud_model::meta::ResourceName::parse(&format!("{kind}/{id}"))
        .map_err(|e| ApiError::invalid(format!("{id:?} is not a usable name: {e}")))
}

/// The store name of a user, a credential or a session.
fn stored(kind: &str, id: &str) -> String {
    format!("{kind}/{id}")
}

/// How often a delete is tried again because its object was written in between.
const OVERTAKEN: usize = 3;

/// Take a session or a credential out of use, and say whether it was this call
/// that did.
///
/// `Ok` means that it is gone. Everything else is an error, because whoever ends
/// one relies on it: an object that changed meanwhile is still there, and so may
/// be one the store could not answer about.
async fn take_away<S, T>(from: &TypedStore<S, T>, meta: &Meta) -> ApiResult<bool>
where
    S: Serialize + DeserializeOwned + PartialEq + Send + Sync,
    T: Serialize + DeserializeOwned + PartialEq + Observed + Send + Sync,
{
    let writer = velstra_cloud_model::access::Writer::controller("sessions");
    let mut revision = meta.revision;
    for _ in 0..OVERTAKEN {
        match from.delete(&meta.name.to_string(), revision, &writer).await {
            Ok(_) => return Ok(true),
            Err(TypedError::Missing(_) | TypedError::Store(StoreError::Missing { .. })) => {
                return Ok(false);
            }
            Err(TypedError::Store(StoreError::Conflict { actual, .. })) => revision = actual,
            Err(e) => return Err(store_error(e)),
        }
    }
    Err(ApiError::conflict(revision))
}

/// The same for several. One that fails does not keep the others in use.
async fn take_all_away<'a, S, T>(
    from: &TypedStore<S, T>,
    metas: impl Iterator<Item = &'a Meta>,
) -> ApiResult<usize>
where
    S: Serialize + DeserializeOwned + PartialEq + Send + Sync,
    T: Serialize + DeserializeOwned + PartialEq + Observed + Send + Sync,
{
    let mut taken = 0;
    let mut left = None;
    for meta in metas {
        match take_away(from, meta).await {
            Ok(ours) => taken += usize::from(ours),
            Err(e) => left = Some(e),
        }
    }
    left.map_or(Ok(taken), Err)
}

/// A store that is away or full is the same answer here as everywhere else, and
/// this is asked first, on every request that carries a token.
fn store_error(e: TypedError) -> ApiError {
    match e {
        TypedError::Store(StoreError::Unavailable { .. } | StoreError::Backend(_)) => e.into(),
        e => ApiError::new(Code::Internal, format!("the store refused: {e}")),
    }
}

/// A [`TokenVerifier`] whose source of truth is the cell's own session records.
///
/// The point of the trait is that nothing above it can tell this from an OIDC
/// verifier or a token file. That holds here: this one happens to answer from
/// the store, and the day an installation puts an identity provider in front,
/// the file that changes is this one.
pub struct StoreTokenVerifier {
    identity: IdentityStore,
    /// A verifier consulted first, for tokens that are not sessions at all.
    ///
    /// This is how a service account, an agent or a test keeps working while
    /// people sign in with passwords: the two are different kinds of caller and
    /// forcing them through one mechanism would mean either issuing sessions to
    /// daemons or giving people static tokens.
    fallback: Option<Arc<dyn TokenVerifier>>,
}

impl StoreTokenVerifier {
    pub fn new(identity: IdentityStore) -> Self {
        Self {
            identity,
            fallback: None,
        }
    }

    pub fn with_fallback(mut self, fallback: Arc<dyn TokenVerifier>) -> Self {
        self.fallback = Some(fallback);
        self
    }
}

#[async_trait::async_trait]
impl TokenVerifier for StoreTokenVerifier {
    async fn verify(&self, token: &str) -> ApiResult<Identity> {
        // Four sources, tried in order, and every one that does not recognise the
        // token answers `Unauthenticated` so the next gets a turn: a session (a
        // person), a per-node agent credential (a node), a service account's
        // token (a program), then whatever static verifier is configured (a
        // test, or a bootstrap). A caller
        // cannot tell which recognised it — the difference shows only in what the
        // identity may then do.
        match self.identity.identify(token).await {
            Ok(identity) => return Ok(identity),
            Err(e) if e.code != Code::Unauthenticated => return Err(e),
            Err(_) => {}
        }
        match self.identity.identify_node(token).await {
            Ok(identity) => return Ok(identity),
            Err(e) if e.code != Code::Unauthenticated => return Err(e),
            Err(_) => {}
        }
        match self.identity.identify_service(token).await {
            Ok(identity) => return Ok(identity),
            Err(e) if e.code != Code::Unauthenticated => return Err(e),
            Err(e) => match &self.fallback {
                Some(fallback) => fallback.verify(token).await,
                None => Err(e),
            },
        }
    }
}

#[cfg(test)]
mod throttle_tests {
    use std::time::Duration;

    /// The sixth wrong answer costs a second and the tenth sixteen, and it
    /// stops climbing. Somebody who mistypes twice notices nothing; a script
    /// gets a handful of tries a minute, which is the difference between
    /// guessing a password and not.
    #[test]
    fn guessing_gets_slower_and_typing_does_not() {
        for tried in 0..=super::FREE_TRIES {
            assert_eq!(
                super::wait_after(tried),
                Duration::ZERO,
                "{tried} tries should still be free"
            );
        }
        assert_eq!(super::wait_after(6), Duration::from_secs(1));
        assert_eq!(super::wait_after(10), Duration::from_secs(16));
        // Capped, so an operator locked out by a colleague's script is not
        // locked out of the incident.
        assert_eq!(super::wait_after(40), super::LONGEST_WAIT);
    }
}
