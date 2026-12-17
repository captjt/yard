//! API v0 over HTTP. Each handler checks its token's scope, parses what it was sent, and hands
//! the rest to the state; the gateway, repos and bundle routes and the event poll wait on the
//! fake's clock.

use std::{str::FromStr, sync::Arc};

use axum::{
    Extension, Json, Router,
    body::{Body, Bytes},
    extract::{Path, Query, Request, State},
    http::{HeaderMap, Method, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{any, get, post, put},
};
use base64::Engine as _;
use serde::de::DeserializeOwned;
use serde_json::json;
use yard_types::{
    BundleHead, Cursor, ErrorCode, EventPage, FileKey, LabelSelector, RepoName, Revision, SandboxList, SandboxName, SandboxPatch, SandboxSpec, Scope, TaskId, TaskList, TaskSpec,
    TemplateList, TemplateName, VolumeChoice, api::GIT_BUNDLE, parse_if_match, parse_wait,
};

use crate::{
    Shared,
    clock::plus,
    state::{ApiError, Poll, Principal},
};

type Sh = State<Arc<Shared>>;
type Answer = Result<Response, ApiError>;

/// The most a JSON body may be: a sandbox's spec with 512 KiB of files, in base64, and room.
const JSON_LIMIT: usize = 1024 * 1024;
const FILE_LIMIT: usize = yard_types::MAX_FILES_TOTAL_BYTES;
const BUNDLE_LIMIT: usize = 256 * 1024 * 1024;

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let status = StatusCode::from_u16(self.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        (status, Json(self.body)).into_response()
    }
}

fn err(code: ErrorCode, message: impl Into<String>) -> ApiError {
    ApiError::new(code, message)
}

pub fn router(shared: Arc<Shared>) -> Router {
    Router::new()
        .route("/v1/templates", get(list_templates))
        .route("/v1/templates/{template}", get(get_template))
        .route("/v1/sandboxes", get(list_sandboxes))
        .route("/v1/sandboxes/{name}", put(put_sandbox).get(get_sandbox).patch(patch_sandbox).delete(delete_sandbox))
        .route("/v1/sandboxes/{name}/pause", post(pause))
        .route("/v1/sandboxes/{name}/resume", post(resume))
        .route("/v1/sandboxes/{name}/files/{key}", put(put_file))
        .route("/v1/sandboxes/{name}/repos/{repo}", put(put_repo))
        .route("/v1/events", get(events))
        .route("/v1/tasks", get(list_tasks))
        .route("/v1/tasks/{id}", put(put_task).get(get_task).delete(cancel_task))
        .route("/v1/tasks/{id}/bundle", get(get_bundle))
        .route("/s/{name}/api", any(gateway_rex_root))
        .route("/s/{name}/api/{*rest}", any(gateway_rex))
        .route("/s/{name}/deckhand", any(gateway_deckhand_root))
        .route("/s/{name}/deckhand/{*rest}", any(gateway_deckhand))
        .fallback(no_route)
        .method_not_allowed_fallback(no_route)
        .layer(middleware::from_fn_with_state(shared.clone(), authenticate))
        .layer(middleware::from_fn_with_state(shared.clone(), faults))
        .with_state(shared)
}

/// The fault knobs: down answers 503 to everything, and a delay holds every request first.
async fn faults(State(sh): Sh, req: Request, next: Next) -> Response {
    let f = *sh.faults.lock().unwrap();
    if f.delay_ms > 0 {
        tokio::time::sleep(std::time::Duration::from_millis(f.delay_ms)).await;
    }
    if f.down {
        return err(ErrorCode::Unavailable, "Yard can't answer now").into_response();
    }
    next.run(req).await
}

/// `Authorization: Bearer <token>` on every route, the gateway's included.
async fn authenticate(State(sh): Sh, mut req: Request, next: Next) -> Response {
    let token = req.headers().get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()).and_then(|v| v.strip_prefix("Bearer "));
    match token.and_then(|t| sh.tokens.get(t.trim())) {
        Some(p) => {
            req.extensions_mut().insert(p.clone());
            next.run(req).await
        }
        None => err(ErrorCode::Unauthenticated, "a request needs Authorization: Bearer with a token Yard knows").into_response(),
    }
}

