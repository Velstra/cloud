//! One error type, two transports.
//!
//! A caller must be able to tell the same three things apart on either
//! transport: what kind of failure it was (`code`), what a person should read
//! (`message`), and which field caused it (`field`). Anything else — an HTTP
//! status, a gRPC code — is derived from those, in one place, so a REST client
//! and a gRPC client never disagree about what happened.

use axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde::Serialize;
use velstra_cloud_model::{access::WriteRefused, meta::Revision};
use velstra_cloud_store::{StoreError, typed::TypedError};

use crate::written::{SoFar, so_far};

/// The codes in `docs/rest-contract.md`, and no others. They are the gRPC
/// canonical codes, which is why the two transports can share them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Code {
    InvalidArgument,
    NotFound,
    AlreadyExists,
    FailedPrecondition,
    Aborted,
    ResourceExhausted,
    PermissionDenied,
    Unauthenticated,
    Internal,
    /// The answer exists and this process cannot currently give a true one —
    /// a watch cache that has lost the store for longer than it may answer
    /// from memory. Retrying is the right response, which is what this code
    /// tells a client and what `INTERNAL` does not.
    Unavailable,
}

impl Code {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::InvalidArgument => "INVALID_ARGUMENT",
            Self::NotFound => "NOT_FOUND",
            Self::AlreadyExists => "ALREADY_EXISTS",
            Self::FailedPrecondition => "FAILED_PRECONDITION",
            Self::Aborted => "ABORTED",
            Self::ResourceExhausted => "RESOURCE_EXHAUSTED",
            Self::PermissionDenied => "PERMISSION_DENIED",
            Self::Unauthenticated => "UNAUTHENTICATED",
            Self::Internal => "INTERNAL",
            Self::Unavailable => "UNAVAILABLE",
        }
    }

    fn http(&self) -> StatusCode {
        match self {
            Self::InvalidArgument | Self::FailedPrecondition => StatusCode::BAD_REQUEST,
            Self::Unauthenticated => StatusCode::UNAUTHORIZED,
            Self::PermissionDenied => StatusCode::FORBIDDEN,
            Self::NotFound => StatusCode::NOT_FOUND,
            // A revision conflict and a name collision are both "somebody else
            // got there first", and 409 is the answer a client retries on.
            Self::AlreadyExists | Self::Aborted => StatusCode::CONFLICT,
            Self::ResourceExhausted => StatusCode::TOO_MANY_REQUESTS,
            Self::Internal => StatusCode::INTERNAL_SERVER_ERROR,
            Self::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
        }
    }

    fn grpc(&self) -> tonic::Code {
        match self {
            Self::InvalidArgument => tonic::Code::InvalidArgument,
            Self::NotFound => tonic::Code::NotFound,
            Self::AlreadyExists => tonic::Code::AlreadyExists,
            Self::FailedPrecondition => tonic::Code::FailedPrecondition,
            Self::Aborted => tonic::Code::Aborted,
            Self::ResourceExhausted => tonic::Code::ResourceExhausted,
            Self::PermissionDenied => tonic::Code::PermissionDenied,
            Self::Unauthenticated => tonic::Code::Unauthenticated,
            Self::Internal => tonic::Code::Internal,
            Self::Unavailable => tonic::Code::Unavailable,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApiError {
    pub code: Code,
    pub message: String,
    /// The offending path — `spec.vcpus`, `status` — when there is one. A
    /// client that has to find the bad field by reading a sentence will get it
    /// wrong.
    pub field: Option<String>,
    /// Set on a conflict: what the object is actually at now, so the client can
    /// re-read from the answer rather than guess.
    pub revision: Option<Revision>,
    /// Milliseconds until this exact request would be accepted.
    ///
    /// Only a rate limit sets it. Carried rather than left to the client: one
    /// that retries immediately turns a refusal into a loop, and one that backs
    /// off arbitrarily waits far longer than it needed to.
    pub retry_after_ms: Option<u64>,
    /// Whether what moved on is not the object but what the change was judged
    /// against: other changes to the cell came first. Judged again, this one may
    /// well be admitted.
    pub(crate) outpaced: bool,
    /// Whether the write this is about may have been made, or may still be: it
    /// was sent, and nobody saw the answer.
    pub(crate) may_be_done: bool,
}

impl ApiError {
    pub fn new(code: Code, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            field: None,
            revision: None,
            retry_after_ms: None,
            outpaced: false,
            may_be_done: false,
        }
    }

    pub fn at(mut self, field: impl Into<String>) -> Self {
        self.field = Some(field.into());
        self
    }

    pub fn retry_after(mut self, millis: u64) -> Self {
        self.retry_after_ms = Some(millis);
        self
    }

    pub fn invalid(message: impl Into<String>) -> Self {
        Self::new(Code::InvalidArgument, message)
    }

    pub fn not_found(what: impl std::fmt::Display) -> Self {
        Self::new(Code::NotFound, format!("{what} does not exist"))
    }

    /// The caller is who they say they are and may not do this.
    ///
    /// Deliberately says the same thing whether the resource is theirs and
    /// forbidden or somebody else's and invisible: an error that tells the two
    /// apart is an oracle for enumerating other tenants.
    pub fn forbidden(message: impl Into<String>) -> Self {
        Self::new(Code::PermissionDenied, message)
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(Code::Internal, message)
    }

    pub fn conflict(current: Revision) -> Self {
        Self {
            field: Some("meta.revision".into()),
            revision: Some(current),
            ..Self::new(
                Code::Aborted,
                format!(
                    "the object has moved on: it is at revision {current}, and the write named a different one"
                ),
            )
        }
    }
}

impl ApiError {
    /// Why the rest of a request that is half done failed, as part of a sentence.
    ///
    /// The message of this error is about one write. What it advises is about the
    /// whole request, which is not true of one that has made something.
    pub(crate) fn of_the_store(&self) -> &'static str {
        match self.code {
            Code::Unavailable => "the cloud state service stopped answering",
            Code::FailedPrecondition => "the cloud state service did not accept the rest",
            _ => "the cloud state service could not complete the rest",
        }
    }
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code.as_str(), self.message)
    }
}

