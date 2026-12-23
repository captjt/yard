//! deckhand: the supervisor beside Rex in a Yard sandbox.
//!
//! It reaches Rex over the pod's Unix socket, as the same user, so Rex's peer-credential check
//! admits it. It serves a small HTTP API on :7298 that the controller and the gateway reach.
//!
//! Its one rule: never type into an agent without first reading the agent's screen and program
//! status. A resumed Claude Code can open with a one-time dialog, and text typed into a dialog
//! is lost or, worse, answers it.
//!
//!   GET    /livez                         deckhand itself answers (Kubernetes' liveness probe; never asks Rex)
//!   GET    /healthz                       Rex answers on its socket
//!   GET    /v1/agents                     every terminal with a program status, and whether it takes input
//!   GET    /v1/screen?session_id&block_id the last lines of a terminal
//!   GET    /v1/activity?ignore_client&probe  whether anything is going on, and whether an agent waits
//!   POST   /v1/prompt  {session_id, block_id, text, wait_ms?, dismiss?}
//!   POST   /v1/tasks   {id, uid, agent, prompt, repo?, ref?}  start the agent and type the prompt,
//!                      once per uid; with `repo`, in its own worktree on branch `yard/<id>`
//!   GET    /v1/tasks/{uid}?after&wait&seen&settle  what became of it
//!   DELETE /v1/tasks/{uid}                canceled; its agent interrupted if it was at work
//!   GET    /v1/repos                      repositories that came in as bundles, their branches
//!   PUT    /v1/repos/{name}               body: a git bundle; clones `~/work/<name>` or fetches into it
//!   GET    /v1/repos/{name}/bundle?branch the sandbox's commits as a bundle (204 when there are none)
//!
//! Settings, from the controller: `DECKHAND_AGENTS`, the agents a task may name (the template's,
//! comma-separated; each is a program on the PATH); `YARD_SANDBOX_UID`, the sandbox this pod is.
//! With it set, every `/v1` call must carry it in `x-yard-sandbox` (421 otherwise): a call meant
//! for a sandbox whose pod address this pod has since taken does nothing here.

