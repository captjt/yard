//! Tasks: one prompt, typed once, into one agent, and what became of it.
//!
//! **The journal** (`~/.yard/tasks/<uid>.json`, on the volume) is what makes delivery happen at
//! most once. It's written before anything is typed (`typing`, with Rex's `instance_id`), and
//! again once the agent took the prompt (`delivered`). A delivery that finds `typing` was cut off
//! part way (deckhand or the pod went): it's `interrupted`, never typed again.
//!
//! **The latch** is what makes `done` true: the agent was seen working, then back at an empty
//! prompt (or it said `done`), within one boot of Rex. It lives in deckhand's memory, keyed by the
//! task's uid and Rex's `instance_id`; the controller says what it already saw (`seen=working`),
//! so a deckhand that restarts loses nothing. A task delivered under another boot of Rex was
//! interrupted, unless its agent came back to the same question (the settle, at a new pod's
//! start).
//!
//! What deckhand says is input to the controller, not truth: the agent runs as the same user, and
//! can write this journal. The controller asks about one task at a time, by uid, and takes only
//! what moves that task.

use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use axum::{
    Json,
    extract::{Path as UrlPath, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use rex::{BlockRef, Client, Terminal, api, api::terminal::ShellOptions, layout::Layout};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{Input, Shared, foreground, log, read, repos, type_prompt, wait_input};

/// The most a prompt may be: the API's own limit is lower.
const PROMPT_LIMIT: usize = 256 * 1024;

/// How long a delivery waits for the agent to take input (it may be starting, or in a dialog
/// deckhand closes itself).
const INPUT_WAIT: Duration = Duration::from_secs(90);
/// At a new pod's start, how long a waiting task's terminal may be missing, or show a shell, before
/// that's taken as what came back.
const GRACE: Duration = Duration::from_secs(5);
/// How long a cancel waits for an agent from an earlier pod to come back, to interrupt it: as long
/// as a new pod's `ready` waits for one (the controller's SETTLE).
const RESTORE_WAIT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Journaled {
    /// Its session was made; nothing typed.
    Created,
    /// About to type, or typing: never typed again.
    Typing,
    Delivered,
    Interrupted,
    Canceled,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Journal {
    pub uid: String,
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub agent: String,
    pub state: Journaled,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub block_id: Option<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    /// Rex's `instance_id` when the prompt was typed (or when a waiting agent was carried to a
    /// new boot of Rex).
    #[serde(default)]
    pub rex: Option<String>,
    #[serde(default)]
    pub typed_at: Option<jiff::Timestamp>,
    #[serde(default)]
    pub message: Option<String>,
}

/// What deckhand says a task is doing (the controller's `deckhand::State`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Said {
    Undelivered,
    Delivering,
    Delivered,
    Working,
    Waiting,
    Done,
    Failed,
    Interrupted,
    Canceled,
    NotReady,
    UnknownRef,
}

impl Said {
    fn parse(s: &str) -> Option<Said> {
        serde_json::from_value(json!(s)).ok()
    }

    fn is_final(self) -> bool {
        matches!(self, Said::Done | Said::Failed | Said::Interrupted | Said::Canceled | Said::UnknownRef)
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Answer {
    pub uid: String,
    pub state: Said,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pane: Option<String>,
}

/// What deckhand has seen of a delivered task in this boot of Rex.
#[derive(Debug, Clone)]
struct Latch {
    rex: String,
    seen_working: bool,
    outcome: Option<(Said, Option<String>)>,
}

pub struct Tasks {
    pub dir: PathBuf,
    /// The agents a task may name, as the controller says (the template's).
    pub agents: Vec<String>,
    /// One journal write at a time per task.
    locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// The tasks being delivered now.
    delivering: Mutex<HashSet<String>>,
    latches: Mutex<HashMap<String, Latch>>,
}

impl Tasks {
    pub fn new(dir: PathBuf, agents: Vec<String>) -> Self {
        Tasks { dir, agents, locks: Mutex::default(), delivering: Mutex::default(), latches: Mutex::default() }
    }

    fn path(&self, uid: &str) -> PathBuf {
        self.dir.join(format!("{uid}.json"))
    }

    pub fn journal(&self, uid: &str) -> Option<Journal> {
        let j: Journal = serde_json::from_slice(&std::fs::read(self.path(uid)).ok()?).ok()?;
        (j.uid == uid).then_some(j)
    }

    /// Written whole, synced, then renamed into place: a crash leaves the old one or the new.
    fn write(&self, j: &Journal) -> anyhow::Result<()> {
        use std::io::Write as _;
        std::fs::create_dir_all(&self.dir)?;
        let tmp = self.dir.join(format!(".{}.json.tmp", j.uid));
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(&serde_json::to_vec_pretty(j)?)?;
        f.sync_all()?;
        std::fs::rename(&tmp, self.path(&j.uid))?;
        std::fs::File::open(&self.dir)?.sync_all()?;
        Ok(())
    }

    fn lock(&self, uid: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.locks.lock().expect("locks").entry(uid.to_string()).or_default().clone()
    }

    fn is_delivering(&self, uid: &str) -> bool {
        self.delivering.lock().expect("delivering").contains(uid)
    }

    /// The blocks of tasks that were canceled: an agent there waiting doesn't stretch idle.
    pub fn canceled_blocks(&self) -> HashSet<String> {
        let Ok(rd) = std::fs::read_dir(&self.dir) else { return HashSet::new() };
        rd.filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".json") && !e.file_name().to_string_lossy().starts_with('.'))
            .filter_map(|e| serde_json::from_slice::<Journal>(&std::fs::read(e.path()).ok()?).ok())
            .filter(|j| j.state == Journaled::Canceled)
            .filter_map(|j| j.block_id)
            .collect()
    }
}

/// Removes the task from the deliveries under way when the delivery ends, however it ends.
struct Delivering<'a>(&'a Tasks, String);

impl Drop for Delivering<'_> {
    fn drop(&mut self) {
        self.0.delivering.lock().expect("delivering").remove(&self.1);
    }
}