impl std::error::Error for ApiError {}

pub type ApiResult<T> = Result<T, ApiError>;

#[derive(Serialize)]
struct Body {
    error: Envelope,
}

#[derive(Serialize)]
struct Envelope {
    code: &'static str,
    message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    field: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    revision: Option<String>,
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let status = self.code.http();
        // `Retry-After` in seconds, because that is what the header is defined
        // as and what every client library reads — rounded **up**, so a client
        // that obeys it to the letter is never turned away a second time. The
        // millisecond figure is in the sentence for anybody who wants to wait
        // exactly as long as they have to.
        let retry_after = self.retry_after_ms.map(|ms| {
            [(
                axum::http::header::RETRY_AFTER,
                ms.div_ceil(1000).max(1).to_string(),
            )]
        });
        let body = Body {
            error: Envelope {
                code: self.code.as_str(),
                message: self.message,
                // The wire is camelCase everywhere, and `field` names a wire
                // path: a console lands the refusal on the control whose key it
                // matches, and `spec.size_gib` matched nothing — the sentence
                // fell into the banner instead of onto the field it was about.
                // Converted here, at the one door every REST error leaves by,
                // so `.at()` callers keep writing the model's own spelling.
                field: self.field.map(|f| {
                    f.split('.')
                        .map(velstra_cloud_wire::to_camel)
                        .collect::<Vec<_>>()
                        .join(".")
                }),
                revision: self.revision.map(|r| r.to_string()),
            },
        };
        match retry_after {
            Some(headers) => (status, headers, Json(body)).into_response(),
            None => (status, Json(body)).into_response(),
        }
    }
}

impl From<ApiError> for tonic::Status {
    fn from(e: ApiError) -> Self {
        // The field goes into the message rather than into trailers: a gRPC
        // client that has to install an interceptor to learn which field was
        // wrong will not, and the sentence is what ends up in its logs.
        let message = match &e.field {
            Some(field) => format!("{} ({field})", e.message),
            None => e.message.clone(),
        };
        tonic::Status::new(e.code.grpc(), message)
    }
}

/// The resource name inside a store key.
///
/// A key is `/{cell}/{kind}/{name}`, and the first two segments are the store's
/// business. An operator reading `/cell-1/volumes/projects/p1/volumes/v1` has
/// been shown the key layout instead of an answer — and a message that leaks it
/// is one clients will start parsing.
fn named(key: &str) -> String {
    match velstra_cloud_store::parse_key(key) {
        Some((_, _, name)) => name.to_string(),
        None => key.to_string(),
    }
}

/// What became of a request when a write of it certainly was not made: `whole` if
/// nothing else was written either, and otherwise what was.
fn so_the_request(whole: &str) -> String {
    match so_far() {
        SoFar::Some(written) => format!(
            "Your request was carried out only in part, and this was written before: {written}. \
             Read that before you send the request again."
        ),
        _ => whole.to_string(),
    }
}

/// The answer to a request the store went away under.
fn store_away(may_be_done: bool) -> ApiError {
    let message = if may_be_done {
        let before = match so_far() {
            SoFar::Some(written) => format!(" This was written before: {written}."),
            _ => String::new(),
        };
        format!(
            "The cloud state service stopped answering during this request. A change you asked \
             for may have been made: read the object before you retry.{before}"
        )
    } else {
        let whole = match so_far() {
            SoFar::Unknown => "Retry shortly.",
            _ => "Your request was not carried out; retry shortly.",
        };
        format!(
            "The cloud state service is not available. {}",
            so_the_request(whole)
        )
    };
    ApiError {
        may_be_done,
        ..ApiError::new(Code::Unavailable, message)
    }
}