mod probe;
mod repos;
mod tasks;

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::{Path, Query, Request, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use rex::{BlockRef, Client, Endpoint, Terminal, api};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::Mutex;

/// Dialogs deckhand may close by itself, by a phrase on screen. Anything else waits for a person.
const DISMISSABLE: &[&str] = &["Flicker-free output"];

struct Deckhand {
    socket: String,
    client: Mutex<Option<Client>>,
    attached: Mutex<HashSet<String>>,
    tasks: tasks::Tasks,
    repos: repos::Repos,
    /// When a caller last asked deckhand to do something (unix seconds): activity, for idling.
    last_request: AtomicI64,
}

type Shared = Arc<Deckhand>;

/// The most a repository's bundle may be, in or out: the API's own cap.
const BUNDLE_LIMIT: u64 = 256 * 1024 * 1024;

/// The longest deckhand waits on Rex for a read: a Rex that doesn't answer makes deckhand answer
/// 502 rather than hang, so its caller (the idle check) hears something, and counts it busy.
const REX_LIMIT: Duration = Duration::from_secs(10);

/// Runs a read of Rex within [`REX_LIMIT`].
async fn bounded<T>(f: impl std::future::Future<Output = anyhow::Result<T>>) -> anyhow::Result<T> {
    tokio::time::timeout(REX_LIMIT, f).await.unwrap_or_else(|_| Err(anyhow::anyhow!("Rex didn't answer within {}s", REX_LIMIT.as_secs())))
}

impl Deckhand {
    async fn rex(&self) -> anyhow::Result<Client> {
        let mut slot = self.client.lock().await;
        if let Some(c) = slot.as_ref() {
            return Ok(c.clone());
        }
        let c = bounded(async {
            Client::builder().name("deckhand").endpoint(Endpoint::parse(&self.socket)?).connect().await.map_err(|e| match e {
                // A sandbox image on an older Rex than deckhand's: say so, rather than only that
                // the two share no revision.
                rex::Error::NoCommonRevision(_) => anyhow::Error::new(e)
                    .context(format!("this sandbox's Rex is older than deckhand: deckhand speaks Rex's API revision {}, from Rex 1.1.0-preview.2", rex::api::API_REVISION)),
                e => e.into(),
            })
        })
        .await?;
        self.attached.lock().await.clear();
        *slot = Some(c.clone());
        // Rex's own story, once a connection: Rex logs at warn, so its log doesn't tell it.
        let (status, version) =
            bounded(async { Ok((c.call_raw("server.status", Value::Null).await?.payload, c.call_raw("server.version", Value::Null).await?.payload)) }).await.unwrap_or_default();
        log(
            "rex connected",
            json!({
                "socket": self.socket,
                "rex_version": version["rex_version"],
                "rex_started_at": status["started_at"],
                "sessions": status["session_count"],
            }),
        );
        Ok(c)
    }

    /// Drops the connection to Rex, whatever went wrong, so the next call opens a new one.
    async fn forget_rex(&self) {
        *self.client.lock().await = None;
    }

    /// Drop a connection Rex closed, so the next call opens a new one.
    async fn check<T>(&self, r: anyhow::Result<T>) -> anyhow::Result<T> {
        if let Err(e) = &r
            && let Some(rex::Error::ConnectionLost(_) | rex::Error::Closed) = e.downcast_ref::<rex::Error>()
        {
            *self.client.lock().await = None;
        }
        r
    }

    fn touch(&self) {
        self.last_request.store(jiff::Timestamp::now().as_second(), Ordering::Relaxed);
    }

    async fn attach(&self, c: &Client, session: &str) -> anyhow::Result<()> {
        let mut seen = self.attached.lock().await;
        if !seen.contains(session) {
            c.attach(session).await?;
            seen.insert(session.to_string());
        }
        Ok(())
    }
}

/// What a terminal would do with text typed now.
#[derive(Serialize, Debug, Clone, PartialEq)]
#[serde(tag = "input", rename_all = "snake_case")]
enum Input {
    /// The agent's prompt is empty and waiting.
    Ready,
    /// The agent is in a turn.
    Busy,
    /// A dialog is open: a permission prompt, a picker, a notice.
    Dialog { title: String, dismissable: bool },
    /// The agent wants a person to sign in.
    SignIn,
    /// Someone has typed into the agent's input box and not sent it.
    Draft,
    /// Starting up, or a screen deckhand doesn't recognize.
    Unknown,
}

/// Reads Claude Code's screen. `lines` is the bottom of the terminal, `state` its program status.
fn classify(lines: &[String], state: Option<&str>) -> Input {
    let text = lines.join("\n");
    let has = |s: &str| text.contains(s);
    if has("Select login method") || has("Paste code here") || has("Not logged in") || has("Please run /login") {
        return Input::SignIn;
    }
    let dialog_marks = ["enter to confirm", "Enter to confirm", "esc to cancel", "Esc to cancel", "Esc to exit", "Press Enter to continue"];
    if dialog_marks.iter().any(|m| has(m)) || state == Some("blocked") {
        let title = lines
            .iter()
            .map(|l| l.trim())
            .find(|l| !l.is_empty() && !is_rule(l) && !l.starts_with('❯') && !l.starts_with(|c: char| c.is_ascii_digit()))
            .unwrap_or("dialog")
            .to_string();
        let dismissable = DISMISSABLE.iter().any(|d| has(d));
        return Input::Dialog { title, dismissable };
    }
    if state == Some("working") || has("esc to interrupt") {
        return Input::Busy;
    }
    // The input box near the bottom: a rule, then "❯" and what's in the box. Empty, or Claude
    // Code's own placeholder (`Try "…"`), means ready. Anything else is a draft someone typed,
    // and typing more would mix the two.
    let n = lines.len();
    for i in n.saturating_sub(8)..n {
        let l = lines[i].trim();
        if let Some(rest) = l.strip_prefix('❯')
            && i > 0
            && is_rule(lines[i - 1].trim())
        {
            let rest = rest.trim();
            return if rest.is_empty() || rest.starts_with("Try \"") { Input::Ready } else { Input::Draft };
        }
    }
    Input::Unknown
}

fn is_rule(l: &str) -> bool {
    l.chars().count() >= 8 && l.chars().all(|c| c == '─' || c == '╌')
}

async fn status_state(c: &Client, b: &BlockRef) -> Option<String> {
    let out = c.call_block(b, api::terminal::ProgramStatus {}).await.ok()?;
    out.records.first().map(|r| r.state.clone())
}

async fn read(c: &Client, b: &BlockRef) -> anyhow::Result<(Vec<String>, Option<String>, Input)> {
    let lines = Terminal::new(c.clone(), b.clone()).tail(30).await?;
    let state = status_state(c, b).await;
    let input = classify(&lines, state.as_deref());
    Ok((lines, state, input))
}

/// Waits until the terminal takes input, closing dismissable dialogs if asked. Returns at once
/// for a sign-in or a dialog it may not close; waits out startup and turns until `timeout`.
async fn wait_input(c: &Client, b: &BlockRef, timeout: Duration, dismiss: bool) -> anyhow::Result<(Input, Vec<String>)> {
    let start = Instant::now();
    loop {
        let (lines, _, input) = read(c, b).await?;
        match &input {
            Input::Ready | Input::SignIn => return Ok((input, lines)),
            Input::Dialog { dismissable: true, title } if dismiss => {
                log("dismissing dialog", json!({ "block_id": b.block_id, "title": title }));
                Terminal::new(c.clone(), b.clone()).press("escape").await?;
            }
            Input::Dialog { .. } | Input::Draft => return Ok((input, lines)),
            Input::Busy | Input::Unknown => {}
        }
        if start.elapsed() >= timeout {
            return Ok((input, lines));
        }
        tokio::time::sleep(Duration::from_millis(400)).await;
    }
}

/// Pastes the text (bracketed, as a person pastes), sees it land in the input box, presses
/// Enter, and sees the agent take it: the box empty again, or the agent at work. `Some(started)`
/// once it took it, with whether it was seen working; `None` when it didn't. Not one write of
/// paste and Enter together (rex-rs's `submit`): the draft seen in the box is what says the text
/// arrived whole before Enter sends it, and what says it was taken when the agent reports nothing.
async fn type_prompt(c: &Client, b: &BlockRef, text: &str) -> anyhow::Result<Option<bool>> {
    // The status left from before, so a stale report isn't taken for this turn.
    let before = status_stamp(c, b).await;
    let term = Terminal::new(c.clone(), b.clone());
    term.paste(text).await?;
    let start = Instant::now();
    let mut drafted = false;
    while start.elapsed() < Duration::from_secs(3) {
        tokio::time::sleep(Duration::from_millis(150)).await;
        if read(c, b).await?.2 == Input::Draft {
            drafted = true;
            break;
        }
    }
    // Enter as the agent's keyboard mode encodes it, not a bare carriage return.
    term.press("enter").await?;
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(15) {
        tokio::time::sleep(Duration::from_millis(300)).await;
        let (_, state, input) = read(c, b).await?;
        if input == Input::Busy || state.as_deref() == Some("working") {
            return Ok(Some(true));
        }
        // A new report since it was typed (a fast turn can start and end between reads), or the
        // box that held it empty again.
        if status_stamp(c, b).await != before || (drafted && input == Input::Ready) {
            return Ok(Some(false));
        }
    }
    Ok(None)
}

/// The name of the terminal's foreground process, such as `bash` or `claude.exe`; empty when
/// nothing runs in it; `None` when that can't be told.
///
/// Under gVisor Rex can't find a terminal's foreground process, and names only the process the
/// terminal started. That's the agent, for a task's terminal deckhand made; for one Rex restored
/// it's a shell, with the agent its job, and then what's in front can't be told.
async fn foreground(c: &Client, b: &BlockRef) -> Option<String> {
    let out = c.call_block(b, api::terminal::Process {}).await.ok()?;
    let v = serde_json::to_value(out).ok()?;
    front(&v["foreground"]["name"], &v["child"]["name"])
}

/// [`foreground`]'s rule, from the two names Rex gives.
fn front(foreground: &Value, child: &Value) -> Option<String> {
    if let Some(name) = foreground.as_str() {
        return Some(name.to_string());
    }
    match child.as_str() {
        None => Some(String::new()),
        Some(name) if SHELLS.contains(&name.trim_start_matches('-')) => None,
        Some(name) => Some(name.to_string()),
    }
}

async fn status_stamp(c: &Client, b: &BlockRef) -> Option<(String, String)> {
    let out = c.call_block(b, api::terminal::ProgramStatus {}).await.ok()?;
    out.records.first().map(|r| (r.state.clone(), r.updated_at.clone()))
}

// ---- HTTP ----

struct ApiError(StatusCode, Value);

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(self.1)).into_response()
    }
}

