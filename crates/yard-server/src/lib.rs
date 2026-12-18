//! API v0's HTTP side, shared by every server of it: `yard-fake` and `yard-controller` both
//! answer through [`router`], so neither parses a request its own way.
//!
//! It owns everything up to the decision: the route table, `Authorization: Bearer` (401), each
//! route's scope (403), names and keys in the path, query parameters (unknown ones are 400),
//! `If-Match`, bodies (refused on their `Content-Length` before any of one is read, and capped
//! as they're read: 413), cursors, 404 for no route and 405 for a method a route doesn't take,
//! and the one error format. A [`Backend`] decides the rest.
//!
//! The gateway's routes reach [`Backend::gateway`] with the request on its way to the sandbox:
//! the path is the sandbox's own, and `Authorization` and Yard's cookies are gone, so a
//! sandbox never sees its tenant's token.

use std::{
    collections::BTreeSet,
    future::Future,
    str::FromStr,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use axum::{
    Extension, Json, Router,
    body::{Body, Bytes},
    extract::{Path, Query, Request, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{any, get, post, put},
};
use base64::Engine as _;
use serde::de::DeserializeOwned;
use yard_types::{
    BundleHead, Cursor, DEFAULT_TAIL, EgressList, ErrorBody, ErrorCode, EventPage, FileKey, LabelSelector, LogContainer, LogLines, RepoName, RepoReceipt, Revision, Sandbox,
    SandboxList, SandboxName, SandboxPatch, SandboxSpec, Scope, Task, TaskId, TaskList, TaskSpec, Template, TemplateList, TemplateName, ValidationError, VolumeChoice,
    api::GIT_BUNDLE, parse_if_match, parse_tail, parse_wait,
};

/// The most a JSON body may be: a sandbox's spec with 512 KiB of files, in base64, and room.
pub const JSON_LIMIT: usize = 1024 * 1024;
/// The most one file may be: all of a sandbox's files share this much.
pub const FILE_LIMIT: usize = yard_types::MAX_FILES_TOTAL_BYTES;
/// The most a repository's bundle may be.
pub const BUNDLE_LIMIT: usize = 256 * 1024 * 1024;
/// The most of a bundle read before its refs are known: the header, and the pack's first bytes.
pub const BUNDLE_HEADER_LIMIT: usize = 1024 * 1024;
/// The name of a cookie Yard would set, were it to set one: the gateway drops any it's sent.
pub const COOKIE_PREFIX: &str = "yard";
/// How much of a refused body is read and thrown away, so the 413 reaches the client: closing
/// a connection with its bytes unread resets it, and the answer with it.
const DRAIN_CAP: usize = 16 * 1024 * 1024;
const DRAIN_TIME: Duration = Duration::from_secs(5);

pub type Result<T, E = ApiError> = std::result::Result<T, E>;

/// An error answer: a status and its body.
#[derive(Debug)]
pub struct ApiError {
    pub status: u16,
    pub body: ErrorBody,
}

impl ApiError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self { status: code.status(), body: ErrorBody::new(code, message) }
    }

    pub fn with_sandbox(mut self, s: Sandbox) -> Self {
        self.body = self.body.with_sandbox(s);
        self
    }

    pub fn with_task(mut self, t: Task) -> Self {
        self.body = self.body.with_task(t);
        self
    }

    pub fn code(&self) -> ErrorCode {
        self.body.error.code
    }
}

impl From<ValidationError> for ApiError {
    fn from(e: ValidationError) -> Self {
        ApiError::new(e.code(), e.to_string())
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let status = StatusCode::from_u16(self.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        (status, Json(self.body)).into_response()
    }
}

pub fn err(code: ErrorCode, message: impl Into<String>) -> ApiError {
    ApiError::new(code, message)
}

/// Who a token is: its tenant, and what it may do there.
#[derive(Clone, Debug)]
pub struct Principal {
    pub tenant: String,
    pub scopes: BTreeSet<Scope>,
}

/// Where a cursor stands: the server's epoch (a restart starts another) and the last `seq` read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CursorPos {
    pub epoch: String,
    pub seq: u64,
}

impl CursorPos {
    pub fn new(epoch: &str, seq: u64) -> Self {
        CursorPos { epoch: epoch.to_string(), seq }
    }

    /// The opaque form a client sees.
    pub fn encode(&self) -> Cursor {
        let raw = format!("y1.{}.{}", self.epoch, self.seq);
        Cursor::new(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(raw)).expect("base64 is a cursor")
    }

    /// 400 for a cursor that isn't Yard's. Whether it's this epoch's, and not past the newest
    /// event, is the backend's to say.
    pub fn decode(c: &str) -> Result<Self> {
        let bad = || err(ErrorCode::InvalidRequest, "that cursor isn't one of Yard's");
        let raw = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(c).map_err(|_| bad())?;
        let raw = String::from_utf8(raw).map_err(|_| bad())?;
        let mut parts = raw.splitn(3, '.');
        match (parts.next(), parts.next(), parts.next().map(str::parse::<u64>)) {
            (Some("y1"), Some(epoch), Some(Ok(seq))) if !epoch.is_empty() => Ok(CursorPos::new(epoch, seq)),
            _ => Err(bad()),
        }
    }
}

/// 410 for a cursor from another epoch or before the oldest event kept.
pub fn cursor_expired() -> ApiError {
    err(ErrorCode::CursorExpired, "that cursor is from before the oldest event kept, or from before a restart: list again")
}