async fn no_route(method: Method, req: Request) -> ApiError {
    err(ErrorCode::NotFound, format!("no route {method} {}", req.uri().path()))
}

fn need(who: &Principal, scope: Scope) -> Result<(), ApiError> {
    if who.scopes.contains(&scope) { Ok(()) } else { Err(err(ErrorCode::Forbidden, format!("this route needs the {} scope", scope.as_str()))) }
}

fn parse<T: FromStr<Err = yard_types::ValidationError>>(s: &str) -> Result<T, ApiError> {
    s.parse().map_err(ApiError::from)
}

async fn read_body(body: Body, limit: usize) -> Result<Bytes, ApiError> {
    axum::body::to_bytes(body, limit).await.map_err(|_| err(ErrorCode::TooLarge, format!("the body is over {limit} bytes")))
}

async fn json_body<T: DeserializeOwned>(body: Body) -> Result<T, ApiError> {
    let bytes = read_body(body, JSON_LIMIT).await?;
    serde_json::from_slice(&bytes).map_err(|e| err(ErrorCode::InvalidRequest, format!("the body isn't valid: {e}")))
}

/// The query's pairs, refusing any key not in `known`.
fn query<'a>(pairs: &'a [(String, String)], known: &[&str]) -> Result<impl Iterator<Item = (&'a str, &'a str)>, ApiError> {
    if let Some((k, _)) = pairs.iter().find(|(k, _)| !known.contains(&k.as_str())) {
        return Err(err(ErrorCode::InvalidRequest, format!("unknown query parameter {k}")));
    }
    Ok(pairs.iter().map(|(k, v)| (k.as_str(), v.as_str())))
}

fn labels(pairs: &[(String, String)], known: &[&str]) -> Result<Vec<LabelSelector>, ApiError> {
    query(pairs, known)?.filter(|(k, _)| *k == "label").map(|(_, v)| parse(v)).collect()
}

fn if_match(headers: &HeaderMap) -> Result<Option<Revision>, ApiError> {
    match headers.get(header::IF_MATCH) {
        None => Ok(None),
        Some(v) => {
            let v = v.to_str().map_err(|_| err(ErrorCode::InvalidRequest, "If-Match isn't text"))?;
            parse_if_match(v).map(Some).map_err(ApiError::from)
        }
    }
}

fn ok<T: serde::Serialize>(status: u16, body: T) -> Answer {
    Ok((StatusCode::from_u16(status).unwrap(), Json(body)).into_response())
}

fn cursor(epoch: &str, seq: u64) -> Cursor {
    let raw = format!("y1.{epoch}.{seq}");
    Cursor::new(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(raw)).expect("base64 is a cursor")
}

/// A cursor's epoch and `seq`, or 400 for one that isn't Yard's.
fn read_cursor(c: &str) -> Result<(String, u64), ApiError> {
    let bad = || err(ErrorCode::InvalidRequest, "that cursor isn't one of Yard's");
    let raw = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(c).map_err(|_| bad())?;
    let raw = String::from_utf8(raw).map_err(|_| bad())?;
    let mut parts = raw.splitn(3, '.');
    match (parts.next(), parts.next(), parts.next().map(str::parse::<u64>)) {
        (Some("y1"), Some(epoch), Some(Ok(seq))) => Ok((epoch.to_string(), seq)),
        _ => Err(bad()),
    }
}

// ---- Templates ----

async fn list_templates(State(sh): Sh, Extension(who): Extension<Principal>) -> Answer {
    need(&who, Scope::Read)?;
    ok(200, TemplateList { templates: sh.with(|st, _| st.tenant(&who.tenant).templates()) })
}

async fn get_template(State(sh): Sh, Extension(who): Extension<Principal>, Path(name): Path<String>) -> Answer {
    need(&who, Scope::Read)?;
    let name: TemplateName = parse(&name)?;
    ok(200, sh.with(|st, _| st.tenant(&who.tenant).template_named(&name))?)
}

// ---- Sandboxes ----