impl From<anyhow::Error> for ApiError {
    fn from(e: anyhow::Error) -> Self {
        ApiError(StatusCode::BAD_GATEWAY, json!({ "error": format!("{e:#}") }))
    }
}

type ApiResult = Result<Json<Value>, ApiError>;

/// Kubernetes' liveness probe: deckhand itself, never Rex, so a Rex that's down or still starting
/// doesn't get deckhand restarted. A connection to Rex is only ever held a bounded time, so not
/// taking the lock within a few seconds means deckhand is stuck.
async fn livez(State(d): State<Shared>) -> Result<&'static str, StatusCode> {
    match tokio::time::timeout(Duration::from_secs(3), d.client.lock()).await {
        Ok(_) => Ok("ok"),
        Err(_) => Err(StatusCode::SERVICE_UNAVAILABLE),
    }
}

async fn healthz(State(d): State<Shared>) -> ApiResult {
    let r = bounded(async {
        let c = d.rex().await?;
        let status = c.call_raw("server.status", Value::Null).await?.payload;
        let version = c.call_raw("server.version", Value::Null).await?.payload;
        Ok((status, version))
    })
    .await;
    let (status, version) = d.check(r).await?;
    Ok(Json(json!({ "ok": true, "rex_version": version["rex_version"], "sessions": status["session_count"] })))
}