/// Which of a sandbox's servers a gateway request is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Upstream {
    /// Rex: a connection wakes a paused sandbox, and is held while it starts.
    Rex,
    /// deckhand: never wakes one, and answers 409 unless it's ready.
    Deckhand,
}

/// What decides each request, once [`router`] has parsed it and checked its token's scope.
///
/// Tasks, repositories and bundles answer 404 unless a backend serves them.
pub trait Backend: Send + Sync + 'static {
    /// Who a bearer token is, or `None` for one Yard doesn't know.
    fn authenticate(&self, token: &str) -> impl Future<Output = Option<Principal>> + Send;

    fn templates(&self, who: &Principal) -> impl Future<Output = Result<Vec<Template>>> + Send;
    fn template(&self, who: &Principal, name: &TemplateName) -> impl Future<Output = Result<Template>> + Send;

    /// `true` when it made one.
    fn put_sandbox(&self, who: &Principal, name: &SandboxName, spec: SandboxSpec) -> impl Future<Output = Result<(bool, Sandbox)>> + Send;
    fn sandbox(&self, who: &Principal, name: &SandboxName) -> impl Future<Output = Result<Sandbox>> + Send;
    /// The tenant's sandboxes matching every selector, and a cursor from the same moment.
    fn sandboxes(&self, who: &Principal, selectors: &[LabelSelector]) -> impl Future<Output = Result<SandboxList>> + Send;
    fn patch_sandbox(&self, who: &Principal, name: &SandboxName, if_match: Option<Revision>, patch: SandboxPatch) -> impl Future<Output = Result<Sandbox>> + Send;
    fn delete_sandbox(&self, who: &Principal, name: &SandboxName, volume: VolumeChoice) -> impl Future<Output = Result<Sandbox>> + Send;
    fn pause(&self, who: &Principal, name: &SandboxName) -> impl Future<Output = Result<Sandbox>> + Send;
    fn resume(&self, who: &Principal, name: &SandboxName) -> impl Future<Output = Result<Sandbox>> + Send;
    fn put_file(&self, who: &Principal, name: &SandboxName, key: &FileKey, if_match: Option<Revision>, bytes: Bytes) -> impl Future<Output = Result<Sandbox>> + Send;

    /// Events after `from` (from now, without one), waiting up to `wait` for the first. An
    /// empty answer's cursor is `from`, or past the events that didn't match.
    fn events(&self, who: &Principal, from: Option<CursorPos>, wait: Duration, selectors: &[LabelSelector]) -> impl Future<Output = Result<EventPage>> + Send;

    /// A request for the sandbox's Rex or deckhand, its URI already the sandbox's own path, and
    /// with nothing of the caller's token left on it.
    fn gateway(&self, who: &Principal, name: SandboxName, to: Upstream, req: Request) -> impl Future<Output = Response> + Send;

    /// A repository coming in as a git bundle, streamed: its refs are read from the header first,
    /// and the rest passes through as it arrives.
    fn put_repo(&self, who: &Principal, name: &SandboxName, repo: &RepoName, bundle: BundleIn) -> impl Future<Output = Result<RepoReceipt>> + Send {
        let _ = (who, name, repo, bundle);
        async { Err(no_such("repository route")) }
    }
    fn put_task(&self, who: &Principal, id: &TaskId, spec: TaskSpec) -> impl Future<Output = Result<(bool, Task)>> + Send {
        let _ = (who, id, spec);
        async { Err(no_such("task route")) }
    }
    fn task(&self, who: &Principal, id: &TaskId) -> impl Future<Output = Result<Task>> + Send {
        let _ = (who, id);
        async { Err(no_such("task route")) }
    }
    fn tasks(&self, who: &Principal, selectors: &[LabelSelector], sandbox: Option<&SandboxName>) -> impl Future<Output = Result<TaskList>> + Send {
        let _ = (who, selectors, sandbox);
        async { Err(no_such("task route")) }
    }
    fn cancel_task(&self, who: &Principal, id: &TaskId) -> impl Future<Output = Result<Task>> + Send {
        let _ = (who, id);
        async { Err(no_such("task route")) }
    }
    /// The task's commits as a git bundle, streamed; `None` when there's nothing new (204). Pass
    /// a body through [`BundleOut::capped`]: one that runs past [`BUNDLE_LIMIT`] breaks off.
    fn bundle(&self, who: &Principal, id: &TaskId) -> impl Future<Output = Result<Option<BundleOut>>> + Send {
        let _ = (who, id);
        async { Err(no_such("bundle route")) }
    }
    /// The last `tail` lines (already capped at [`yard_types::MAX_TAIL`]) of one of the
    /// sandbox's containers. 409 `wrong_phase`, carrying the sandbox, when it has no pod.
    fn logs(&self, who: &Principal, name: &SandboxName, container: LogContainer, tail: u32) -> impl Future<Output = Result<LogLines>> + Send {
        let _ = (who, name, container, tail);
        async { Err(no_such("logs route")) }
    }
    /// The last `tail` of yard-egress's decisions about the sandbox.
    fn egress(&self, who: &Principal, name: &SandboxName, tail: u32) -> impl Future<Output = Result<EgressList>> + Send {
        let _ = (who, name, tail);
        async { Err(no_such("egress route")) }
    }
}

fn no_such(what: &str) -> ApiError {
    err(ErrorCode::NotFound, format!("this server has no {what} yet"))
}

type B<T> = State<Arc<T>>;
type Who = Extension<Principal>;
type Answer = Result<Response>;