async fn put_sandbox(State(sh): Sh, Extension(who): Extension<Principal>, Path(name): Path<String>, body: Body) -> Answer {
    need(&who, Scope::Manage)?;
    let name: SandboxName = parse(&name)?;
    let spec: SandboxSpec = json_body(body).await?;
    let (created, sandbox) = sh.with(|st, now| st.tenant(&who.tenant).put_sandbox(&name, spec, now))?;
    ok(if created { 201 } else { 200 }, sandbox)
}

async fn get_sandbox(State(sh): Sh, Extension(who): Extension<Principal>, Path(name): Path<String>) -> Answer {
    need(&who, Scope::Read)?;
    let name: SandboxName = parse(&name)?;
    ok(200, sh.with(|st, _| st.tenant(&who.tenant).sandbox(&name))?)
}

async fn list_sandboxes(State(sh): Sh, Extension(who): Extension<Principal>, Query(q): Query<Vec<(String, String)>>) -> Answer {
    need(&who, Scope::Read)?;
    let selectors = labels(&q, &["label"])?;
    let list = sh.with(|st, _| {
        let epoch = st.epoch.clone();
        let t = st.tenant(&who.tenant);
        SandboxList { sandboxes: t.list(&selectors), cursor: cursor(&epoch, t.last_seq()) }
    });
    ok(200, list)
}

async fn patch_sandbox(State(sh): Sh, Extension(who): Extension<Principal>, Path(name): Path<String>, headers: HeaderMap, body: Body) -> Answer {
    need(&who, Scope::Manage)?;
    let name: SandboxName = parse(&name)?;
    let if_match = if_match(&headers)?;
    let patch: SandboxPatch = json_body(body).await?;
    ok(200, sh.with(|st, now| st.tenant(&who.tenant).patch(&name, if_match, patch, now))?)
}

async fn delete_sandbox(State(sh): Sh, Extension(who): Extension<Principal>, Path(name): Path<String>, Query(q): Query<Vec<(String, String)>>) -> Answer {
    need(&who, Scope::Manage)?;
    let name: SandboxName = parse(&name)?;
    let volume = query(&q, &["volume"])?.find(|(k, _)| *k == "volume").map(|(_, v)| v);
    let volume: VolumeChoice = parse(volume.ok_or_else(|| err(ErrorCode::InvalidRequest, "DELETE needs ?volume=keep or ?volume=delete"))?)?;
    ok(200, sh.with(|st, now| st.tenant(&who.tenant).delete_sandbox(&name, volume, now))?)
}

async fn pause(State(sh): Sh, Extension(who): Extension<Principal>, Path(name): Path<String>) -> Answer {
    need(&who, Scope::Manage)?;
    let name: SandboxName = parse(&name)?;
    ok(200, sh.with(|st, now| st.tenant(&who.tenant).pause(&name, now))?)
}

async fn resume(State(sh): Sh, Extension(who): Extension<Principal>, Path(name): Path<String>) -> Answer {
    need(&who, Scope::Manage)?;
    let name: SandboxName = parse(&name)?;
    ok(200, sh.with(|st, now| st.tenant(&who.tenant).resume(&name, now))?)
}

async fn put_file(State(sh): Sh, Extension(who): Extension<Principal>, Path((name, key)): Path<(String, String)>, headers: HeaderMap, body: Body) -> Answer {
    need(&who, Scope::Manage)?;
    let name: SandboxName = parse(&name)?;
    let key: FileKey = parse(&key)?;
    let if_match = if_match(&headers)?;
    let bytes = read_body(body, FILE_LIMIT).await?;
    ok(200, sh.with(|st, now| st.tenant(&who.tenant).put_file(&name, &key, if_match, bytes.to_vec(), now))?)
}

/// Wakes a paused sandbox, and holds until it's ready: the gateway's Rex route, and the repos
/// and bundle routes. `deleted` is what a deleted one answers.
async fn wake_and_hold(sh: &Shared, tenant: &str, name: &SandboxName, deleted: ErrorCode, doing: &str) -> Result<(), ApiError> {
    let (ready, uid, deadline) = sh.with(|st, now| {
        let t = st.tenant(tenant);
        let ready = t.wake(name, now, deleted, doing)?;
        Ok::<_, ApiError>((ready, t.uid(name).unwrap_or_default(), plus(now, std::time::Duration::from_secs(sh.timing.wake_timeout_secs))))
    })?;
    if ready {
        return Ok(());
    }
    match sh.wait_until(deadline, |st, _| st.tenant(tenant).held(name, &uid, deleted, doing)).await {
        Some(answer) => answer,
        None => Err(err(ErrorCode::WakeTimeout, format!("sandbox {name} didn't become ready in time"))),
    }
}