/// Shells: a terminal whose foreground is one of these is waiting for someone.
const SHELLS: &[&str] = &["bash", "sh", "dash", "zsh", "fish", "login"];

/// What the idle controller needs: is anything going on, when did something last happen, and
/// is an agent waiting on a person. Busy: an agent working, a program other than a shell or an
/// idle agent in the foreground (a build left running), a client other than deckhand (or one
/// the template ignores) connected for more than a few seconds (Rex.app, an attached CLI), or a
/// probe that says so, or doesn't answer. A one-off `rex` command doesn't count. Waiting: an
/// agent blocked on a person, unless its task was canceled.
async fn activity(State(d): State<Shared>, Query(q): Query<Vec<(String, String)>>) -> ApiResult {
    // Rex client names that aren't people, and `PORT/PATH`s of programs in the pod to ask too.
    let ignore: Vec<&str> = q.iter().filter(|(k, _)| k == "ignore_client").map(|(_, v)| v.as_str()).collect();
    let probes: Vec<&str> = q.iter().filter(|(k, _)| k == "probe").map(|(_, v)| v.as_str()).collect();
    if ignore.len() > 16 || probes.len() > 8 || ignore.iter().any(|c| c.is_empty() || c.len() > 128) {
        return Err(bad_request("at most 16 ignore_client of 1-128 characters, and 8 probe"));
    }
    let Some(probes): Option<Vec<probe::Probe>> = probes.iter().map(|p| probe::Probe::parse(p)).collect() else {
        return Err(bad_request("a probe is PORT/PATH, for a port in this pod"));
    };
    let handles: Vec<_> = probes.iter().cloned().map(|p| tokio::spawn(p.ask())).collect();
    let mut asked = Vec::with_capacity(handles.len());
    for h in handles {
        asked.push(h.await.unwrap_or_else(|e| Err(e.to_string())));
    }
    let r: anyhow::Result<Value> = bounded(async {
        let c = d.rex().await?;
        let now = jiff::Timestamp::now();
        let mut reasons: Vec<String> = Vec::new();
        let mut last = jiff::Timestamp::from_second(d.last_request.load(Ordering::Relaxed)).unwrap_or(jiff::Timestamp::UNIX_EPOCH);
        let mut terminals = Vec::new();

        let clients = c.call_raw("client.list", json!({})).await?.payload;
        let mut people = Vec::new();
        for cl in clients["clients"].as_array().into_iter().flatten() {
            let name = cl["info"]["name"].as_str().unwrap_or_default();
            if name == "deckhand" || ignore.contains(&name) || cl["connection_state"].as_str().is_some_and(|s| s != "connected") {
                continue;
            }
            let since = cl["connected_at"].as_str().and_then(|s| s.parse::<jiff::Timestamp>().ok());
            if since.is_some_and(|t| now.duration_since(t).as_secs() >= 5) {
                people.push(json!({ "name": cl["info"]["name"], "kind": cl["info"]["kind"], "principal": cl["principal"]["display"], "connected_at": cl["connected_at"] }));
            }
        }
        if !people.is_empty() {
            reasons.push(format!("{} client(s) connected", people.len()));
        }

        let canceled = d.tasks.canceled_blocks();
        let mut waiting = false;
        let sessions = c.call_raw("session.list", Value::Null).await?.payload;
        for s in sessions["sessions"].as_array().into_iter().flatten() {
            let sid = s["session_id"].as_str().unwrap_or_default().to_string();
            d.attach(&c, &sid).await?;
            let blocks = c.call_raw("session.list_blocks", json!({ "session_id": sid })).await?.payload;
            for blk in blocks["blocks"].as_array().into_iter().flatten() {
                if blk["creator_name"] != "com.superlogical.terminal" {
                    continue;
                }
                let b = BlockRef::new(&sid, blk["block_id"].as_str().unwrap_or_default());
                let fg = foreground(&c, &b).await;
                let status = c.call_block(&b, api::terminal::ProgramStatus {}).await.ok();
                let rec = status.as_ref().and_then(|s| s.records.first());
                if let Some(t) = rec.and_then(|r| r.updated_at.parse::<jiff::Timestamp>().ok()) {
                    last = last.max(t);
                }
                let state = rec.map(|r| r.state.as_str());
                let label = s["label"].as_str().unwrap_or(&sid).to_string();
                let shell = fg.as_deref().is_some_and(|f| SHELLS.contains(&f.trim_start_matches('-')));
                // What's in front can't be told (gVisor, a restored agent under its shell): its
                // status says, since only `done` and `error` outlive the program that reported them.
                let agent = fg.as_deref().is_none_or(|f| d.tasks.agents.iter().any(|a| tasks::is_agent(f, a)));
                let fg = fg.unwrap_or_default();
                if shell {
                    // At a prompt; a stale status from an agent that exited doesn't count.
                } else if agent {
                    if state == Some("working") {
                        reasons.push(format!("agent working in {label}"));
                    }
                    if state == Some("blocked") && !canceled.contains(&b.block_id) {
                        waiting = true;
                    }
                } else if !fg.is_empty() {
                    reasons.push(format!("{fg} running in {label}"));
                }
                terminals.push(json!({ "session": label, "block_id": b.block_id, "foreground": fg, "state": state }));
            }
        }
        for (p, a) in probes.iter().zip(&asked) {
            match a {
                Ok(a) => {
                    if a.busy {
                        reasons.push(format!("probe :{} busy: {}", p.port, a.reason.as_deref().unwrap_or("no reason given")));
                    }
                    if let Some(t) = a.last_activity {
                        last = last.max(t);
                    }
                }
                // A probe that doesn't answer counts as busy, as deckhand does to the controller.
                Err(e) => reasons.push(format!("probe :{} didn't answer: {e}", p.port)),
            }
        }
        let last = if last == jiff::Timestamp::UNIX_EPOCH { Value::Null } else { json!(last.to_string()) };
        Ok(json!({ "busy": !reasons.is_empty(), "waiting": waiting, "reasons": reasons, "last_activity": last, "clients": people, "terminals": terminals }))
    })
    .await;
    Ok(Json(d.check(r).await?))
}