/// API v0 and the gateway, answered by `backend`.
pub fn router<T: Backend>(backend: Arc<T>) -> Router {
    Router::new()
        .route("/v1/templates", get(list_templates::<T>))
        .route("/v1/templates/{template}", get(get_template::<T>))
        .route("/v1/sandboxes", get(list_sandboxes::<T>))
        .route("/v1/sandboxes/{name}", put(put_sandbox::<T>).get(get_sandbox::<T>).patch(patch_sandbox::<T>).delete(delete_sandbox::<T>))
        .route("/v1/sandboxes/{name}/pause", post(pause::<T>))
        .route("/v1/sandboxes/{name}/resume", post(resume::<T>))
        .route("/v1/sandboxes/{name}/files/{key}", put(put_file::<T>))
        .route("/v1/sandboxes/{name}/repos/{repo}", put(put_repo::<T>))
        .route("/v1/sandboxes/{name}/logs", get(get_logs::<T>))
        .route("/v1/sandboxes/{name}/egress", get(get_egress::<T>))
        .route("/v1/events", get(events::<T>))
        .route("/v1/tasks", get(list_tasks::<T>))
        .route("/v1/tasks/{id}", put(put_task::<T>).get(get_task::<T>).delete(cancel_task::<T>))
        .route("/v1/tasks/{id}/bundle", get(get_bundle::<T>))
        .route("/s/{name}/api", any(gateway::<T>))
        .route("/s/{name}/api/{*rest}", any(gateway::<T>))
        .route("/s/{name}/deckhand", any(gateway::<T>))
        .route("/s/{name}/deckhand/{*rest}", any(gateway::<T>))
        .fallback(no_route)
        .method_not_allowed_fallback(wrong_method)
        .layer(middleware::from_fn_with_state(backend.clone(), authenticate::<T>))
        .with_state(backend)
}

/// `Authorization: Bearer <token>` on every route, the gateway's included.
async fn authenticate<T: Backend>(State(b): B<T>, mut req: Request, next: Next) -> Response {
    let token = req.headers().get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()).and_then(|v| v.strip_prefix("Bearer ")).map(|t| t.trim().to_string());
    let who = match token {
        Some(t) if !t.is_empty() => b.authenticate(&t).await,
        _ => None,
    };
    match who {
        Some(p) => {
            req.extensions_mut().insert(p);
            next.run(req).await
        }
        None => err(ErrorCode::Unauthenticated, "a request needs Authorization: Bearer with a token Yard knows").into_response(),
    }
}

async fn no_route(method: Method, uri: Uri) -> ApiError {
    err(ErrorCode::NotFound, format!("no route {method} {}", uri.path()))
}

/// 405, with `Allow` from the route table.
async fn wrong_method(method: Method, uri: Uri) -> Response {
    let allowed = allowed_methods(uri.path());
    let mut r = err(ErrorCode::MethodNotAllowed, format!("{} takes {}, not {method}", uri.path(), allowed.join(", "))).into_response();
    if let Ok(v) = HeaderValue::from_str(&allowed.join(", ")) {
        r.headers_mut().insert(header::ALLOW, v);
    }
    r
}

/// The methods the route table has for a path.
pub fn allowed_methods(path: &str) -> Vec<&'static str> {
    let segments: Vec<&str> = path.trim_end_matches('/').split('/').collect();
    let mut methods: Vec<&'static str> = yard_types::api::routes()
        .iter()
        .filter(|r| {
            let pattern: Vec<&str> = r.path.split('/').collect();
            pattern.len() == segments.len() && pattern.iter().zip(&segments).all(|(p, s)| (p.starts_with('{') && !s.is_empty()) || p == s)
        })
        .map(|r| r.method.as_str())
        .collect();
    methods.sort();
    methods.dedup();
    methods
}

fn need(who: &Principal, scope: Scope) -> Result<()> {
    if who.scopes.contains(&scope) { Ok(()) } else { Err(err(ErrorCode::Forbidden, format!("this route needs the {} scope", scope.as_str()))) }
}

pub fn parse<T: FromStr<Err = ValidationError>>(s: &str) -> Result<T> {
    s.parse().map_err(ApiError::from)
}

/// The body, refused before any of it is kept when it says it's over `limit`, and refused as soon
/// as it passes `limit` when it doesn't say. Nothing past `limit` is ever held: a refused body is
/// read and thrown away (up to a cap) only so the client hears the 413.
async fn read_body(headers: &HeaderMap, mut body: Body, limit: usize) -> Result<Bytes> {
    use http_body_util::BodyExt as _;
    let too_large = || err(ErrorCode::TooLarge, format!("the body is over {limit} bytes"));
    if let Some(len) = headers.get(header::CONTENT_LENGTH).and_then(|v| v.to_str().ok()).and_then(|v| v.parse::<u64>().ok())
        && len > limit as u64
    {
        drain(body).await;
        return Err(too_large());
    }
    let mut buf = Vec::new();
    while let Some(frame) = body.frame().await {
        let frame = frame.map_err(|_| err(ErrorCode::InvalidRequest, "the body broke off"))?;
        if let Ok(data) = frame.into_data() {
            if buf.len() + data.len() > limit {
                drain(body).await;
                return Err(too_large());
            }
            buf.extend_from_slice(&data);
        }
    }
    Ok(Bytes::from(buf))
}