async fn put_repo(State(sh): Sh, Extension(who): Extension<Principal>, Path((name, repo)): Path<(String, String)>, body: Body) -> Answer {
    need(&who, Scope::Manage)?;
    let name: SandboxName = parse(&name)?;
    let repo: RepoName = parse(&repo)?;
    let bytes = read_body(body, BUNDLE_LIMIT).await?;
    let heads = bundle_heads(&bytes)?;
    sh.with(|st, _| st.tenant(&who.tenant).sandbox(&name))?;
    wake_and_hold(&sh, &who.tenant, &name, ErrorCode::WrongPhase, "put a repository in").await?;
    ok(200, sh.with(|st, _| st.tenant(&who.tenant).put_repo(&name, &repo, heads, bytes.len() as u64))?)
}

/// The refs a git bundle carries, from its header; 400 for anything that isn't one.
fn bundle_heads(b: &[u8]) -> Result<Vec<BundleHead>, ApiError> {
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

async fn events(State(sh): Sh, Extension(who): Extension<Principal>, Query(q): Query<Vec<(String, String)>>) -> Answer {
    need(&who, Scope::Read)?;
    let known = ["cursor", "wait", "label"];
    let selectors = labels(&q, &known)?;
    let given = query(&q, &known)?.find(|(k, _)| *k == "cursor").map(|(_, v)| v.to_string());
    let wait = query(&q, &known)?.find(|(k, _)| *k == "wait").map(|(_, v)| parse_wait(v)).transpose()?.unwrap_or(0);
    let tenant = who.tenant.clone();
    let expired = || err(ErrorCode::CursorExpired, "that cursor is from before the oldest event kept, or from before a restart: list again");
    let (epoch, mut after, deadline) = sh.with(|st, now| {
        let deadline = plus(now, std::time::Duration::from_secs(wait));
        match &given {
            None => Ok((st.epoch.clone(), st.tenant(&tenant).last_seq(), deadline)),
            Some(c) => {
                let (epoch, seq) = read_cursor(c)?;
                if epoch != st.epoch {
                    return Err(expired());
                }
                if seq > st.tenant(&tenant).last_seq() {
                    return Err(err(ErrorCode::InvalidRequest, "that cursor isn't one of Yard's"));
                }
                Ok((epoch, seq, deadline))
            }
        }
    })?;
    let found = sh
        .wait_until(deadline, |st, _| {
            if st.epoch != epoch {
                return Some(Err(expired()));
            }
            match st.tenant(&tenant).poll(after, &selectors) {
                Poll::Expired => Some(Err(expired())),
                Poll::Events(events, through) if !events.is_empty() => Some(Ok(EventPage { events, cursor: cursor(&epoch, through) })),
                Poll::Events(_, through) => {
                    after = through;
                    None
                }
            }
        })
        .await;
    match found {
        Some(page) => ok(200, page?),
        None => ok(200, EventPage { events: vec![], cursor: cursor(&epoch, after) }),
    }
}

// ---- Tasks ----

async fn put_task(State(sh): Sh, Extension(who): Extension<Principal>, Path(id): Path<String>, body: Body) -> Answer {
    need(&who, Scope::Manage)?;
    let id: TaskId = parse(&id)?;
    let spec: TaskSpec = json_body(body).await?;
    let (created, task) = sh.with(|st, now| st.tenant(&who.tenant).put_task(&id, spec, now))?;
    ok(if created { 201 } else { 200 }, task)
}

async fn get_task(State(sh): Sh, Extension(who): Extension<Principal>, Path(id): Path<String>) -> Answer {
    need(&who, Scope::Read)?;
    let id: TaskId = parse(&id)?;
    ok(200, sh.with(|st, _| st.tenant(&who.tenant).task(&id))?)
}

async fn list_tasks(State(sh): Sh, Extension(who): Extension<Principal>, Query(q): Query<Vec<(String, String)>>) -> Answer {
    need(&who, Scope::Read)?;
    let known = ["label", "sandbox"];
    let selectors = labels(&q, &known)?;
    let sandbox = query(&q, &known)?.find(|(k, _)| *k == "sandbox").map(|(_, v)| parse::<SandboxName>(v)).transpose()?;
    let list = sh.with(|st, _| {
        let epoch = st.epoch.clone();
        let t = st.tenant(&who.tenant);
        TaskList { tasks: t.list_tasks(&selectors, sandbox.as_ref()), cursor: cursor(&epoch, t.last_seq()) }
    });
    ok(200, list)
}

async fn cancel_task(State(sh): Sh, Extension(who): Extension<Principal>, Path(id): Path<String>) -> Answer {
    need(&who, Scope::Manage)?;
    let id: TaskId = parse(&id)?;
    ok(200, sh.with(|st, now| st.tenant(&who.tenant).cancel_task(&id, now))?)
}

async fn get_bundle(State(sh): Sh, Extension(who): Extension<Principal>, Path(id): Path<String>) -> Answer {
    need(&who, Scope::Manage)?;
    let id: TaskId = parse(&id)?;
    let (sandbox, _) = sh.with(|st, _| st.tenant(&who.tenant).bundle_target(&id))?;
    wake_and_hold(&sh, &who.tenant, &sandbox, ErrorCode::WrongPhase, "read a bundle from").await?;
    match sh.with(|st, _| st.tenant(&who.tenant).bundle(&id)) {
        None => Ok(StatusCode::NO_CONTENT.into_response()),
        Some(bytes) => Ok(([(header::CONTENT_TYPE, GIT_BUNDLE)], bytes).into_response()),
    }
}

// ---- The gateway ----

async fn gateway_rex_root(sh: Sh, who: Extension<Principal>, method: Method, Path(name): Path<String>) -> Answer {
    gateway_rex(sh, who, method, Path((name, String::new()))).await
}

async fn gateway_rex(State(sh): Sh, Extension(who): Extension<Principal>, method: Method, Path((name, rest)): Path<(String, String)>) -> Answer {
    need(&who, Scope::Attach)?;
    let name: SandboxName = parse(&name)?;
    wake_and_hold(&sh, &who.tenant, &name, ErrorCode::NotFound, "connect to").await?;
    let generation = sh.with(|st, now| {
        let t = st.tenant(&who.tenant);
        t.touch(&name, now)?;
        t.sandbox(&name).map(|s| s.generation)
    })?;
    ok(200, json!({"passed_to": "rex", "sandbox": name, "generation": generation, "method": method.as_str(), "path": format!("/api/{rest}")}))
}

async fn gateway_deckhand_root(sh: Sh, who: Extension<Principal>, method: Method, Path(name): Path<String>) -> Answer {
    gateway_deckhand(sh, who, method, Path((name, String::new()))).await
}

/// deckhand's routes never wake a sandbox or wait for one, so nothing that polls a screen keeps
/// it up: 409 unless it's ready.
async fn gateway_deckhand(State(sh): Sh, Extension(who): Extension<Principal>, method: Method, Path((name, rest)): Path<(String, String)>) -> Answer {
    need(&who, Scope::Attach)?;
    let name: SandboxName = parse(&name)?;
    let generation = sh.with(|st, _| {
        let t = st.tenant(&who.tenant);
        let uid = t.uid(&name).unwrap_or_default();
        match t.held(&name, &uid, ErrorCode::NotFound, "reach deckhand in") {
            Some(Ok(())) => t.sandbox(&name).map(|s| s.generation),
            Some(Err(e)) => Err(e),
            None => Err(t.sandbox(&name).map_or_else(|e| e, |s| err(ErrorCode::WrongPhase, format!("sandbox {name} is starting")).with_sandbox(s))),
        }
    })?;
    ok(200, json!({"passed_to": "deckhand", "sandbox": name, "generation": generation, "method": method.as_str(), "path": format!("/deckhand/{rest}")}))
}