/// A uid as the controller makes them: a UUID's characters, and nothing that names a path.
pub fn valid_uid(s: &str) -> bool {
    (8..=64).contains(&s.len()) && s.chars().all(|c| c.is_ascii_hexdigit() || c == '-')
}

/// A task ID as the API takes it.
fn valid_id(s: &str) -> bool {
    (1..=63).contains(&s.len())
        && s.starts_with(|c: char| c.is_ascii_lowercase())
        && !s.ends_with('-')
        && s.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

fn answer(uid: &str, state: Said, message: Option<String>, j: Option<&Journal>) -> Answer {
    Answer { uid: uid.into(), state, message, session: j.and_then(|j| j.session_id.clone()), pane: j.and_then(|j| j.block_id.clone()) }
}

fn refuse(status: StatusCode, msg: &str) -> Response {
    (status, Json(json!({ "error": msg }))).into_response()
}

/// Rex's boot, and when it began.
async fn boot(c: &Client) -> anyhow::Result<(String, jiff::Timestamp)> {
    let s = c.call_raw("server.status", Value::Null).await?.payload;
    let id = s["instance_id"].as_str().filter(|s| !s.is_empty()).ok_or_else(|| anyhow::anyhow!("Rex gave no instance_id"))?.to_string();
    let started = s["started_at"].as_str().and_then(|t| t.parse().ok()).unwrap_or(jiff::Timestamp::UNIX_EPOCH);
    Ok((id, started))
}

/// Whether a foreground process is the agent's.
pub(crate) fn is_agent(fg: &str, agent: &str) -> bool {
    !agent.is_empty() && (fg == agent || fg.starts_with(agent) || (agent == "claude" && fg == "node"))
}

/// One look at a task's terminal.
struct Look {
    /// The block is still there.
    there: bool,
    state: Option<String>,
    updated: Option<jiff::Timestamp>,
    /// What runs in front, as [`foreground`] tells it: `None` when that can't be told.
    foreground: Option<String>,
    input: Input,
}

async fn look(d: &Shared, c: &Client, j: &Journal) -> anyhow::Result<Look> {
    let (Some(sid), Some(bid)) = (j.session_id.as_deref(), j.block_id.as_deref()) else {
        return Ok(Look { there: false, state: None, updated: None, foreground: Some(String::new()), input: Input::Unknown });
    };
    let gone = || Look { there: false, state: None, updated: None, foreground: Some(String::new()), input: Input::Unknown };
    // A session Rex doesn't have can't be attached; one it has lists its blocks once attached.
    if let Err(e) = d.attach(c, sid).await {
        log("task terminal not there", json!({ "uid": j.uid, "session_id": sid, "error": format!("{e:#}") }));
        return Ok(gone());
    }
    let blocks = c.call_raw("session.list_blocks", json!({ "session_id": sid })).await?;
    if !blocks.payload["blocks"].as_array().into_iter().flatten().any(|blk| blk["block_id"] == bid) {
        log("task terminal not there", json!({ "uid": j.uid, "session_id": sid, "block_id": bid }));
        return Ok(gone());
    }
    let b = BlockRef::new(sid, bid);
    let (lines, state, input) = read(c, &b).await?;
    let _ = lines;
    let status = c.call_block(&b, api::terminal::ProgramStatus {}).await.ok();
    let updated = status.as_ref().and_then(|s| s.records.first()).and_then(|r| r.updated_at.parse().ok());
    let foreground = foreground(c, &b).await;
    Ok(Look { there: true, state, updated, foreground, input })
}

impl Tasks {
    /// What became of a delivered task, from its terminal, as of now. `furthest` is what the
    /// controller already saw in this boot of Rex.
    async fn observe(&self, d: &Shared, j: &Journal, furthest: Option<Said>) -> anyhow::Result<(Said, Option<String>)> {
        let c = d.rex().await?;
        let (rex, _) = boot(&c).await?;
        if j.rex.as_deref() != Some(&rex) {
            return Ok((Said::Interrupted, Some("its pod's Rex started again since the prompt was typed".into())));
        }
        {
            let mut latches = self.latches.lock().expect("latches");
            let l = latches.entry(j.uid.clone()).or_insert_with(|| Latch { rex: rex.clone(), seen_working: false, outcome: None });
            if l.rex != rex {
                *l = Latch { rex: rex.clone(), seen_working: false, outcome: None };
            }
            if furthest == Some(Said::Working) {
                l.seen_working = true;
            }
            if let Some(o) = &l.outcome {
                return Ok(o.clone());
            }
        }
        let seen = look(d, &c, j).await?;
        let typed = j.typed_at.unwrap_or(jiff::Timestamp::UNIX_EPOCH);
        let fresh = seen.updated.is_some_and(|u| u >= typed);
        // Something other than the agent in front; when that can't be told, the status and the
        // screen say what became of it.
        let alive = seen.foreground.as_deref().is_none_or(|f| is_agent(f, &j.agent));
        let seen_working = self.latches.lock().expect("latches").get(&j.uid).is_some_and(|l| l.seen_working);
        let (said, message) = if !seen.there {
            (Said::Interrupted, Some("its agent's terminal is gone".into()))
        } else {
            match seen.state.as_deref() {
                Some("error") if fresh => (Said::Failed, Some("the agent stopped with an error".into())),
                Some("blocked") => (Said::Waiting, None),
                Some("working") => (Said::Working, None),
                Some("done") if fresh => (Said::Done, None),
                // The status doesn't say: the screen does.
                _ if seen.input == Input::Busy => (Said::Working, None),
                _ if !alive => {
                    (Said::Interrupted, Some(format!("its agent isn't running (the terminal runs {})", seen.foreground.as_deref().filter(|f| !f.is_empty()).unwrap_or("nothing"))))
                }
                _ if seen_working && matches!(seen.input, Input::Ready) => (Said::Done, None),
                _ if seen_working && seen.state.as_deref() == Some("idle") => (Said::Done, None),
                _ if matches!(seen.input, Input::Dialog { .. }) => (Said::Waiting, None),
                _ => (Said::Delivered, None),
            }
        };
        let mut latches = self.latches.lock().expect("latches");
        if let Some(l) = latches.get_mut(&j.uid) {
            if said == Said::Working {
                l.seen_working = true;
            }
            if said.is_final() {
                l.outcome = Some((said, message.clone()));
            }
        }
        Ok((said, message))
    }

    /// The task now, from its journal and, once delivered, its terminal.
    pub async fn state(&self, d: &Shared, uid: &str, furthest: Option<Said>) -> anyhow::Result<Answer> {
        let Some(j) = self.journal(uid) else {
            let s = if self.is_delivering(uid) { Said::Delivering } else { Said::Undelivered };
            return Ok(answer(uid, s, None, None));
        };
        let (said, message) = match j.state {
            Journaled::Created if self.is_delivering(uid) => (Said::Delivering, None),
            Journaled::Created => (Said::Undelivered, None),
            Journaled::Typing if self.is_delivering(uid) => (Said::Delivering, None),
            Journaled::Typing => {
                let lock = self.lock(uid);
                let _held = lock.lock().await;
                match self.journal(uid) {
                    Some(mut j) if j.state == Journaled::Typing => {
                        j.state = Journaled::Interrupted;
                        j.message = Some("typing the prompt was cut short; it isn't typed again".into());
                        self.write(&j)?;
                        log("task interrupted", json!({ "uid": uid, "why": "typing was cut short" }));
                        (Said::Interrupted, j.message.clone())
                    }
                    _ => return Box::pin(self.state(d, uid, furthest)).await,
                }
            }
            Journaled::Interrupted => (Said::Interrupted, j.message.clone()),
            Journaled::Canceled => (Said::Canceled, None),
            Journaled::Delivered => self.observe(d, &j, furthest).await?,
        };
        Ok(answer(uid, said, message, Some(&j)))
    }

    /// Delivers once: the journal says whether it was typed.
    async fn deliver(&self, d: &Shared, t: &TaskReq) -> Result<Answer, Response> {
        let fail = |e: anyhow::Error| refuse(StatusCode::BAD_GATEWAY, &format!("{e:#}"));
        if !self.delivering.lock().expect("delivering").insert(t.uid.clone()) {
            return Ok(answer(&t.uid, Said::Delivering, None, None));
        }
        let _delivering = Delivering(self, t.uid.clone());
        let prev = self.journal(&t.uid);
        match prev.as_ref().map(|j| j.state) {
            None | Some(Journaled::Created) => {}
            // Typed before, or cut off while typing: never again.
            Some(_) => {
                drop(_delivering);
                return self.state(d, &t.uid, None).await.map_err(fail);
            }
        }
        d.touch();
        let home = std::env::var("HOME").unwrap_or_else(|_| "/home/agent".into());
        let cwd = match &t.repo {
            Some(repo) => match d.repos.worktree(repo, &t.id, &t.uid, t.git_ref.as_deref()).await {
                Ok(wt) => wt.to_string_lossy().into_owned(),
                Err(repos::WorktreeError::UnknownRef(why)) => return Ok(answer(&t.uid, Said::UnknownRef, Some(why), None)),
                // Not ready, with why: the controller shows it on the task and asks again.
                Err(repos::WorktreeError::Other(e)) => return Ok(answer(&t.uid, Said::NotReady, Some(format!("its worktree couldn't be made: {e:#}")), None)),
            },
            None => format!("{home}/work"),
        };
        std::fs::create_dir_all(&cwd).map_err(|e| fail(e.into()))?;
        let c = d.rex().await.map_err(fail)?;
        // Reuse the session an earlier try made, if its agent is still running there; else make
        // one. An agent that never got going reports no resume command, so after a restart Rex
        // brings its pane back as a shell, which isn't typed into.
        let mut j = match prev {
            Some(j) if self.session_running(d, &c, &j).await => j,
            prev => {
                // Rex answers a key it has seen with the session it made then: a session made in
                // place of one gone needs its own.
                let mut key = format!("yard-task-{}", t.uid);
                if let Some(s) = prev.as_ref().and_then(|j| j.session_id.clone()) {
                    let _ = c.call_raw("session.destroy", json!({ "session_id": s })).await;
                    key = format!("{key}-after-{s}");
                }
                let options = ShellOptions::command([t.agent.as_str()]).cwd(&cwd).env("YARD_TASK", &t.id).env("YARD_TASK_UID", &t.uid);
                let layout = Layout::terminal(options).label(t.agent.as_str());
                let created = c
                    .call(api::session::Create {
                        label: Some(format!("task {}", t.id)),
                        initial_windows: vec![api::session::create::InitialWindow { window_label: Some(t.agent.clone()), layout }],
                        idempotency_key: Some(key),
                    })
                    .await
                    .map_err(|e| fail(e.into()))?;
                let block_id = created.initial_windows.first().and_then(|w| w.block_ids.first()).cloned();
                let j = Journal {
                    uid: t.uid.clone(),
                    id: t.id.clone(),
                    agent: t.agent.clone(),
                    state: Journaled::Created,
                    session_id: Some(created.session_id.clone()),
                    block_id,
                    cwd: Some(cwd.clone()),
                    rex: None,
                    typed_at: None,
                    message: None,
                };
                // Canceled meanwhile: the cancel's journal stands.
                let lock = self.lock(&t.uid);
                let _held = lock.lock().await;
                if self.journal(&t.uid).is_some_and(|j| j.state != Journaled::Created) {
                    let _ = c.call_raw("session.destroy", json!({ "session_id": created.session_id })).await;
                    drop(_held);
                    drop(_delivering);
                    return self.state(d, &t.uid, None).await.map_err(fail);
                }
                self.write(&j).map_err(fail)?;
                j
            }
        };
        let (sid, bid) = (j.session_id.clone().unwrap_or_default(), j.block_id.clone().unwrap_or_default());
        d.attach(&c, &sid).await.map_err(fail)?;
        let b = BlockRef::new(&sid, &bid);
        let (input, lines) = wait_input(&c, &b, INPUT_WAIT, true).await.map_err(fail)?;
        if input != Input::Ready {
            let shown: Vec<&String> = lines.iter().filter(|l| !l.trim().is_empty()).collect();
            let last = shown.last().map(|l| l.trim().to_string()).unwrap_or_default();
            log("task waiting on the agent", json!({ "uid": t.uid, "input": input }));
            return Ok(answer(&t.uid, Said::NotReady, Some(format!("the agent isn't taking input ({}): {last}", input_name(&input))), Some(&j)));
        }
        let (rex, _) = boot(&c).await.map_err(fail)?;
        {
            let lock = self.lock(&t.uid);
            let _held = lock.lock().await;
            if self.journal(&t.uid).is_some_and(|j| j.state == Journaled::Canceled) {
                drop(_held);
                drop(_delivering);
                return self.state(d, &t.uid, None).await.map_err(fail);
            }
            j.state = Journaled::Typing;
            j.rex = Some(rex.clone());
            j.typed_at = Some(jiff::Timestamp::now());
            self.write(&j).map_err(fail)?;
        }
        let typed = type_prompt(&c, &b, &t.prompt).await;
        let lock = self.lock(&t.uid);
        let _held = lock.lock().await;
        // A cancel can't land while it's typed (it waits), but its journal is never written over.
        if self.journal(&t.uid).is_some_and(|j| j.state == Journaled::Canceled) {
            drop(_held);
            drop(_delivering);
            return self.state(d, &t.uid, None).await.map_err(fail);
        }
        match typed {
            Ok(Some(started)) => {
                j.state = Journaled::Delivered;
                self.write(&j).map_err(fail)?;
                self.latches.lock().expect("latches").insert(t.uid.clone(), Latch { rex, seen_working: started, outcome: None });
                log("task delivered", json!({ "uid": t.uid, "id": t.id, "session_id": sid, "block_id": bid, "started": started }));
            }
            Ok(None) | Err(_) => {
                j.state = Journaled::Interrupted;
                j.message = Some(match typed {
                    Err(e) => format!("typing the prompt failed: {e:#}"),
                    _ => "the agent didn't take the prompt".into(),
                });
                self.write(&j).map_err(fail)?;
                log("task interrupted", json!({ "uid": t.uid, "why": j.message }));
            }
        }
        drop(_held);
        drop(_delivering);
        self.state(d, &t.uid, None).await.map_err(fail)
    }

    async fn session_running(&self, d: &Shared, c: &Client, j: &Journal) -> bool {
        let (Some(s), Some(b)) = (j.session_id.as_deref(), j.block_id.as_deref()) else { return false };
        if d.attach(c, s).await.is_err() {
            return false;
        }
        foreground(c, &BlockRef::new(s, b)).await.is_some_and(|fg| is_agent(&fg, &j.agent))
    }

    /// Cancels: no delivery after this, and an agent at work is interrupted with the keys a
    /// person would press (Escape).
    async fn cancel(&self, d: &Shared, uid: &str) -> anyhow::Result<Answer> {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let lock = self.lock(uid);
            let held = lock.lock().await;
            let j = self.journal(uid);
            match j.as_ref().map(|j| j.state) {
                None | Some(Journaled::Created) => {
                    let mut j = j.unwrap_or(Journal {
                        uid: uid.into(),
                        id: String::new(),
                        agent: String::new(),
                        state: Journaled::Canceled,
                        session_id: None,
                        block_id: None,
                        cwd: None,
                        rex: None,
                        typed_at: None,
                        message: None,
                    });
                    j.state = Journaled::Canceled;
                    self.write(&j)?;
                    log("task canceled", json!({ "uid": uid, "delivered": false }));
                    return Ok(answer(uid, Said::Canceled, None, Some(&j)));
                }
                // Being typed now: wait for it to land, then interrupt it.
                Some(Journaled::Typing) if self.is_delivering(uid) => {
                    drop(held);
                    anyhow::ensure!(Instant::now() < deadline, "its prompt is still being typed; ask again");
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    continue;
                }
                Some(Journaled::Typing | Journaled::Delivered) => {
                    // Its terminal, as it is once its agent is back (the lock isn't held while it
                    // waits); then, under the lock, the journal again.
                    drop(held);
                    let c = d.rex().await?;
                    let seen = self.current(d, &c, j.as_ref().expect("there"), RESTORE_WAIT).await?;
                    let lock = self.lock(uid);
                    let _held = lock.lock().await;
                    let Some(mut j) = self.journal(uid).filter(|j| matches!(j.state, Journaled::Typing | Journaled::Delivered)) else { continue };
                    let at_work = seen.there && (matches!(seen.state.as_deref(), Some("working" | "blocked")) || matches!(seen.input, Input::Busy | Input::Dialog { .. }));
                    if let (true, Some(s), Some(b)) = (at_work, j.session_id.clone(), j.block_id.clone()) {
                        Terminal::new(c.clone(), BlockRef::new(&s, &b)).write("\u{1b}").await?;
                    }
                    log("task canceled", json!({ "uid": uid, "delivered": true, "interrupted": at_work, "terminal": seen.there }));
                    j.state = Journaled::Canceled;
                    self.write(&j)?;
                    if let Some(l) = self.latches.lock().expect("latches").get_mut(uid) {
                        l.outcome = Some((Said::Canceled, None));
                    }
                    return Ok(answer(uid, Said::Canceled, None, Some(&j)));
                }
                Some(Journaled::Interrupted | Journaled::Canceled) => {
                    return Ok(answer(uid, if j.as_ref().is_some_and(|j| j.state == Journaled::Canceled) { Said::Canceled } else { Said::Interrupted }, None, j.as_ref()));
                }
            }
        }
    }

    /// The task's terminal now. For one typed in an earlier boot of Rex (a pod since replaced),
    /// once its agent has said something in this boot, or it's clear it won't: its terminal isn't
    /// there, or a shell is in front, for GRACE; or `cap` is up.
    async fn current(&self, d: &Shared, c: &Client, j: &Journal, cap: Duration) -> anyhow::Result<Look> {
        let (rex, started) = boot(c).await?;
        if j.rex.is_none() || j.rex.as_deref() == Some(&rex) {
            return look(d, c, j).await;
        }
        let deadline = Instant::now() + cap;
        let (mut shell_since, mut missing_since): (Option<Instant>, Option<Instant>) = (None, None);
        loop {
            let seen = look(d, c, j).await?;
            if Instant::now() >= deadline || (seen.there && seen.updated.is_some_and(|u| u >= started)) {
                return Ok(seen);
            }
            if !seen.there {
                if missing_since.get_or_insert_with(Instant::now).elapsed() >= GRACE {
                    return Ok(seen);
                }
            } else if seen.foreground.as_deref().is_some_and(|f| !f.is_empty() && !is_agent(f, &j.agent)) {
                if shell_since.get_or_insert_with(Instant::now).elapsed() >= GRACE {
                    return Ok(seen);
                }
            } else {
                shell_since = None;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }

    /// At a new pod's start: whether the agent of a task that was waiting came back to its
    /// question. It's settled the moment the agent reports anything in this boot of Rex: `blocked`
    /// carries it into this boot, anything else interrupts it. An agent that never reports is
    /// waited for until `cap`.
    async fn settle(&self, d: &Shared, uid: &str, cap: Duration) -> anyhow::Result<Answer> {
        let deadline = Instant::now() + cap;
        let c = d.rex().await?;
        let (rex, started) = boot(&c).await?;
        let Some(mut j) = self.journal(uid).filter(|j| j.state == Journaled::Delivered && j.rex.as_deref() != Some(&rex)) else {
            return self.state(d, uid, None).await;
        };
        let interrupted = |this: &Tasks, mut j: Journal, why: String| -> anyhow::Result<Answer> {
            j.state = Journaled::Interrupted;
            j.message = Some(why);
            this.write(&j)?;
            log("task interrupted", json!({ "uid": j.uid, "why": j.message }));
            Ok(answer(&j.uid, Said::Interrupted, j.message.clone(), Some(&j)))
        };
        // A shell in front for a moment may be about to start the agent, and a terminal not there
        // yet may be about to be restored (Rex answers before it has brought its sessions back);
        // for longer, that's what came back instead.
        let mut shell_since: Option<Instant> = None;
        let mut missing_since: Option<Instant> = None;
        loop {
            let seen = look(d, &c, &j).await?;
            if !seen.there {
                if missing_since.get_or_insert_with(Instant::now).elapsed() >= GRACE || Instant::now() >= deadline {
                    return interrupted(self, j, "its agent's terminal didn't come back".into());
                }
                tokio::time::sleep(Duration::from_millis(250)).await;
                continue;
            }
            if seen.updated.is_some_and(|u| u >= started) {
                if seen.state.as_deref() == Some("blocked") {
                    let lock = self.lock(uid);
                    let _held = lock.lock().await;
                    j.rex = Some(rex.clone());
                    self.write(&j)?;
                    self.latches.lock().expect("latches").insert(uid.into(), Latch { rex: rex.clone(), seen_working: false, outcome: None });
                    log("task carried", json!({ "uid": uid }));
                    return Ok(answer(uid, Said::Waiting, None, Some(&j)));
                }
                return interrupted(self, j, format!("its agent came back {}, not waiting", seen.state.as_deref().unwrap_or("with no status")));
            }
            if let Some(other) = seen.foreground.as_deref().filter(|f| !f.is_empty() && !is_agent(f, &j.agent)) {
                if shell_since.get_or_insert_with(Instant::now).elapsed() >= GRACE {
                    return interrupted(self, j, format!("its agent didn't come back (the terminal runs {other})"));
                }
            } else {
                shell_since = None;
            }
            if Instant::now() >= deadline {
                return interrupted(self, j, format!("its agent didn't say anything within {}s", cap.as_secs()));
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }
}

fn input_name(i: &Input) -> &'static str {
    match i {
        Input::Ready => "ready",
        Input::Busy => "busy",
        Input::Dialog { .. } => "a dialog",
        Input::SignIn => "it wants a sign-in",
        Input::Draft => "something is typed in its input box",
        Input::Unknown => "starting, or a screen deckhand doesn't know",
    }
}

#[derive(Deserialize)]
pub struct TaskReq {
    pub id: String,
    pub uid: String,
    pub agent: String,
    pub prompt: String,
    #[serde(default)]
    pub repo: Option<String>,
    #[serde(default, rename = "ref")]
    pub git_ref: Option<String>,
}

fn reply(r: Result<Answer, Response>) -> Response {
    match r {
        Ok(a) => {
            let status = match a.state {
                Said::NotReady | Said::Delivering => StatusCode::CONFLICT,
                Said::UnknownRef => StatusCode::UNPROCESSABLE_ENTITY,
                _ => StatusCode::OK,
            };
            (status, Json(a)).into_response()
        }
        Err(r) => r,
    }
}

/// `POST /v1/tasks {id, uid, agent, prompt, repo?, ref?}`: delivers it, once.
pub async fn post(State(d): State<Shared>, Json(t): Json<TaskReq>) -> Response {
    if !valid_uid(&t.uid) || !valid_id(&t.id) {
        return refuse(StatusCode::BAD_REQUEST, "id is a task ID and uid a UUID");
    }
    if !d.tasks.agents.iter().any(|a| a == &t.agent) {
        // The template's agents as they were when this pod started: a new pod has today's.
        return reply(Ok(answer(&t.uid, Said::NotReady, Some(format!("this pod wasn't started with agent {}: a new pod takes the template's agents", t.agent)), None)));
    }
    if t.prompt.trim().is_empty() || t.prompt.len() > PROMPT_LIMIT || t.prompt.contains('\0') {
        return refuse(StatusCode::BAD_REQUEST, "the prompt is empty, too long, or holds a NUL");
    }
    if t.repo.as_deref().is_some_and(|r| !repos::valid_name(r)) || t.git_ref.as_deref().is_some_and(|r| !repos::valid_ref(r)) || (t.git_ref.is_some() && t.repo.is_none()) {
        return refuse(StatusCode::BAD_REQUEST, "bad repository name or ref");
    }
    // Run to its end whoever's still listening: a controller that goes away mid-delivery (it
    // restarted, its request timed out) mustn't cut the typing short. It asks again, and hears
    // how it went.
    let delivery = tokio::spawn(async move { d.tasks.deliver(&d, &t).await });
    reply(delivery.await.unwrap_or_else(|e| Err(refuse(StatusCode::INTERNAL_SERVER_ERROR, &format!("the delivery failed: {e}")))))
}

#[derive(Deserialize)]
pub struct StateQuery {
    after: Option<String>,
    wait: Option<String>,
    seen: Option<String>,
    settle: Option<String>,
}

fn secs(s: Option<&str>, max: u64) -> Duration {
    Duration::from_secs(s.and_then(|s| s.trim_end_matches('s').parse::<u64>().ok()).unwrap_or(0).min(max))
}

/// `GET /v1/tasks/{uid}?after=STATE&wait=25s&seen=working&settle=30s`: the task now; with
/// `after`, once it's something else or `wait` is up; with `settle`, the settle at a new pod's
/// start.
pub async fn get(State(d): State<Shared>, UrlPath(uid): UrlPath<String>, Query(q): Query<StateQuery>) -> Response {
    if !valid_uid(&uid) {
        return refuse(StatusCode::BAD_REQUEST, "uid is a UUID");
    }
    let fail = |e: anyhow::Error| refuse(StatusCode::BAD_GATEWAY, &format!("{e:#}"));
    if q.settle.is_some() {
        return reply(d.tasks.settle(&d, &uid, secs(q.settle.as_deref(), 60)).await.map_err(fail));
    }
    let furthest = q.seen.as_deref().and_then(Said::parse);
    let after = q.after.as_deref().and_then(Said::parse);
    let deadline = Instant::now() + secs(q.wait.as_deref(), 30);
    loop {
        let a = match d.tasks.state(&d, &uid, furthest).await {
            Ok(a) => a,
            Err(e) => return fail(e),
        };
        if after.is_none_or(|x| x != a.state) || Instant::now() >= deadline {
            return (StatusCode::OK, Json(a)).into_response();
        }
        tokio::time::sleep(Duration::from_millis(400)).await;
    }
}

/// `DELETE /v1/tasks/{uid}`: canceled, and its agent interrupted if it was at work.
pub async fn delete(State(d): State<Shared>, UrlPath(uid): UrlPath<String>) -> Response {
    if !valid_uid(&uid) {
        return refuse(StatusCode::BAD_REQUEST, "uid is a UUID");
    }
    reply(d.tasks.cancel(&d, &uid).await.map_err(|e| refuse(StatusCode::BAD_GATEWAY, &format!("{e:#}"))))
}

/// Follows each delivered task's agent between the controller's questions, so a turn that starts
/// and ends between two of them still counts as seen working.
pub async fn watch(d: Shared) {
    loop {
        tokio::time::sleep(Duration::from_millis(500)).await;
        let uids: Vec<String> = d.tasks.latches.lock().expect("latches").iter().filter(|(_, l)| l.outcome.is_none()).map(|(u, _)| u.clone()).collect();
        for uid in uids {
            let _ = crate::bounded(d.tasks.state(&d, &uid, None)).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uids_and_ids_are_checked() {
        assert!(valid_uid("0f8e2a4c-1b3d-4e5f-8a9b-0c1d2e3f4a5b"));
        for bad in ["", "../etc/passwd", "a/b", "0f8e2a4c 1b3d", "zzzzzzzz"] {
            assert!(!valid_uid(bad), "{bad}");
        }
        assert!(valid_id("fix-login-2"));
        for bad in ["", "-x", "x-", "X", "a/b", "a..b"] {
            assert!(!valid_id(bad), "{bad}");
        }
    }

    #[test]
    fn a_journal_is_written_whole_and_read_only_for_its_uid() {
        let dir = std::env::temp_dir().join(format!("deckhand-journal-{}", std::process::id()));
        let t = Tasks::new(dir.clone(), vec!["scripted".into()]);
        let uid = "0f8e2a4c-1b3d-4e5f-8a9b-0c1d2e3f4a5b";
        let j = Journal {
            uid: uid.into(),
            id: "a".into(),
            agent: "scripted".into(),
            state: Journaled::Typing,
            session_id: None,
            block_id: None,
            cwd: None,
            rex: Some("r1".into()),
            typed_at: None,
            message: None,
        };
        t.write(&j).unwrap();
        assert_eq!(t.journal(uid).unwrap().state, Journaled::Typing);
        // A journal under one uid that names another isn't that task's.
        std::fs::copy(t.path(uid), t.path("11111111-1b3d-4e5f-8a9b-0c1d2e3f4a5b")).unwrap();
        assert!(t.journal("11111111-1b3d-4e5f-8a9b-0c1d2e3f4a5b").is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_agent_is_known_by_its_process() {
        assert!(is_agent("claude", "claude") && is_agent("node", "claude") && is_agent("scripted", "scripted"));
        assert!(!is_agent("bash", "scripted") && !is_agent("node", "scripted") && !is_agent("", "claude"));
    }
}