/// Reads what's left of a body and throws it away, up to a cap and a time limit.
async fn drain(mut body: Body) {
    use http_body_util::BodyExt as _;
    let _ = tokio::time::timeout(DRAIN_TIME, async {
        let mut seen = 0;
        while let Some(Ok(frame)) = body.frame().await {
            seen += frame.data_ref().map_or(0, |d| d.len());
            if seen > DRAIN_CAP {
                return;
            }
        }
    })
    .await;
}

async fn json_body<T: DeserializeOwned>(headers: &HeaderMap, body: Body) -> Result<T> {
    let bytes = read_body(headers, body, JSON_LIMIT).await?;
    serde_json::from_slice(&bytes).map_err(|e| err(ErrorCode::InvalidRequest, format!("the body isn't valid: {e}")))
}

/// The query's pairs, refusing any key not in `known`.
fn query<'a>(pairs: &'a [(String, String)], known: &[&str]) -> Result<impl Iterator<Item = (&'a str, &'a str)>> {
    if let Some((k, _)) = pairs.iter().find(|(k, _)| !known.contains(&k.as_str())) {
        return Err(err(ErrorCode::InvalidRequest, format!("unknown query parameter {k}")));
    }
    Ok(pairs.iter().map(|(k, v)| (k.as_str(), v.as_str())))
}

fn labels(pairs: &[(String, String)], known: &[&str]) -> Result<Vec<LabelSelector>> {
    query(pairs, known)?.filter(|(k, _)| *k == "label").map(|(_, v)| parse(v)).collect()
}

fn if_match(headers: &HeaderMap) -> Result<Option<Revision>> {
    match headers.get(header::IF_MATCH) {
        None => Ok(None),
        Some(v) => {
            let v = v.to_str().map_err(|_| err(ErrorCode::InvalidRequest, "If-Match isn't text"))?;
            parse_if_match(v).map(Some).map_err(ApiError::from)
        }
    }
}

fn ok<T: serde::Serialize>(status: u16, body: T) -> Answer {
    Ok((StatusCode::from_u16(status).expect("a status of ours"), Json(body)).into_response())
}

// ---- Templates ----

async fn list_templates<T: Backend>(State(b): B<T>, Extension(who): Who) -> Answer {
    need(&who, Scope::Read)?;
    ok(200, TemplateList { templates: b.templates(&who).await? })
}

async fn get_template<T: Backend>(State(b): B<T>, Extension(who): Who, Path(name): Path<String>) -> Answer {
    need(&who, Scope::Read)?;
    let name: TemplateName = parse(&name)?;
    ok(200, b.template(&who, &name).await?)
}

// ---- Sandboxes ----

async fn put_sandbox<T: Backend>(State(b): B<T>, Extension(who): Who, Path(name): Path<String>, headers: HeaderMap, body: Body) -> Answer {
    need(&who, Scope::Manage)?;
    let name: SandboxName = parse(&name)?;
    let spec: SandboxSpec = json_body(&headers, body).await?;
    let (created, sandbox) = b.put_sandbox(&who, &name, spec).await?;
    ok(if created { 201 } else { 200 }, sandbox)
}

async fn get_sandbox<T: Backend>(State(b): B<T>, Extension(who): Who, Path(name): Path<String>) -> Answer {
    need(&who, Scope::Read)?;
    let name: SandboxName = parse(&name)?;
    ok(200, b.sandbox(&who, &name).await?)
}

async fn list_sandboxes<T: Backend>(State(b): B<T>, Extension(who): Who, Query(q): Query<Vec<(String, String)>>) -> Answer {
    need(&who, Scope::Read)?;
    let selectors = labels(&q, &["label"])?;
    ok(200, b.sandboxes(&who, &selectors).await?)
}

async fn patch_sandbox<T: Backend>(State(b): B<T>, Extension(who): Who, Path(name): Path<String>, headers: HeaderMap, body: Body) -> Answer {
    need(&who, Scope::Manage)?;
    let name: SandboxName = parse(&name)?;
    let if_match = if_match(&headers)?;
    let patch: SandboxPatch = json_body(&headers, body).await?;
    ok(200, b.patch_sandbox(&who, &name, if_match, patch).await?)
}

async fn delete_sandbox<T: Backend>(State(b): B<T>, Extension(who): Who, Path(name): Path<String>, Query(q): Query<Vec<(String, String)>>) -> Answer {
    need(&who, Scope::Manage)?;
    let name: SandboxName = parse(&name)?;
    let volume = query(&q, &["volume"])?.find(|(k, _)| *k == "volume").map(|(_, v)| v);
    let volume: VolumeChoice = parse(volume.ok_or_else(|| err(ErrorCode::InvalidRequest, "DELETE needs ?volume=keep or ?volume=delete"))?)?;
    ok(200, b.delete_sandbox(&who, &name, volume).await?)
}

async fn pause<T: Backend>(State(b): B<T>, Extension(who): Who, Path(name): Path<String>) -> Answer {
    need(&who, Scope::Manage)?;
    let name: SandboxName = parse(&name)?;
    ok(200, b.pause(&who, &name).await?)
}

async fn resume<T: Backend>(State(b): B<T>, Extension(who): Who, Path(name): Path<String>) -> Answer {
    need(&who, Scope::Manage)?;
    let name: SandboxName = parse(&name)?;
    ok(200, b.resume(&who, &name).await?)
}

async fn put_file<T: Backend>(State(b): B<T>, Extension(who): Who, Path((name, key)): Path<(String, String)>, headers: HeaderMap, body: Body) -> Answer {
    need(&who, Scope::Manage)?;
    let name: SandboxName = parse(&name)?;
    let key: FileKey = parse(&key)?;
    let if_match = if_match(&headers)?;
    let bytes = read_body(&headers, body, FILE_LIMIT).await?;
    ok(200, b.put_file(&who, &name, &key, if_match, bytes).await?)
}

