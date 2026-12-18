//! deckhand: the supervisor beside Rex in a Yard sandbox (POC).
//!
//! It reaches Rex over the pod's Unix socket, as the same user, so Rex's peer-credential check
//! admits it. It serves a small HTTP API on :7298 that only the gateway can reach.
//!
//! Its one rule: never type into an agent without first reading the agent's screen and program
//! status. A resumed Claude Code can open with a one-time dialog, and text typed into a dialog
//! is lost or, worse, answers it.
//!
//!   GET  /livez                         deckhand itself answers (Kubernetes' liveness probe; never asks Rex)
//!   GET  /healthz                       Rex answers on its socket
//!   GET  /v1/agents                     every terminal with a program status, and whether it takes input
//!   GET  /v1/screen?session_id&block_id the last lines of a terminal
//!   GET  /v1/activity                   whether anything is going on, for the idle controller
//!   POST /v1/prompt  {session_id, block_id, text, wait_ms?, dismiss?}
//!   POST /v1/tasks   {id, prompt, cwd?, agent?, repo?, base?}   start an agent and give it a
//!                    prompt, once per id; with `repo`, in its own worktree on branch yard/<id>
//!   GET  /v1/repos                      repositories that came in as bundles, their branches
//!   PUT  /v1/repos/{name}               body: a git bundle; clones ~/work/<name> or fetches into it
//!   GET  /v1/repos/{name}/bundle?branch the sandbox's commits as a bundle (409 when there are none)

mod repos;

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use rex::api::terminal::ShellOptions;
use rex::layout::Layout;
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
    tasks: PathBuf,
    repos: repos::Repos,
    /// When a caller last asked deckhand to do something (unix seconds): activity, for idling.
    last_request: AtomicI64,
}

type Shared = Arc<Deckhand>;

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
        let c = bounded(async { Ok(Client::builder().name("deckhand").endpoint(Endpoint::parse(&self.socket)?).connect().await?) }).await?;
        self.attached.lock().await.clear();
        *slot = Some(c.clone());
        log("rex connected", json!({ "socket": self.socket }));
        Ok(c)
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
                Terminal::new(c.clone(), b.clone()).write("\u{1b}").await?;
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