fn bad_request(msg: &str) -> ApiError {
    ApiError(StatusCode::BAD_REQUEST, json!({ "error": msg }))
}

async fn repos_list(State(d): State<Shared>) -> ApiResult {
    Ok(Json(json!({ "repos": d.repos.list().await? })))
}

/// The body is a git bundle, streamed to disk before git looks at it.
async fn repo_put(State(d): State<Shared>, Path(name): Path<String>, body: Body) -> ApiResult {
    use tokio::io::AsyncWriteExt;
    if !repos::valid_name(&name) {
        return Err(bad_request("a repository name is 1-64 of A-Z a-z 0-9 . _ - and doesn't start with ."));
    }
    d.touch();
    let r = async {
        tokio::fs::create_dir_all(&d.repos.bundles).await?;
        let incoming = d.repos.bundles.join(format!(".{name}.incoming"));
        let mut f = tokio::fs::File::create(&incoming).await?;
        let mut body = body;
        let mut size = 0u64;
        while let Some(frame) = http_body_util::BodyExt::frame(&mut body).await {
            let Ok(chunk) = frame?.into_data() else { continue };
            size += chunk.len() as u64;
            anyhow::ensure!(size <= BUNDLE_LIMIT, "a bundle is at most {BUNDLE_LIMIT} bytes");
            f.write_all(&chunk).await?;
        }
        f.flush().await?;
        drop(f);
        let v = d.repos.receive(&name, &incoming).await;
        let _ = tokio::fs::remove_file(&incoming).await;
        let mut v = v?;
        v["bundle_bytes"] = json!(size);
        log("repository received", json!({ "repo": name, "bytes": size, "cloned": v["cloned"] }));
        Ok::<Value, anyhow::Error>(v)
    }
    .await;
    r.map(Json).map_err(|e| ApiError(StatusCode::UNPROCESSABLE_ENTITY, json!({ "error": format!("{e:#}") })))
}