async fn put_repo<T: Backend>(State(b): B<T>, Extension(who): Who, Path((name, repo)): Path<(String, String)>, headers: HeaderMap, body: Body) -> Answer {
    need(&who, Scope::Manage)?;
    let name: SandboxName = parse(&name)?;
    let repo: RepoName = parse(&repo)?;
    let bundle = BundleIn::read(&headers, body).await?;
    let left = bundle.left.clone();
    let answer = b.put_repo(&who, &name, &repo, bundle).await;
    // Cut off for its size: the rest is read before the 413 goes.
    let rest = left.lock().expect("left").take();
    if let Some(rest) = rest {
        drain(rest).await;
    }
    ok(200, answer?)
}

/// A git bundle on its way in. Its refs come from the header, read before anything else; `body`
/// is the whole bundle, header included, as it arrives. Past [`BUNDLE_LIMIT`] the body breaks off
/// with an error, so a backend that streams it on fails part way, and the connection may close;
/// [`BundleIn::over`] then says why, so the answer is 413.
pub struct BundleIn {
    pub heads: Vec<BundleHead>,
    pub body: Body,
    /// Its length, when the client said.
    pub length: Option<u64>,
    over: Arc<AtomicBool>,
    left: Left,
}

/// What's left of a body that broke off for its size: read and thrown away (up to a cap) before
/// the 413, so the client hears it rather than a closed connection.
type Left = Arc<std::sync::Mutex<Option<Body>>>;

impl BundleIn {
    /// Reads the header and checks it's a bundle (400 when it isn't, 413 when the client says
    /// it's over the cap), keeping the rest of the body unread.
    pub async fn read(headers: &HeaderMap, mut body: Body) -> Result<BundleIn> {
        use http_body_util::BodyExt as _;
        let length = headers.get(header::CONTENT_LENGTH).and_then(|v| v.to_str().ok()).and_then(|v| v.parse::<u64>().ok());
        if length.is_some_and(|n| n > BUNDLE_LIMIT as u64) {
            drain(body).await;
            return Err(err(ErrorCode::TooLarge, format!("a bundle is at most {BUNDLE_LIMIT} bytes")));
        }
        let mut head = Vec::new();
        while !header_read(&head) {
            if head.len() > BUNDLE_HEADER_LIMIT {
                drain(body).await;
                return Err(err(ErrorCode::InvalidRequest, format!("not a git bundle: no pack within its first {BUNDLE_HEADER_LIMIT} bytes")));
            }
            match body.frame().await {
                None => break,
                Some(Err(_)) => return Err(err(ErrorCode::InvalidRequest, "the body broke off")),
                Some(Ok(frame)) => {
                    if let Ok(data) = frame.into_data() {
                        head.extend_from_slice(&data);
                    }
                }
            }
        }
        let heads = match bundle_heads(&head) {
            Ok(h) => h,
            Err(e) => {
                drain(body).await;
                return Err(e);
            }
        };
        let capped = Capped::new(Bytes::from(head), body, BUNDLE_LIMIT);
        let (over, left) = (capped.over.clone(), capped.left.clone());
        Ok(BundleIn { heads, body: Body::new(capped), length, over, left })
    }

    /// Whether the body ran past [`BUNDLE_LIMIT`], and broke off for it. A backend that streamed
    /// it and saw it fail asks this after, and answers [`BundleIn::too_large`].
    pub fn over(&self) -> Arc<AtomicBool> {
        self.over.clone()
    }

    pub fn too_large() -> ApiError {
        err(ErrorCode::TooLarge, format!("a bundle is at most {BUNDLE_LIMIT} bytes"))
    }

    /// The whole bundle in memory, for a backend that keeps it (as `yard-fake` does).
    pub async fn collect(self) -> Result<Bytes> {
        let over = self.over.clone();
        read_body(&HeaderMap::new(), self.body, BUNDLE_LIMIT).await.map_err(|e| if over.load(Ordering::Relaxed) { BundleIn::too_large() } else { e })
    }
}

/// Whether `b` holds a bundle's whole header and the start of its pack.
fn header_read(b: &[u8]) -> bool {
    b.windows(2).position(|w| w == b"\n\n").is_some_and(|end| b.len() >= end + 2 + 4)
}

/// A bundle on its way out: its body, cut off past [`BUNDLE_LIMIT`], and its length when known.
pub struct BundleOut {
    pub body: Body,
    pub length: Option<u64>,
}

impl BundleOut {
    /// One whose length isn't known: past the cap it breaks off.
    pub fn capped(body: Body) -> BundleOut {
        BundleOut { body: Body::new(Capped::new(Bytes::new(), body, BUNDLE_LIMIT)), length: None }
    }

    /// One whose length is known: over the cap it's refused (413) before its first byte, and
    /// otherwise sent with its length.
    pub fn sized(body: Body, length: u64) -> Result<BundleOut> {
        if length > BUNDLE_LIMIT as u64 {
            return Err(BundleIn::too_large());
        }
        Ok(BundleOut { length: Some(length), ..BundleOut::capped(body) })
    }
}

/// A body that yields `head` first, then `rest`, and breaks off with an error once the two pass
/// `limit`.
struct Capped {
    head: Option<Bytes>,
    /// The rest, until it broke off; then in `left`.
    rest: Option<Body>,
    seen: usize,
    limit: usize,
    /// Set when it broke off for passing `limit`.
    over: Arc<AtomicBool>,
    left: Left,
}