impl From<StoreError> for ApiError {
    fn from(e: StoreError) -> Self {
        match e {
            // A create is the only thing that can hit this, and it names the
            // collection and the id far better than this can — see
            // `Api::create`. This is the sentence for when something else does.
            StoreError::Exists { key } => ApiError::new(
                Code::AlreadyExists,
                format!("{} already exists", named(&key)),
            )
            .at("id"),
            StoreError::Conflict { key, .. } if velstra_cloud_store::is_watermark(&key) => Self {
                outpaced: true,
                ..ApiError::new(
                    Code::Aborted,
                    format!(
                        "Too many changes were made to this cell at once, and this one was never \
                         judged in time. {}",
                        so_the_request("It was not carried out; retry shortly.")
                    ),
                )
                .retry_after(1000)
            },
            StoreError::Conflict { actual, .. } => ApiError::conflict(actual),
            StoreError::Missing { key } => ApiError::not_found(named(&key)),
            // The watcher fell behind: the events it missed are gone and the
            // only useful answer is "re-list", which is what the code says.
            StoreError::Compacted { from } => ApiError::new(
                Code::Aborted,
                format!(
                    "the watch fell behind at revision {from}; list again and watch from there"
                ),
            ),
            // State-service failures are visible to project users too. Keep
            // backend diagnostics in service logs, without exposing topology,
            // file paths or privileged recovery commands in API responses.
            StoreError::Backend(m) if m.contains("database space exceeded") => ApiError::new(
                Code::FailedPrecondition,
                "The cloud state service is full and cannot accept updates. \
                 A cloud administrator must reclaim its storage before you retry.",
            ),
            // Said apart from every other failure, because the two ask for
            // different things: this one passes, and a client may try again.
            StoreError::Unavailable { may_be_done, why } => {
                tracing::error!(error = %why, may_be_done, "the cloud state store is not available");
                store_away(may_be_done)
            }
            StoreError::Backend(m) => {
                tracing::error!(error = %m, "cloud state backend request failed");
                ApiError::internal(format!(
                    "The cloud state service could not complete this request. {}",
                    so_the_request(
                        "Retry shortly; contact a cloud administrator if the problem continues."
                    )
                ))
            }
        }
    }
}

impl From<TypedError> for ApiError {
    fn from(e: TypedError) -> Self {
        match e {
            TypedError::Store(s) => s.into(),
            // The store is the backstop for invariant 1, not the first line of
            // defence — the request layer refuses a `status` write before it
            // gets here. If one arrives anyway, it is still the client's
            // mistake and it is still named after the field it touched.
            TypedError::Refused(r) => {
                // Two shapes of refusal, and they are different kinds of no. One
                // is "you wrote the wrong half of an object you may touch" — a
                // client sending `status` on a spec write — which is a 400 named
                // after the field. The other is "that object, or that verb, is
                // not yours": a node writing another node's status, creating an
                // object, or deleting one. That is a permission failure, and
                // answering it as an invalid argument would tell an agent to fix
                // its request when the request was refused on principle.
                match &r {
                    WriteRefused::NotYourObject { .. }
                    | WriteRefused::CreateIsNotYours { .. }
                    | WriteRefused::DeleteIsNotYours { .. } => {
                        ApiError::new(Code::PermissionDenied, r.to_string())
                    }
                    _ => {
                        let field = match &r {
                            WriteRefused::SpecIsNotYours { .. } => Some("spec"),
                            WriteRefused::StatusIsNotYours { .. } => Some("status"),
                            WriteRefused::MetaIsNotYours { .. } => Some("meta"),
                            _ => None,
                        };
                        let mut err = ApiError::new(Code::InvalidArgument, r.to_string());
                        err.field = field.map(str::to_string);
                        err
                    }
                }
            }
            TypedError::Corrupt { kind, source } => {
                ApiError::internal(format!("a stored {kind} could not be read: {source}"))
            }
            TypedError::Missing(name) => ApiError::not_found(name),
            // Internal, and deliberately not a 404. The object exists; this
            // installation is wired wrong. Answering "does not exist" would send
            // an operator looking for a deleted machine instead of at the two
            // cell names the message hands them.
            misplaced @ TypedError::Misplaced { .. } => ApiError::internal(misplaced.to_string()),
            TypedError::OutOfPlace(why) => why.into(),
        }
    }
}

impl From<velstra_cloud_model::place::OutOfPlace> for ApiError {
    fn from(why: velstra_cloud_model::place::OutOfPlace) -> Self {
        ApiError::invalid(why.to_string()).at("meta.name")
    }
}

impl From<serde_json::Error> for ApiError {
    fn from(e: serde_json::Error) -> Self {
        ApiError::invalid(format!(
            "the body is not the shape this collection takes: {e}"
        ))
    }
}

impl From<velstra_cloud_model::meta::NameError> for ApiError {
    fn from(e: velstra_cloud_model::meta::NameError) -> Self {
        ApiError::invalid(e.to_string()).at("meta.name")
    }
}