#[derive(Deserialize)]
struct BundleQuery {
    branch: Option<String>,
}

/// The commits as a bundle, streamed from a file that's already unlinked: nothing is left
/// behind however the request ends.
async fn repo_bundle(State(d): State<Shared>, Path(name): Path<String>, Query(q): Query<BundleQuery>) -> Result<Response, ApiError> {
    if !repos::valid_name(&name) || q.branch.as_deref().is_some_and(|b| !repos::valid_ref(b)) {
        return Err(bad_request("bad repository name or branch"));
    }
    if !d.repos.dir(&name).join(".git").exists() {
        return Err(ApiError(StatusCode::NOT_FOUND, json!({ "error": format!("no repository {name}") })));
    }
    d.touch();
    let out = d.repos.bundles.join(format!(".{name}.outgoing.{}", uuidish()));
    let refs = d.repos.export(&name, q.branch.as_deref(), &out).await.map_err(|e| ApiError(StatusCode::NOT_FOUND, json!({ "error": format!("{e:#}") })))?;
    let Some(refs) = refs else {
        return Ok(StatusCode::NO_CONTENT.into_response());
    };
    let file = tokio::fs::File::open(&out).await.map_err(|e| ApiError(StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": e.to_string() })))?;
    let size = file.metadata().await.map_err(|e| ApiError(StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": e.to_string() })))?.len();
    let _ = tokio::fs::remove_file(&out).await;
    // Over the cap: refused before its first byte, not cut off part way.
    if size > BUNDLE_LIMIT {
        log("repository too big to send", json!({ "repo": name, "bytes": size }));
        return Err(ApiError(StatusCode::PAYLOAD_TOO_LARGE, json!({ "error": format!("its bundle is {size} bytes; a bundle is at most {BUNDLE_LIMIT}") })));
    }
    log("repository sent", json!({ "repo": name, "refs": refs, "bytes": size }));
    let body = Body::from_stream(tokio_util::io::ReaderStream::new(file));
    let headers = [
        (header::CONTENT_TYPE, "application/x-git-bundle".to_string()),
        (header::CONTENT_LENGTH, size.to_string()),
        (header::HeaderName::from_static("x-yard-refs"), refs.join(" ")),
    ];
    Ok((headers, body).into_response())
}

/// A name no two requests share.
fn uuidish() -> String {
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    format!("{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed))
}

async fn agents(State(d): State<Shared>) -> ApiResult {
    let r: anyhow::Result<Vec<Value>> = bounded(async {
        let c = d.rex().await?;
        let sessions = c.call_raw("session.list", Value::Null).await?.payload;
        let mut out = Vec::new();
        for s in sessions["sessions"].as_array().into_iter().flatten() {
            let sid = s["session_id"].as_str().unwrap_or_default().to_string();
            d.attach(&c, &sid).await?;
            let blocks = c.call_raw("session.list_blocks", json!({ "session_id": sid })).await?.payload;
            for blk in blocks["blocks"].as_array().into_iter().flatten() {
                if blk["creator_name"] != "com.superlogical.terminal" {
                    continue;
                }
                let b = BlockRef::new(&sid, blk["block_id"].as_str().unwrap_or_default());
                let status = c.call_block(&b, api::terminal::ProgramStatus {}).await?;
                let Some(rec) = status.records.first() else { continue };
                let (lines, _, input) = read(&c, &b).await?;
                out.push(json!({
                    "session_id": sid, "session": s["label"], "block_id": b.block_id,
                    "app": rec.effective_app, "state": rec.state, "updated_at": rec.updated_at,
                    "input": input, "last": lines.iter().rev().filter(|l| !l.trim().is_empty()).take(3).collect::<Vec<_>>(),
                }));
            }
        }
        Ok(out)
    })
    .await;
    Ok(Json(json!({ "agents": d.check(r).await? })))
}

#[derive(Deserialize)]
struct ScreenQuery {
    session_id: String,
    block_id: String,
    lines: Option<usize>,
}

async fn screen(State(d): State<Shared>, Query(q): Query<ScreenQuery>) -> ApiResult {
    let r = bounded(async {
        let c = d.rex().await?;
        d.attach(&c, &q.session_id).await?;
        Ok(Terminal::new(c, BlockRef::new(&q.session_id, &q.block_id)).tail(q.lines.unwrap_or(30)).await?)
    })
    .await;
    Ok(Json(json!({ "lines": d.check(r).await? })))
}

#[derive(Deserialize)]
struct PromptReq {
    session_id: String,
    block_id: String,
    text: String,
    /// How long to wait for the agent to take input (a turn ending, startup). Default: don't.
    wait_ms: Option<u64>,
    /// Close dialogs deckhand recognizes as safe to close. Default: true.
    dismiss: Option<bool>,
}

async fn prompt(State(d): State<Shared>, Json(p): Json<PromptReq>) -> ApiResult {
    d.touch();
    let r = async {
        let c = d.rex().await?;
        d.attach(&c, &p.session_id).await?;
        let b = BlockRef::new(&p.session_id, &p.block_id);
        let (input, lines) = wait_input(&c, &b, Duration::from_millis(p.wait_ms.unwrap_or(0)), p.dismiss.unwrap_or(true)).await?;
        if input != Input::Ready {
            log("refused to type", json!({ "block_id": p.block_id, "input": input }));
            return Ok(Err(refusal(input, &lines)));
        }
        let started = type_prompt(&c, &b, &p.text).await?;
        log("typed prompt", json!({ "block_id": p.block_id, "started": started }));
        Ok(Ok(json!({ "delivered": true, "started": started })))
    }
    .await;
    match d.check(r).await? {
        Ok(v) => Ok(Json(v)),
        Err(e) => Err(e),
    }
}

fn refusal(input: Input, lines: &[String]) -> ApiError {
    let screen: Vec<&String> = lines.iter().filter(|l| !l.trim().is_empty()).collect();
    let tail = screen[screen.len().saturating_sub(12)..].to_vec();
    ApiError(StatusCode::CONFLICT, json!({ "delivered": false, "reason": input, "screen": tail }))
}

fn now() -> String {
    let s = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    format!("{s}")
}

/// The header that names the sandbox a call is for, by its uid.
const SANDBOX_HEADER: &str = "x-yard-sandbox";

fn log(msg: &str, fields: Value) {
    let mut v = json!({ "time": now(), "msg": msg, "component": "deckhand" });
    if let (Some(o), Some(f)) = (v.as_object_mut(), fields.as_object()) {
        o.extend(f.clone());
    }
    eprintln!("{v}");
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let socket = std::env::var("REX_SOCKET").unwrap_or_else(|_| "unix:///run/rex/server.sock".into());
    let listen = std::env::var("DECKHAND_LISTEN").unwrap_or_else(|_| "0.0.0.0:7298".into());
    let home = std::env::var("HOME").unwrap_or_else(|_| "/home/agent".into());
    let task_agents: Vec<String> =
        std::env::var("DECKHAND_AGENTS").unwrap_or_else(|_| "claude".into()).split(',').map(|a| a.trim().to_string()).filter(|a| !a.is_empty()).collect();
    let d = Arc::new(Deckhand {
        socket,
        client: Mutex::new(None),
        attached: Mutex::new(HashSet::new()),
        tasks: tasks::Tasks::new(PathBuf::from(&home).join(".yard/tasks"), task_agents),
        repos: repos::Repos { work: PathBuf::from(&home).join("work"), bundles: PathBuf::from(&home).join(".yard/bundles") },
        last_request: AtomicI64::new(0),
    });
    let sandbox = std::env::var("YARD_SANDBOX_UID").ok().filter(|s| !s.is_empty());
    let calls = Router::new()
        .route("/v1/agents", get(agents))
        .route("/v1/screen", get(screen))
        .route("/v1/activity", get(activity))
        .route("/v1/prompt", post(prompt))
        .route("/v1/tasks", post(tasks::post))
        .route("/v1/tasks/{uid}", get(tasks::get).delete(tasks::delete))
        .route("/v1/repos", get(repos_list))
        .route("/v1/repos/{name}", put(repo_put))
        .route("/v1/repos/{name}/bundle", get(repo_bundle))
        .route_layer(axum::middleware::from_fn(move |req: Request, next: axum::middleware::Next| {
            let ok = sandbox.as_deref().is_none_or(|s| req.headers().get(SANDBOX_HEADER).is_some_and(|v| v.as_bytes() == s.as_bytes()));
            async move { if ok { next.run(req).await } else { (StatusCode::MISDIRECTED_REQUEST, Json(json!({ "error": "this call is for another sandbox" }))).into_response() } }
        }));
    let app = Router::new().route("/livez", get(livez)).route("/healthz", get(healthz)).merge(calls).with_state(d.clone());
    tokio::spawn(tasks::watch(d.clone()));
    tokio::spawn(tasks::sweep(d));
    let listener = tokio::net::TcpListener::bind(&listen).await?;
    log("listening", json!({ "addr": listen }));
    axum::serve(listener, app)
        .with_graceful_shutdown(async {
            let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).expect("SIGTERM handler");
            tokio::select! { _ = term.recv() => {}, _ = tokio::signal::ctrl_c() => {} }
        })
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_runs_in_front_when_rex_cant_see_the_foreground() {
        let s = |v: &str| Value::String(v.into());
        // runc: Rex names the foreground.
        assert_eq!(front(&s("claude"), &s("bash")).as_deref(), Some("claude"));
        // gVisor: only the process the terminal started. The agent, in a task's terminal...
        assert_eq!(front(&Value::Null, &s("scripted")).as_deref(), Some("scripted"));
        // ...a shell in one Rex restored, the agent its job: can't be told.
        assert_eq!(front(&Value::Null, &s("bash")), None);
        assert_eq!(front(&Value::Null, &s("-bash")), None);
        // Nothing runs.
        assert_eq!(front(&Value::Null, &Value::Null).as_deref(), Some(""));
    }

    fn lines(s: &str) -> Vec<String> {
        s.lines().map(str::to_string).collect()
    }

    #[test]
    fn ready_prompt() {
        let s = "● noted\n\n────────────────\n❯\n────────────────\n  ⏵⏵ auto mode on (shift+tab to cycle)";
        assert_eq!(classify(&lines(s), Some("done")), Input::Ready);
    }

    #[test]
    fn placeholder_is_ready_draft_is_not() {
        let fresh = " ▝▝   ▝▝   ~/work/demo\n────────────────\n❯ Try \"how do I log an error?\"\n────────────────\n  ⏵⏵ auto mode on";
        assert_eq!(classify(&lines(fresh), None), Input::Ready);
        let draft = "────────────────\n❯ half a thought\n────────────────\n  ⏵⏵ auto mode on";
        assert_eq!(classify(&lines(draft), Some("idle")), Input::Draft);
    }

    #[test]
    fn upsell_dialog_is_dismissable() {
        let s = "  · Flicker-free output: no more flashing\n\n  ❯ 1. Yes, try it\n    2. Not now\n\n  enter to confirm · esc to cancel";
        assert!(matches!(classify(&lines(s), None), Input::Dialog { dismissable: true, .. }));
    }

    #[test]
    fn trust_dialog_is_not() {
        let s = " Accessing workspace:\n\n /home/agent/work\n\n ❯ No, exit\n   Yes, I trust this folder\n\n enter to confirm · esc to cancel";
        assert_eq!(classify(&lines(s), None), Input::Dialog { title: "Accessing workspace:".into(), dismissable: false });
    }

    #[test]
    fn sign_in_and_busy() {
        assert_eq!(classify(&lines(" Select login method:\n ❯ 1. Claude account"), None), Input::SignIn);
        assert_eq!(classify(&lines("✻ Working… (esc to interrupt)"), Some("working")), Input::Busy);
    }
}