impl Capped {
    fn new(head: Bytes, rest: Body, limit: usize) -> Capped {
        let seen = head.len();
        Capped { head: (!head.is_empty()).then_some(head), rest: Some(rest), seen, limit, over: Arc::default(), left: Arc::default() }
    }
}

impl axum::body::HttpBody for Capped {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(mut self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> std::task::Poll<Option<std::result::Result<http_body::Frame<Bytes>, axum::Error>>> {
        use std::task::Poll;
        if let Some(head) = self.head.take() {
            return Poll::Ready(Some(Ok(http_body::Frame::data(head))));
        }
        let Some(rest) = self.rest.as_mut() else { return Poll::Ready(None) };
        match std::pin::Pin::new(rest).poll_frame(cx) {
            Poll::Ready(Some(Ok(frame))) => {
                self.seen += frame.data_ref().map_or(0, |d| d.len());
                if self.seen > self.limit {
                    self.over.store(true, Ordering::Relaxed);
                    *self.left.lock().expect("left") = self.rest.take();
                    return Poll::Ready(Some(Err(axum::Error::new(format!("a bundle is at most {} bytes", self.limit)))));
                }
                Poll::Ready(Some(Ok(frame)))
            }
            other => other,
        }
    }
}

/// The refs a git bundle carries, from its header; 400 for anything that isn't one.
pub fn bundle_heads(b: &[u8]) -> Result<Vec<BundleHead>> {
    let bad = |why: &str| err(ErrorCode::InvalidRequest, format!("not a git bundle: {why}"));
    let rest = b.strip_prefix(b"# v2 git bundle\n").or_else(|| b.strip_prefix(b"# v3 git bundle\n")).ok_or_else(|| bad("no bundle header"))?;
    let end = rest.windows(2).position(|w| w == b"\n\n").ok_or_else(|| bad("the header doesn't end"))?;
    let header = std::str::from_utf8(&rest[..end]).map_err(|_| bad("the header isn't text"))?;
    if !rest[end + 2..].starts_with(b"PACK") {
        return Err(bad("no pack after the header"));
    }
    let mut heads = Vec::new();
    for line in header.lines().filter(|l| !l.starts_with('@') && !l.starts_with('-')) {
        let (commit, name) = line.split_once(' ').ok_or_else(|| bad("a ref line isn't `<commit> <ref>`"))?;
        if !matches!(commit.len(), 40 | 64) || !commit.bytes().all(|c| c.is_ascii_hexdigit()) {
            return Err(bad("a ref's commit isn't a hash"));
        }
        heads.push(BundleHead { name: name.to_string(), commit: commit.to_string() });
    }
    if heads.is_empty() {
        return Err(bad("it carries no refs"));
    }
    Ok(heads)
}

// ---- Events ----

async fn events<T: Backend>(State(b): B<T>, Extension(who): Who, Query(q): Query<Vec<(String, String)>>) -> Answer {
    need(&who, Scope::Read)?;
    let known = ["cursor", "wait", "label"];
    let selectors = labels(&q, &known)?;
    let from = query(&q, &known)?.find(|(k, _)| *k == "cursor").map(|(_, v)| CursorPos::decode(v)).transpose()?;
    let wait = query(&q, &known)?.find(|(k, _)| *k == "wait").map(|(_, v)| parse_wait(v)).transpose()?.unwrap_or(0);
    ok(200, b.events(&who, from, Duration::from_secs(wait), &selectors).await?)
}

// ---- Tasks ----

async fn put_task<T: Backend>(State(b): B<T>, Extension(who): Who, Path(id): Path<String>, headers: HeaderMap, body: Body) -> Answer {
    need(&who, Scope::Manage)?;
    let id: TaskId = parse(&id)?;
    let spec: TaskSpec = json_body(&headers, body).await?;
    let (created, task) = b.put_task(&who, &id, spec).await?;
    ok(if created { 201 } else { 200 }, task)
}

async fn get_task<T: Backend>(State(b): B<T>, Extension(who): Who, Path(id): Path<String>) -> Answer {
    need(&who, Scope::Read)?;
    let id: TaskId = parse(&id)?;
    ok(200, b.task(&who, &id).await?)
}

async fn list_tasks<T: Backend>(State(b): B<T>, Extension(who): Who, Query(q): Query<Vec<(String, String)>>) -> Answer {
    need(&who, Scope::Read)?;
    let known = ["label", "sandbox"];
    let selectors = labels(&q, &known)?;
    let sandbox = query(&q, &known)?.find(|(k, _)| *k == "sandbox").map(|(_, v)| parse::<SandboxName>(v)).transpose()?;
    ok(200, b.tasks(&who, &selectors, sandbox.as_ref()).await?)
}

// ---- Logs and egress ----

async fn get_logs<T: Backend>(State(b): B<T>, Extension(who): Who, Path(name): Path<String>, Query(q): Query<Vec<(String, String)>>) -> Answer {
    need(&who, Scope::Attach)?;
    let name: SandboxName = parse(&name)?;
    let (mut container, mut tail) = (LogContainer::Rex, DEFAULT_TAIL);
    for (k, v) in query(&q, &["container", "tail"])? {
        match k {
            "container" => container = parse(v)?,
            _ => tail = parse_tail(v)?,
        }
    }
    ok(200, b.logs(&who, &name, container, tail).await?)
}

async fn get_egress<T: Backend>(State(b): B<T>, Extension(who): Who, Path(name): Path<String>, Query(q): Query<Vec<(String, String)>>) -> Answer {
    need(&who, Scope::Read)?;
    let name: SandboxName = parse(&name)?;
    let mut tail = DEFAULT_TAIL;
    for (_, v) in query(&q, &["tail"])? {
        tail = parse_tail(v)?;
    }
    ok(200, b.egress(&who, &name, tail).await?)
}

async fn cancel_task<T: Backend>(State(b): B<T>, Extension(who): Who, Path(id): Path<String>) -> Answer {
    need(&who, Scope::Manage)?;
    let id: TaskId = parse(&id)?;
    ok(200, b.cancel_task(&who, &id).await?)
}

async fn get_bundle<T: Backend>(State(b): B<T>, Extension(who): Who, Path(id): Path<String>) -> Answer {
    need(&who, Scope::Manage)?;
    let id: TaskId = parse(&id)?;
    match b.bundle(&who, &id).await? {
        None => Ok(StatusCode::NO_CONTENT.into_response()),
        Some(BundleOut { body, length }) => {
            let mut r = ([(header::CONTENT_TYPE, GIT_BUNDLE)], body).into_response();
            if let Some(n) = length {
                r.headers_mut().insert(header::CONTENT_LENGTH, HeaderValue::from(n));
            }
            Ok(r)
        }
    }
}

// ---- The gateway ----

/// `/s/{name}/api/…` and `/s/{name}/deckhand/…`: the sandbox's own path (`/api/…` for Rex,
/// `/…` for deckhand), and the request without the caller's token.
async fn gateway<T: Backend>(State(b): B<T>, Extension(who): Who, mut req: Request) -> Response {
    let r = async {
        need(&who, Scope::Attach)?;
        let (name, to, path) = gateway_route(req.uri()).ok_or_else(|| err(ErrorCode::NotFound, format!("no route {}", req.uri().path())))?;
        let name: SandboxName = parse(&name)?;
        *req.uri_mut() = path.parse().map_err(|_| err(ErrorCode::InvalidRequest, "that path can't be passed on"))?;
        strip_credentials(req.headers_mut());
        Ok::<_, ApiError>((name, to))
    }
    .await;
    match r {
        Ok((name, to)) => b.gateway(&who, name, to, req).await,
        Err(e) => e.into_response(),
    }
}

/// The sandbox, which of its servers, and the path (with the query) to send it.
pub fn gateway_route(uri: &Uri) -> Option<(String, Upstream, String)> {
    let rest = uri.path().strip_prefix("/s/")?;
    let (name, rest) = rest.split_once('/')?;
    let query = uri.query().map(|q| format!("?{q}")).unwrap_or_default();
    let (to, path) = if rest == "api" || rest.starts_with("api/") {
        (Upstream::Rex, format!("/{rest}"))
    } else {
        let r = rest.strip_prefix("deckhand")?;
        if !r.is_empty() && !r.starts_with('/') {
            return None;
        }
        (Upstream::Deckhand, if r.is_empty() { "/".to_string() } else { r.to_string() })
    };
    Some((name.to_string(), to, format!("{path}{query}")))
}

/// Takes the caller's token off a request bound for a sandbox: `Authorization`, and any cookie
/// whose name starts with `yard` (Yard sets none in v0; a future one can't leak either).
pub fn strip_credentials(headers: &mut HeaderMap) {
    headers.remove(header::AUTHORIZATION);
    headers.remove(header::PROXY_AUTHORIZATION);
    let kept: Vec<String> = headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .map(str::trim)
        .filter(|c| !c.is_empty() && !c.split('=').next().unwrap_or("").trim().to_ascii_lowercase().starts_with(COOKIE_PREFIX))
        .map(String::from)
        .collect();
    headers.remove(header::COOKIE);
    if !kept.is_empty()
        && let Ok(v) = HeaderValue::from_str(&kept.join("; "))
    {
        headers.insert(header::COOKIE, v);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursors_round_trip_and_refuse_others() {
        let c = CursorPos::new("abc123", 42);
        assert_eq!(CursorPos::decode(c.encode().as_ref()).unwrap(), c);
        for bad in ["", "not-a-cursor", "eTIuLjQy", "eTEuYWJjLng"] {
            assert_eq!(CursorPos::decode(bad).unwrap_err().code(), ErrorCode::InvalidRequest, "{bad}");
        }
    }

    #[test]
    fn gateway_paths() {
        let r = |p: &str| gateway_route(&p.parse().unwrap());
        assert_eq!(r("/s/sb1/api/control"), Some(("sb1".into(), Upstream::Rex, "/api/control".into())));
        assert_eq!(r("/s/sb1/api"), Some(("sb1".into(), Upstream::Rex, "/api".into())));
        assert_eq!(r("/s/sb1/api/data?x=1"), Some(("sb1".into(), Upstream::Rex, "/api/data?x=1".into())));
        assert_eq!(r("/s/sb1/deckhand/v1/agents"), Some(("sb1".into(), Upstream::Deckhand, "/v1/agents".into())));
        assert_eq!(r("/s/sb1/deckhand"), Some(("sb1".into(), Upstream::Deckhand, "/".into())));
        assert_eq!(r("/s/sb1/deckhandx/v1"), None);
        assert_eq!(r("/s/sb1/other"), None);
        assert_eq!(r("/s/sb1/apix"), None);
    }

    #[test]
    fn credentials_never_pass() {
        let mut h = HeaderMap::new();
        h.insert(header::AUTHORIZATION, HeaderValue::from_static("Bearer secret"));
        h.insert(header::PROXY_AUTHORIZATION, HeaderValue::from_static("Basic secret"));
        h.append(header::COOKIE, HeaderValue::from_static("yard_token=secret; theme=dark"));
        h.append(header::COOKIE, HeaderValue::from_static("Yard-Session=secret"));
        h.insert(header::USER_AGENT, HeaderValue::from_static("rex"));
        strip_credentials(&mut h);
        assert!(h.get(header::AUTHORIZATION).is_none() && h.get(header::PROXY_AUTHORIZATION).is_none());
        assert_eq!(h.get_all(header::COOKIE).iter().map(|v| v.to_str().unwrap()).collect::<Vec<_>>(), vec!["theme=dark"]);
        assert_eq!(h.get(header::USER_AGENT).unwrap(), "rex");
    }

    fn bundle(body: &[u8]) -> Vec<u8> {
        let mut b = b"# v2 git bundle\n0123456789012345678901234567890123456789 refs/heads/main\n\nPACK".to_vec();
        b.extend_from_slice(body);
        b
    }

    async fn all(body: Body) -> std::result::Result<Vec<u8>, String> {
        use http_body_util::BodyExt as _;
        body.collect().await.map(|c| c.to_bytes().to_vec()).map_err(|e| e.to_string())
    }

    #[tokio::test]
    async fn a_bundle_streams_through_whole_with_its_refs_read_first() {
        // In small pieces, so the header comes over several frames.
        let whole = bundle(&[7u8; 5000]);
        let pieces: Vec<std::result::Result<Bytes, std::io::Error>> = whole.chunks(13).map(|c| Ok(Bytes::copy_from_slice(c))).collect();
        let b = BundleIn::read(&HeaderMap::new(), Body::from_stream(tokio_stream_iter(pieces))).await.unwrap();
        assert_eq!(b.heads, vec![BundleHead { name: "refs/heads/main".into(), commit: "0123456789012345678901234567890123456789".into() }]);
        assert_eq!(all(b.body).await.unwrap(), whole);
    }

    #[tokio::test]
    async fn what_isnt_a_bundle_or_is_too_big_is_refused() {
        let e = BundleIn::read(&HeaderMap::new(), Body::from("not a bundle")).await.err().unwrap();
        assert_eq!(e.code(), ErrorCode::InvalidRequest);
        let mut h = HeaderMap::new();
        h.insert(header::CONTENT_LENGTH, HeaderValue::from(BUNDLE_LIMIT as u64 + 1));
        assert_eq!(BundleIn::read(&h, Body::from(bundle(b""))).await.err().unwrap().code(), ErrorCode::TooLarge);
        // A body that runs past the cap, with no length given, breaks off; the cap itself passes.
        let capped = |head: &[u8], rest: &[u8]| Body::new(Capped::new(Bytes::copy_from_slice(head), Body::from(rest.to_vec()), 10));
        assert_eq!(all(capped(b"abcd", b"efghij")).await.unwrap(), b"abcdefghij");
        assert!(all(capped(b"abcd", b"efghijk")).await.is_err());
        assert!(all(capped(b"", b"abcdefghijk")).await.is_err());
        // And it says so, for the 413, and keeps what the client hasn't sent yet to be read.
        let rest: Vec<std::result::Result<Bytes, std::io::Error>> = vec![Ok(Bytes::from_static(b"efghijk")), Ok(Bytes::from_static(b"lmnop"))];
        let c = Capped::new(Bytes::from_static(b"abcd"), Body::from_stream(tokio_stream_iter(rest)), 10);
        let (over, left) = (c.over.clone(), c.left.clone());
        assert!(all(Body::new(c)).await.is_err() && over.load(Ordering::Relaxed));
        let left = left.lock().unwrap().take().expect("what's left");
        assert_eq!(all(left).await.unwrap(), b"lmnop");
    }

    #[tokio::test]
    async fn a_bundle_out_of_known_length_over_the_cap_is_refused_before_its_first_byte() {
        let e = BundleOut::sized(Body::empty(), BUNDLE_LIMIT as u64 + 1).err().unwrap();
        assert_eq!(e.code(), ErrorCode::TooLarge);
        let b = BundleOut::sized(Body::from(&b"abc"[..]), 3).unwrap();
        assert_eq!((b.length, all(b.body).await.unwrap()), (Some(3), b"abc".to_vec()));
    }

    fn tokio_stream_iter<T: Send + Unpin + 'static>(items: Vec<T>) -> impl futures_core::Stream<Item = T> + Send + 'static {
        struct Iter<T>(std::vec::IntoIter<T>);
        impl<T: Unpin> futures_core::Stream for Iter<T> {
            type Item = T;
            fn poll_next(mut self: std::pin::Pin<&mut Self>, _: &mut std::task::Context<'_>) -> std::task::Poll<Option<T>> {
                std::task::Poll::Ready(self.0.next())
            }
        }
        Iter(items.into_iter())
    }

    #[test]
    fn allow_comes_from_the_route_table() {
        assert_eq!(allowed_methods("/v1/sandboxes/sb1"), vec!["DELETE", "GET", "PATCH", "PUT"]);
        assert_eq!(allowed_methods("/v1/sandboxes/sb1/pause"), vec!["POST"]);
        assert_eq!(allowed_methods("/v1/templates"), vec!["GET"]);
    }
}