/// Pastes the text (bracketed, as a person pastes) and presses Enter, then waits for the turn to
/// start. Returns whether it saw the agent start working.
async fn type_prompt(c: &Client, b: &BlockRef, text: &str) -> anyhow::Result<bool> {
    // The status left from the last turn, so a stale "done" isn't taken for this one.
    let before = status_stamp(c, b).await;
    let paste = api::block::event::Event { r#type: "paste".into(), payload: json!({ "text": text }) };
    c.call(api::block::Event { session_id: b.session_id.clone(), block_id: b.block_id.clone(), event: paste }).await?;
    tokio::time::sleep(Duration::from_millis(250)).await;
    Terminal::new(c.clone(), b.clone()).write("\r").await?;
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(15) {
        tokio::time::sleep(Duration::from_millis(300)).await;
        let (_, state, input) = read(c, b).await?;
        // Working now, or a new report since we typed (a fast turn can start and end between reads).
        if input == Input::Busy || state.as_deref() == Some("working") || status_stamp(c, b).await != before {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The name of the terminal's foreground process, such as `bash` or `claude.exe`.
async fn foreground(c: &Client, b: &BlockRef) -> Option<String> {
    let out = c.call_block(b, api::terminal::Process {}).await.ok()?;
    serde_json::to_value(out).ok()?["foreground"]["name"].as_str().map(str::to_string)
}

fn is_agent_process(name: &str) -> bool {
    name.starts_with("claude") || name == "node"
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

/// What the idle controller needs: is anything going on, and when did something last happen.
/// Busy: an agent working, a program other than a shell or an idle agent in the foreground (a
/// build left running), or a client other than deckhand connected for more than a few seconds
/// (Rex.app, an attached CLI). A one-off `rex` command doesn't count.
async fn activity(State(d): State<Shared>) -> ApiResult {
    let r: anyhow::Result<Value> = bounded(async {
        let c = d.rex().await?;
        let now = jiff::Timestamp::now();
        let mut reasons: Vec<String> = Vec::new();
        let mut last = jiff::Timestamp::from_second(d.last_request.load(Ordering::Relaxed)).unwrap_or(jiff::Timestamp::UNIX_EPOCH);
        let mut terminals = Vec::new();

        let clients = c.call_raw("client.list", json!({})).await?.payload;
        let mut people = Vec::new();
        for cl in clients["clients"].as_array().into_iter().flatten() {
            if cl["info"]["name"] == "deckhand" || cl["connection_state"].as_str().is_some_and(|s| s != "connected") {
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
                let fg = foreground(&c, &b).await.unwrap_or_default();
                let status = c.call_block(&b, api::terminal::ProgramStatus {}).await.ok();
                let rec = status.as_ref().and_then(|s| s.records.first());
                if let Some(t) = rec.and_then(|r| r.updated_at.parse::<jiff::Timestamp>().ok()) {
                    last = last.max(t);
                }
                let state = rec.map(|r| r.state.as_str());
                let label = s["label"].as_str().unwrap_or(&sid).to_string();
                if SHELLS.contains(&fg.trim_start_matches('-')) {
                    // At a prompt; a stale status from an agent that exited doesn't count.
                } else if is_agent_process(&fg) {
                    if state == Some("working") {
                        reasons.push(format!("agent working in {label}"));
                    }
                } else if !fg.is_empty() {
                    reasons.push(format!("{fg} running in {label}"));
                }
                terminals.push(json!({ "session": label, "block_id": b.block_id, "foreground": fg, "state": state }));
            }
        }
        let last = if last == jiff::Timestamp::UNIX_EPOCH { Value::Null } else { json!(last.to_string()) };
        Ok(json!({ "busy": !reasons.is_empty(), "reasons": reasons, "last_activity": last, "clients": people, "terminals": terminals }))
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
            anyhow::ensure!(size <= 4 << 30, "bundle over 4 GiB");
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

async fn repo_bundle(State(d): State<Shared>, Path(name): Path<String>, Query(q): Query<BundleQuery>) -> Result<Response, ApiError> {
    if !repos::valid_name(&name) || !d.repos.dir(&name).join(".git").exists() {
        return Err(ApiError(StatusCode::NOT_FOUND, json!({ "error": format!("no repository {name}") })));
    }
    let out = d.repos.bundles.join(format!(".{name}.outgoing.{}", std::process::id()));
    let refs = d.repos.export(&name, q.branch.as_deref(), &out).await.map_err(|e| ApiError(StatusCode::NOT_FOUND, json!({ "error": format!("{e:#}") })))?;
    let Some(refs) = refs else {
        return Err(ApiError(StatusCode::CONFLICT, json!({ "error": "no commits here beyond what came in", "repo": name })));
    };
    let bytes = tokio::fs::read(&out).await.map_err(|e| ApiError(StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": e.to_string() })))?;
    let _ = tokio::fs::remove_file(&out).await;
    log("repository sent", json!({ "repo": name, "refs": refs, "bytes": bytes.len() }));
    Ok(([(header::CONTENT_TYPE, "application/x-git-bundle".to_string()), (header::HeaderName::from_static("x-yard-refs"), refs.join(" "))], bytes).into_response())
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

#[derive(Deserialize)]
struct TaskReq {
    id: String,
    prompt: String,
    cwd: Option<String>,
    agent: Option<String>,
    /// A repository that came in as a bundle: the task gets its own worktree on yard/<id>.
    repo: Option<String>,
    /// The origin branch to start from (default: origin's HEAD).
    base: Option<String>,
}

async fn task(State(d): State<Shared>, Json(t): Json<TaskReq>) -> ApiResult {
    if t.id.is_empty() || t.id.len() > 64 || !t.id.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-') {
        return Err(ApiError(StatusCode::BAD_REQUEST, json!({ "error": "id is 1-64 of a-z, 0-9 and -" })));
    }
    let agent = t.agent.clone().unwrap_or_else(|| "claude".into());
    if agent != "claude" {
        return Err(ApiError(StatusCode::BAD_REQUEST, json!({ "error": "only agent=claude in the POC" })));
    }
    // The task's record lives on the volume. Rex's idempotency key doesn't survive a server
    // restart (seen in the POC), so the record, not the key, is what makes a retry safe.
    let record = d.tasks.join(format!("{}.json", t.id));
    let prev: Option<Value> = std::fs::read_to_string(&record).ok().and_then(|s| serde_json::from_str(&s).ok());
    if let Some(v) = &prev
        && v["delivered"] == json!(true)
    {
        // Already delivered: a retry must not type the prompt twice.
        let mut v = v.clone();
        v["existing"] = json!(true);
        return Ok(Json(v));
    }
    d.touch();
    let home = std::env::var("HOME").unwrap_or_else(|_| "/home/agent".into());
    // With a repository, the task works in its own worktree and branch, so tasks on one
    // repository don't trip over each other and their commits leave as one bundle each.
    let (cwd, branch) = match &t.repo {
        Some(repo) => {
            if t.cwd.is_some() {
                return Err(bad_request("give repo or cwd, not both"));
            }
            if !repos::valid_name(repo) {
                return Err(bad_request("bad repository name"));
            }
            let (wt, branch) = d.repos.worktree(repo, &t.id, t.base.as_deref()).await.map_err(|e| ApiError(StatusCode::CONFLICT, json!({ "error": format!("{e:#}") })))?;
            (wt.to_string_lossy().into_owned(), Some(branch))
        }
        None => (t.cwd.clone().unwrap_or_else(|| format!("{home}/work")), None),
    };
    if !cwd.starts_with(&format!("{home}/")) {
        return Err(ApiError(StatusCode::BAD_REQUEST, json!({ "error": "cwd must be under the sandbox's home" })));
    }
    std::fs::create_dir_all(&cwd).map_err(|e| ApiError(StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": e.to_string() })))?;

    let r = async {
        let c = d.rex().await?;
        // Reuse the session an earlier attempt made, if it's still there and still running the
        // agent. An agent that never got going (no sign-in, say) reports no resume command, so
        // after a restart Rex brings its pane back as a shell; the prompt was never delivered,
        // so that session is replaced rather than typed into.
        let mut found = None;
        if let Some(v) = &prev
            && let (Some(s), Some(b)) = (v["session_id"].as_str(), v["block_id"].as_str())
            && d.attach(&c, s).await.is_ok()
        {
            let fg = foreground(&c, &BlockRef::new(s, b)).await;
            if fg.as_deref().is_some_and(is_agent_process) {
                found = Some((s.to_string(), b.to_string()));
            } else {
                log("replacing a task session whose agent isn't running", json!({ "id": t.id, "foreground": fg }));
                let _ = c.call_raw("session.destroy", json!({ "session_id": s })).await;
            }
        }
        let (session_id, block_id) = match found {
            Some(ids) => ids,
            None => {
                let layout = Layout::terminal(ShellOptions::command([agent.as_str()]).cwd(&cwd)).label(agent.as_str());
                let created = c
                    .call(api::session::Create {
                        label: Some(format!("task {}", t.id)),
                        initial_windows: vec![api::session::create::InitialWindow { window_label: Some(agent.clone()), layout }],
                        idempotency_key: Some(format!("yard-task-{}", t.id)),
                    })
                    .await?;
                let block_id = created.initial_windows.first().and_then(|w| w.block_ids.first()).cloned().unwrap_or_default();
                let v = json!({ "id": t.id, "session_id": created.session_id, "block_id": block_id, "cwd": cwd, "repo": t.repo, "branch": branch, "delivered": false, "created_at": now() });
                std::fs::create_dir_all(&d.tasks)?;
                std::fs::write(&record, serde_json::to_vec_pretty(&v)?)?;
                d.attach(&c, &created.session_id).await?;
                (created.session_id, block_id)
            }
        };
        let b = BlockRef::new(&session_id, &block_id);
        let (input, lines) = wait_input(&c, &b, Duration::from_secs(90), true).await?;
        if input != Input::Ready {
            log("task waiting on the agent", json!({ "id": t.id, "input": input }));
            let mut refused = refusal(input, &lines);
            refused.1["session_id"] = json!(session_id);
            refused.1["block_id"] = json!(block_id);
            return Ok(Err(refused));
        }
        let started = type_prompt(&c, &b, &t.prompt).await?;
        let v = json!({ "id": t.id, "session_id": session_id, "block_id": block_id, "cwd": cwd, "repo": t.repo, "branch": branch, "delivered": true, "started": started, "delivered_at": now() });
        std::fs::write(&record, serde_json::to_vec_pretty(&v)?)?;
        log("task delivered", v.clone());
        Ok(Ok(v))
    }
    .await;
    match d.check(r).await? {
        Ok(v) => Ok(Json(v)),
        Err(e) => Err(e),
    }
}

fn now() -> String {
    let s = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    format!("{s}")
}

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
    let d = Arc::new(Deckhand {
        socket,
        client: Mutex::new(None),
        attached: Mutex::new(HashSet::new()),
        tasks: PathBuf::from(&home).join(".yard/tasks"),
        repos: repos::Repos { work: PathBuf::from(&home).join("work"), bundles: PathBuf::from(&home).join(".yard/bundles") },
        last_request: AtomicI64::new(0),
    });
    let app = Router::new()
        .route("/livez", get(livez))
        .route("/healthz", get(healthz))
        .route("/v1/agents", get(agents))
        .route("/v1/screen", get(screen))
        .route("/v1/activity", get(activity))
        .route("/v1/prompt", post(prompt))
        .route("/v1/tasks", post(task))
        .route("/v1/repos", get(repos_list))
        .route("/v1/repos/{name}", put(repo_put))
        .route("/v1/repos/{name}/bundle", get(repo_bundle))
        .with_state(d);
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
