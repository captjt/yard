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
//! **Sessions.** Each task has a Rex session of its own, and Rex allows `REX_MAX_SESSIONS` at
//! once (the image's 8, unless the template says otherwise). A finished task's
//! session stays, with its agent, for a person to look at: until a new task needs its room (the
//! one quiet longest goes first), or it's been quiet for an hour. deckhand never closes a session
//! it didn't make (a person's), nor an unfinished task's. A task with no room left fails at once
//! (`full`), saying how many sessions there are.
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

use crate::{Input, Shared, classify, log, repos, type_prompt, wait_input};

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
/// When Rex can't tell what runs in front (under gVisor), how long an agent that looks busy may
/// show the same screen and status before it's taken for gone: a live agent's spinner moves.
const STALL: Duration = Duration::from_secs(10 * 60);
/// How long a finished task's session stays once its agent is quiet; then it's closed.
const KEEP: Duration = Duration::from_secs(60 * 60);
/// How often finished tasks' sessions are looked at for one quiet longer than `KEEP`.
const SWEEP_EVERY: Duration = Duration::from_secs(5 * 60);
/// The most sessions one delivery closes to make room before it gives up for now (another
/// delivery may be taking the room it makes).
const ROOM_TRIES: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Journaled {
    /// Its session was made; nothing typed.
    Created,
    /// About to type, or typing: never typed again.
    Typing,
    Delivered,
    Interrupted,
    /// Canceled, and its agent, seen at work, not yet interrupted: a cancel asked again tries
    /// the interrupt again. Written before the interrupt, so nothing that looks at the terminal
    /// after it can take the agent's stop for the end of its turn.
    Canceling,
    Canceled,
}

impl Journaled {
    fn canceled(self) -> bool {
        matches!(self, Journaled::Canceling | Journaled::Canceled)
    }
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
    /// What deckhand said of a delivered task once it was over (done, failed, interrupted), so
    /// it says the same after a restart.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<Said>,
    /// When its task was over, as deckhand saw it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<jiff::Timestamp>,
}

impl Journal {
    /// Its task is over, as deckhand saw it: interrupted, canceled (its agent interrupted), or an
    /// outcome said.
    fn over(&self) -> bool {
        matches!(self.state, Journaled::Interrupted | Journaled::Canceled) || self.outcome.is_some()
    }
}

/// When a journal's task was over, as far as deckhand can tell: `None` while it isn't, or may not
/// be. One delivered under an earlier boot of Rex was over when this boot began: deliveries come
/// after the settle, which carries a waiting one into this boot.
fn finished(j: &Journal, rex: &str, booted: jiff::Timestamp) -> Option<jiff::Timestamp> {
    if j.over() {
        // Written before deckhand kept the time: the oldest there is.
        return Some(j.finished_at.unwrap_or(jiff::Timestamp::UNIX_EPOCH));
    }
    (j.state == Journaled::Delivered && j.rex.as_deref() != Some(rex)).then_some(booted)
}

/// A finished task's session that's still open, and since when it's been quiet.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Kept {
    uid: String,
    session_id: String,
    quiet_since: jiff::Timestamp,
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
    /// Its sandbox's Rex has as many sessions as it allows, and none is a finished task's.
    Full,
    /// Rex refused its session for a reason that asking again won't change.
    Undeliverable,
}

impl Said {
    fn parse(s: &str) -> Option<Said> {
        serde_json::from_value(json!(s)).ok()
    }

    fn is_final(self) -> bool {
        matches!(self, Said::Done | Said::Failed | Said::Interrupted | Said::Canceled | Said::UnknownRef | Said::Full | Said::Undeliverable)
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
    /// The screen and status last seen, and since when they've been just so.
    still: Option<(u64, Instant)>,
}

impl Latch {
    fn new(rex: &str, seen_working: bool) -> Latch {
        Latch { rex: rex.into(), seen_working, outcome: None, still: None }
    }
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

    /// The task's journal: `None` when there's none, an error when there's one that can't be
    /// read (or names another task). Only `None` says nothing was typed.
    pub fn journal(&self, uid: &str) -> Result<Option<Journal>, String> {
        let bytes = match std::fs::read(self.path(uid)) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(format!("its journal can't be read: {e}")),
        };
        let j: Journal = serde_json::from_slice(&bytes).map_err(|e| format!("its journal can't be read: it isn't one (line {}, column {})", e.line(), e.column()))?;
        if j.uid != uid {
            return Err("its journal is another task's".into());
        }
        Ok(Some(j))
    }

    /// Whether a delivery under way must stop: canceled, or the journal can't be read.
    fn stop_delivery(&self, uid: &str) -> bool {
        self.journal(uid).map_or(true, |j| j.is_some_and(|j| j.state.canceled()))
    }

    /// Written whole, synced, then renamed into place: a crash leaves the old one or the new.
    /// The first that says its task is over says when.
    fn write(&self, j: &Journal) -> anyhow::Result<()> {
        use std::io::Write as _;
        let mut j = j.clone();
        if j.over() && j.finished_at.is_none() {
            j.finished_at = Some(jiff::Timestamp::now());
        }
        std::fs::create_dir_all(&self.dir)?;
        let tmp = self.dir.join(format!(".{}.json.tmp", j.uid));
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(&serde_json::to_vec_pretty(&j)?)?;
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
        self.journals().into_iter().filter(|j| j.state.canceled()).filter_map(|j| j.block_id).collect()
    }

    /// Every journal that can be read, each under its own uid.
    fn journals(&self) -> Vec<Journal> {
        let Ok(rd) = std::fs::read_dir(&self.dir) else { return vec![] };
        rd.filter_map(|e| e.ok())
            .filter_map(|e| e.file_name().to_string_lossy().strip_suffix(".json").filter(|u| valid_uid(u)).map(str::to_string))
            .filter_map(|uid| self.journal(&uid).ok().flatten())
            .collect()
    }

    /// The sessions of tasks that are over and still open, quiet longest first. Quiet since its
    /// task was over, or its agent's last word if that's later (a person may be using it).
    async fn kept(&self, d: &Shared, c: &Client) -> anyhow::Result<Vec<Kept>> {
        let live: HashSet<String> = c.call_raw("session.list", Value::Null).await?.payload["sessions"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|s| s["session_id"].as_str().map(str::to_string))
            .collect();
        let (rex, booted) = boot(c).await?;
        let mut out = vec![];
        for j in self.journals() {
            let Some(sid) = j.session_id.clone().filter(|s| live.contains(s)) else { continue };
            let Some(over) = finished(&j, &rex, booted) else { continue };
            let mut said = None;
            if let Some(b) = j.block_id.as_deref()
                && d.attach(c, &sid).await.is_ok()
            {
                let status = c.call_block(&BlockRef::new(&sid, b), api::terminal::ProgramStatus {}).await.ok();
                said = status.and_then(|s| s.records.first().and_then(|r| r.updated_at.parse::<jiff::Timestamp>().ok()));
            }
            out.push(Kept { uid: j.uid, session_id: sid, quiet_since: said.map_or(over, |t| t.max(over)) });
        }
        out.sort_by_key(|k| k.quiet_since);
        Ok(out)
    }

    /// Closes the session of the task over that's been quiet longest, for another task's room:
    /// whether there was one.
    async fn make_room(&self, d: &Shared, c: &Client) -> anyhow::Result<bool> {
        let Some(k) = self.kept(d, c).await?.into_iter().next() else { return Ok(false) };
        close(c, &k, "room for another task").await;
        Ok(true)
    }

    /// Keeps what deckhand said of a delivered task that's over, unless something else wrote its
    /// journal meanwhile (a cancel, a settle that carried it).
    async fn keep_outcome(&self, seen: &Journal, said: Said, message: Option<String>) {
        let lock = self.lock(&seen.uid);
        let _held = lock.lock().await;
        let Ok(Some(mut j)) = self.journal(&seen.uid) else { return };
        if j.state != Journaled::Delivered || j.outcome.is_some() || j.rex != seen.rex {
            return;
        }
        j.outcome = Some(said);
        j.message = message;
        if let Err(e) = self.write(&j) {
            log("task outcome not kept", json!({ "uid": j.uid, "error": format!("{e:#}") }));
        }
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

/// A second window in a task's session, `files`, with Rex's file browser on the task's folder (its
/// worktree, or `~/work`): for a person who attaches, to look over what the agent is changing, or
/// drag a file in or out. It doesn't take focus or room from the agent's window, and deckhand
/// never reads it: it reads terminals alone. The task doesn't need it, so one that won't open is
/// only logged. Rex makes a window only for a connection attached to its session, so it attaches
/// first, as delivery does next anyway.
async fn files_window(d: &Shared, c: &Client, session_id: &str, key: &str, cwd: &str, uid: &str) {
    let window = api::session::NewWindow {
        session_id: session_id.into(),
        window_label: Some("files".into()),
        layout: Layout::block(api::fs::BrowserOptions { working_dir: Some(cwd.into()) }).label("files"),
        focus: Some(false),
        idempotency_key: Some(format!("{key}-files")),
    };
    let made = match d.attach(c, session_id).await {
        Ok(()) => c.call(window).await.map(drop).map_err(anyhow::Error::from),
        Err(e) => Err(e),
    };
    if let Err(e) = made {
        log("task files window not made", json!({ "uid": uid, "error": format!("{e:#}") }));
    }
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

/// What runs in front of a task's terminal, as [`foreground`](crate::foreground) tells it, except that it's the
/// agent when the agent is anywhere between that and the terminal's own program: a tool it runs, a
/// pager or an editor in front is the agent at work. `None` when that can't be told.
async fn in_front(c: &Client, b: &BlockRef, agent: &str) -> Option<String> {
    let out = c.call_block(b, api::terminal::Process {}).await.ok()?;
    front_for(&serde_json::to_value(out).ok()?, agent)
}

/// [`in_front`]'s rule, from what `terminal.process` gives.
fn front_for(v: &Value, agent: &str) -> Option<String> {
    let fg = crate::front(&v["foreground"]["name"], &v["child"]["name"])?;
    // Nothing runs, the agent is in front, or there's no foreground to go up from (gVisor).
    if fg.is_empty() || is_agent(&fg, agent) || v["foreground"].is_null() {
        return Some(fg);
    }
    let above: Vec<&str> = v["ancestors"].as_array().into_iter().flatten().filter_map(|p| p["name"].as_str()).collect();
    if above.iter().any(|name| is_agent(name, agent)) {
        return Some(agent.to_string());
    }
    // Rex lists what's between, or nothing is (the terminal's own program is in front): the agent
    // isn't there. With neither (more than 16 between, or one that exited) it can't be told.
    (!above.is_empty() || v["foreground"]["pid"] == v["child"]["pid"]).then_some(fg)
}

/// One look at a task's terminal.
struct Look {
    /// The block is still there.
    there: bool,
    state: Option<String>,
    updated: Option<jiff::Timestamp>,
    /// What runs in front, as [`in_front`] tells it: `None` when that can't be told.
    foreground: Option<String>,
    input: Input,
    /// The screen's bottom and the status's time, hashed: what moves while an agent lives.
    screen: u64,
}

async fn look(d: &Shared, c: &Client, j: &Journal) -> anyhow::Result<Look> {
    let gone = || Look { there: false, state: None, updated: None, foreground: Some(String::new()), input: Input::Unknown, screen: 0 };
    let (Some(sid), Some(bid)) = (j.session_id.as_deref(), j.block_id.as_deref()) else {
        return Ok(gone());
    };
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
    let lines = Terminal::new(c.clone(), b.clone()).tail(30).await?;
    // The status read once: its state and its time agree.
    let status = c.call_block(&b, api::terminal::ProgramStatus {}).await.ok();
    let record = status.as_ref().and_then(|s| s.records.first());
    let state = record.map(|r| r.state.clone());
    let updated = record.and_then(|r| r.updated_at.parse().ok());
    let input = classify(&lines, state.as_deref());
    let screen = {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        (&lines, record.map(|r| &r.updated_at)).hash(&mut h);
        h.finish()
    };
    let foreground = in_front(c, &b, &j.agent).await;
    Ok(Look { there: true, state, updated, foreground, input, screen })
}

/// What a look at a delivered task's terminal says became of it. `fresh`: the status was set
/// after the prompt was typed. `stalled`: Rex can't tell what runs in front, and the screen and
/// status haven't moved for [`STALL`].
fn judge(seen: &Look, agent: &str, fresh: bool, seen_working: bool, stalled: bool) -> (Said, Option<String>) {
    if !seen.there {
        return (Said::Interrupted, Some("its agent's terminal is gone".into()));
    }
    // What the agent said last, in this turn, stands even if it went after.
    match seen.state.as_deref() {
        Some("error") if fresh => return (Said::Failed, Some("the agent stopped with an error".into())),
        Some("done") if fresh => return (Said::Done, None),
        _ => {}
    }
    // Something other than the agent in front, and the agent nowhere above it: it's gone, whatever
    // its last status or screen said. When that can't be told, the status and the screen say.
    if let Some(f) = seen.foreground.as_deref().filter(|f| !is_agent(f, agent)) {
        return (Said::Interrupted, Some(format!("its agent isn't running ({})", in_front_words(f))));
    }
    match seen.state.as_deref() {
        Some("blocked") => (Said::Waiting, None),
        _ if seen.input == Input::Busy || seen.state.as_deref() == Some("working") => {
            if stalled {
                (Said::Interrupted, Some(format!("its agent looked busy, but its screen and status didn't move for {} minutes", STALL.as_secs() / 60)))
            } else {
                (Said::Working, None)
            }
        }
        _ if seen_working && matches!(seen.input, Input::Ready) => (Said::Done, None),
        _ if seen_working && seen.state.as_deref() == Some("idle") => (Said::Done, None),
        _ if matches!(seen.input, Input::Dialog { .. }) => (Said::Waiting, None),
        _ => (Said::Delivered, None),
    }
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
            let l = latches.entry(j.uid.clone()).or_insert_with(|| Latch::new(&rex, false));
            if l.rex != rex {
                *l = Latch::new(&rex, false);
            }
            if furthest == Some(Said::Working) {
                l.seen_working = true;
            }
            if let Some(o) = &l.outcome {
                return Ok(o.clone());
            }
        }
        let seen = look(d, &c, j).await?;
        // A cancel writes its journal before it interrupts the agent: one written meanwhile
        // means what this look saw may be that interrupt, not the end of a turn.
        if self.journal(&j.uid).is_ok_and(|now| now.is_some_and(|now| now.state.canceled())) {
            return Ok((Said::Canceled, None));
        }
        let typed = j.typed_at.unwrap_or(jiff::Timestamp::UNIX_EPOCH);
        let fresh = seen.updated.is_some_and(|u| u >= typed);
        let mut latches = self.latches.lock().expect("latches");
        let Some(l) = latches.get_mut(&j.uid) else { return Ok(judge(&seen, &j.agent, fresh, false, false)) };
        // Settled meanwhile (canceled): that stands.
        if let Some(o) = &l.outcome {
            return Ok(o.clone());
        }
        let now = Instant::now();
        let since = match l.still {
            Some((screen, since)) if screen == seen.screen => since,
            _ => now,
        };
        l.still = Some((seen.screen, since));
        let stalled = seen.there && seen.foreground.is_none() && now.duration_since(since) >= STALL;
        let (said, message) = judge(&seen, &j.agent, fresh, l.seen_working, stalled);
        if said == Said::Working {
            l.seen_working = true;
        }
        if said.is_final() {
            l.outcome = Some((said, message.clone()));
        }
        Ok((said, message))
    }

    /// The task now, from its journal and, once delivered, its terminal.
    pub async fn state(&self, d: &Shared, uid: &str, furthest: Option<Said>) -> anyhow::Result<Answer> {
        // One that can't be read may have been typed: it's never delivered, and it's over.
        let j = match self.journal(uid) {
            Ok(Some(j)) => j,
            Ok(None) => {
                let s = if self.is_delivering(uid) { Said::Delivering } else { Said::Undelivered };
                return Ok(answer(uid, s, None, None));
            }
            Err(why) => return Ok(answer(uid, Said::Interrupted, Some(why), None)),
        };
        let (said, message) = match j.state {
            Journaled::Created if self.is_delivering(uid) => (Said::Delivering, None),
            Journaled::Created => (Said::Undelivered, None),
            Journaled::Typing if self.is_delivering(uid) => (Said::Delivering, None),
            Journaled::Typing => {
                let lock = self.lock(uid);
                let _held = lock.lock().await;
                match self.journal(uid) {
                    Ok(Some(mut j)) if j.state == Journaled::Typing => {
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
            Journaled::Canceling | Journaled::Canceled => (Said::Canceled, None),
            Journaled::Delivered => match j.outcome {
                Some(said) => (said, j.message.clone()),
                None => {
                    let (said, message) = self.observe(d, &j, furthest).await?;
                    // A cancel journals its own.
                    if said.is_final() && said != Said::Canceled {
                        self.keep_outcome(&j, said, message.clone()).await;
                    }
                    (said, message)
                }
            },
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
        // Typed before, or cut off while typing, or a journal that can't be read: never again.
        let prev = match self.journal(&t.uid) {
            Ok(prev) if prev.as_ref().is_none_or(|j| j.state == Journaled::Created) => prev,
            _ => {
                drop(_delivering);
                return self.state(d, &t.uid, None).await.map_err(fail);
            }
        };
        d.touch();
        let home = std::env::var("HOME").unwrap_or_else(|_| "/home/agent".into());
        let cwd = match &t.repo {
            Some(repo) => match d.repos.worktree(repo, &t.id, &t.uid, t.git_ref.as_deref()).await {
                Ok(wt) => wt.to_string_lossy().into_owned(),
                Err(repos::WorktreeError::UnknownRef(why)) => return Ok(answer(&t.uid, Said::UnknownRef, Some(why), None)),
                // Not ready, with why: the controller shows it on the task and asks again. git's
                // own words name paths in the sandbox, so they go to the log, which is attach's.
                Err(repos::WorktreeError::Other(e)) => {
                    log("task worktree not made", json!({ "uid": t.uid, "error": format!("{e:#}") }));
                    return Ok(answer(&t.uid, Said::NotReady, Some(format!("its worktree couldn't be made: git failed; {LOG_SAYS}")), None));
                }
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
                let mut closed = 0;
                let created = loop {
                    let create = api::session::Create {
                        label: Some(format!("task {}", t.id)),
                        initial_windows: vec![api::session::create::InitialWindow { window_label: Some(t.agent.clone()), layout: layout.clone() }],
                        // Rex keeps a key's answer only when the call succeeded: the same key
                        // after a refusal makes a session.
                        idempotency_key: Some(key.clone()),
                    };
                    match c.call(create).await {
                        Ok(created) => break created,
                        // As many sessions as Rex allows: a finished task's goes, or none can.
                        Err(rex::Error::Api { error, .. }) if matches!(error.code, rex::ErrorCode::Conflict) && closed < ROOM_TRIES => {
                            if self.make_room(d, &c).await.map_err(fail)? {
                                closed += 1;
                                continue;
                            }
                            let n = c.call_raw("server.status", Value::Null).await.ok().and_then(|s| s.payload["session_count"].as_u64());
                            let why = match n {
                                Some(n) => format!("its sandbox has {n} sessions and all are in use, by unfinished tasks or by people: Rex there allows no more"),
                                None => "its sandbox's sessions are all in use, by unfinished tasks or by people: Rex there allows no more".into(),
                            };
                            log("task refused", json!({ "uid": t.uid, "why": why }));
                            return Ok(answer(&t.uid, Said::Full, Some(why), None));
                        }
                        Err(rex::Error::Api { error, .. })
                            if matches!(
                                error.code,
                                rex::ErrorCode::BadRequest
                                    | rex::ErrorCode::NotFound
                                    | rex::ErrorCode::MethodNotFound
                                    | rex::ErrorCode::NotSupported
                                    | rex::ErrorCode::Refused
                                    | rex::ErrorCode::TooLarge
                                    | rex::ErrorCode::RevisionTooLow
                            ) =>
                        {
                            let why = format!("Rex refused its session ({}); {LOG_SAYS}", error.code);
                            log("task refused", json!({ "uid": t.uid, "why": why, "rex": error.message }));
                            return Ok(answer(&t.uid, Said::Undeliverable, Some(why), None));
                        }
                        Err(e) => return Err(fail(e.into())),
                    }
                };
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
                    outcome: None,
                    finished_at: None,
                };
                // Canceled meanwhile: the cancel's journal stands.
                let lock = self.lock(&t.uid);
                let _held = lock.lock().await;
                if self.journal(&t.uid).map_or(true, |j| j.is_some_and(|j| j.state != Journaled::Created)) {
                    let _ = c.call_raw("session.destroy", json!({ "session_id": created.session_id })).await;
                    drop(_held);
                    drop(_delivering);
                    return self.state(d, &t.uid, None).await.map_err(fail);
                }
                self.write(&j).map_err(fail)?;
                files_window(d, &c, &created.session_id, &key, &cwd, &t.uid).await;
                j
            }
        };
        let (sid, bid) = (j.session_id.clone().unwrap_or_default(), j.block_id.clone().unwrap_or_default());
        d.attach(&c, &sid).await.map_err(fail)?;
        let b = BlockRef::new(&sid, &bid);
        let (input, _) = wait_input(&c, &b, INPUT_WAIT, true).await.map_err(fail)?;
        if input != Input::Ready {
            log("task waiting on the agent", json!({ "uid": t.uid, "input": input }));
            return Ok(answer(&t.uid, Said::NotReady, Some(not_taking_input(&input, &t.id)), Some(&j)));
        }
        let (rex, _) = boot(&c).await.map_err(fail)?;
        {
            let lock = self.lock(&t.uid);
            let _held = lock.lock().await;
            if self.stop_delivery(&t.uid) {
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
        if self.stop_delivery(&t.uid) {
            drop(_held);
            drop(_delivering);
            return self.state(d, &t.uid, None).await.map_err(fail);
        }
        match typed {
            Ok(Some(started)) => {
                j.state = Journaled::Delivered;
                self.write(&j).map_err(fail)?;
                self.latches.lock().expect("latches").insert(t.uid.clone(), Latch::new(&rex, started));
                log("task delivered", json!({ "uid": t.uid, "id": t.id, "session_id": sid, "block_id": bid, "started": started }));
            }
            Ok(None) | Err(_) => {
                j.state = Journaled::Interrupted;
                let error = typed.as_ref().err().map(|e| format!("{e:#}"));
                j.message = Some(match error {
                    Some(_) => format!("typing the prompt failed; {LOG_SAYS}"),
                    None => "the agent didn't take the prompt".into(),
                });
                self.write(&j).map_err(fail)?;
                log("task interrupted", json!({ "uid": t.uid, "why": j.message, "error": error }));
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
        in_front(c, &BlockRef::new(s, b), &j.agent).await.is_some_and(|fg| is_agent(&fg, &j.agent))
    }

    /// Cancels: no delivery after this, and an agent at work is interrupted with the keys a
    /// person would press (Escape).
    async fn cancel(&self, d: &Shared, uid: &str) -> anyhow::Result<Answer> {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let lock = self.lock(uid);
            let held = lock.lock().await;
            // One that can't be read is over as it is (never delivered after): it's left alone.
            let Ok(j) = self.journal(uid) else {
                drop(held);
                return self.state(d, uid, None).await;
            };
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
                        outcome: None,
                        finished_at: None,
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
                // Typed, or canceled with its interrupt still owed (asked again, it's tried again).
                Some(Journaled::Typing | Journaled::Delivered | Journaled::Canceling) => {
                    // Its terminal, as it is once its agent is back (the lock isn't held while it
                    // waits); then, under the lock, the journal again.
                    drop(held);
                    let c = d.rex().await?;
                    let seen = self.current(d, &c, j.as_ref().expect("there"), RESTORE_WAIT).await?;
                    let lock = self.lock(uid);
                    let _held = lock.lock().await;
                    let Some(mut j) = self.journal(uid).ok().flatten().filter(|j| matches!(j.state, Journaled::Typing | Journaled::Delivered | Journaled::Canceling)) else {
                        continue;
                    };
                    let at_work = seen.there && (matches!(seen.state.as_deref(), Some("working" | "blocked")) || matches!(seen.input, Input::Busy | Input::Dialog { .. }));
                    // Canceled first, in the journal and in memory: what's seen of the terminal
                    // from here on, the interrupt's own effect included, is the cancel's.
                    j.state = if at_work { Journaled::Canceling } else { Journaled::Canceled };
                    self.write(&j)?;
                    if let Some(l) = self.latches.lock().expect("latches").get_mut(uid) {
                        l.outcome = Some((Said::Canceled, None));
                    }
                    if let (true, Some(s), Some(b)) = (at_work, j.session_id.clone(), j.block_id.clone()) {
                        // It stays canceled if the keys don't reach the agent: a cancel asked
                        // again (the controller's, at the sandbox's next ready) tries again.
                        Terminal::new(c.clone(), BlockRef::new(&s, &b)).press("escape").await?;
                        j.state = Journaled::Canceled;
                        self.write(&j)?;
                    }
                    log("task canceled", json!({ "uid": uid, "delivered": true, "interrupted": at_work, "terminal": seen.there }));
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
        let Some(mut j) = self.journal(uid).ok().flatten().filter(|j| j.state == Journaled::Delivered && j.outcome.is_none() && j.rex.as_deref() != Some(&rex)) else {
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
                    self.latches.lock().expect("latches").insert(uid.into(), Latch::new(&rex, false));
                    log("task carried", json!({ "uid": uid }));
                    return Ok(answer(uid, Said::Waiting, None, Some(&j)));
                }
                return interrupted(self, j, format!("its agent came back {}, not waiting", state_words(seen.state.as_deref())));
            }
            if let Some(other) = seen.foreground.as_deref().filter(|f| !f.is_empty() && !is_agent(f, &j.agent)) {
                if shell_since.get_or_insert_with(Instant::now).elapsed() >= GRACE {
                    return interrupted(self, j, format!("its agent didn't come back ({})", in_front_words(other)));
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

/// Closes a finished task's session, and its agent with it.
async fn close(c: &Client, k: &Kept, why: &str) {
    match c.call_raw("session.destroy", json!({ "session_id": k.session_id })).await {
        Ok(_) => log("task session closed", json!({ "uid": k.uid, "session_id": k.session_id, "why": why })),
        Err(e) => log("task session not closed", json!({ "uid": k.uid, "session_id": k.session_id, "error": format!("{e:#}") })),
    }
}

/// Those of `kept` quiet since before `cutoff`.
fn stale(kept: Vec<Kept>, cutoff: jiff::Timestamp) -> Vec<Kept> {
    kept.into_iter().filter(|k| k.quiet_since < cutoff).collect()
}

/// Closes the sessions of finished tasks quiet for longer than `KEEP`.
pub async fn sweep(d: Shared) {
    loop {
        tokio::time::sleep(SWEEP_EVERY).await;
        let Ok(c) = crate::bounded(d.rex()).await else { continue };
        let Ok(kept) = crate::bounded(d.tasks.kept(&d, &c)).await else { continue };
        let cutoff = jiff::Timestamp::now() - jiff::SignedDuration::try_from(KEEP).expect("an hour");
        for k in stale(kept, cutoff) {
            close(&c, &k, "its task was over, and it was quiet for an hour").await;
        }
    }
}

// A task's message is readable with `read`; what's on a terminal is `attach`'s. So a message is in
// Yard's own words: what kind of thing is in the way, never a screen's text, a program's name, or
// what git or Rex said (those go to deckhand's log, which attach reads).

/// Where the rest is, for a message that leaves it out.
const LOG_SAYS: &str = "deckhand's log has the rest (yard logs SANDBOX --container deckhand, with attach)";

/// Why an agent isn't taking a prompt: what's in the way, and where its screen can be seen.
fn not_taking_input(input: &Input, task: &str) -> String {
    format!("the agent isn't taking input ({}); its screen is attach's to see (yard screen SANDBOX --task {task})", input_name(input))
}

/// What's in front of a task's terminal instead of its agent: a shell, another program, or nothing.
fn in_front_words(fg: &str) -> &'static str {
    match fg.trim_start_matches('-') {
        "" => "nothing runs in its terminal",
        f if crate::SHELLS.contains(&f) => "a shell is in front",
        _ => "another program is in front",
    }
}

/// A program status's state: Rex's own words for it, or that it's another.
fn state_words(state: Option<&str>) -> &'static str {
    match state {
        None => "with no status",
        Some("idle") => "idle",
        Some("working") => "working",
        Some("blocked") => "blocked",
        Some("done") => "done",
        Some("error") => "with an error",
        Some(_) => "with another status",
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
        let r = d.tasks.settle(&d, &uid, secs(q.settle.as_deref(), 60)).await;
        // A new pod's Rex may not have been ready for the connection deckhand opened first: the
        // controller asks again, on a new one.
        if r.is_err() {
            d.forget_rex().await;
        }
        return reply(r.map_err(fail));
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
            outcome: None,
            finished_at: None,
        };
        t.write(&j).unwrap();
        assert_eq!(t.journal(uid).unwrap().unwrap().state, Journaled::Typing);
        // A journal under one uid that names another isn't that task's, and isn't "none" either.
        std::fs::copy(t.path(uid), t.path("11111111-1b3d-4e5f-8a9b-0c1d2e3f4a5b")).unwrap();
        assert!(t.journal("11111111-1b3d-4e5f-8a9b-0c1d2e3f4a5b").is_err());
        assert!(t.journal("22222222-1b3d-4e5f-8a9b-0c1d2e3f4a5b").unwrap().is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A deckhand whose Rex isn't there: enough for what a journal alone decides.
    fn without_rex(name: &str) -> (Shared, PathBuf) {
        let home = std::env::temp_dir().join(format!("deckhand-{name}-{}", std::process::id()));
        let d = Arc::new(crate::Deckhand {
            socket: "unix:///nonexistent/rex.sock".into(),
            client: tokio::sync::Mutex::new(None),
            attached: tokio::sync::Mutex::new(HashSet::new()),
            tasks: Tasks::new(home.join(".yard/tasks"), vec!["scripted".into()]),
            repos: repos::Repos { work: home.join("work"), bundles: home.join(".yard/bundles") },
            last_request: std::sync::atomic::AtomicI64::new(0),
        });
        (d, home)
    }

    /// A new session doesn't attach the connection that made it, and Rex makes a window only for
    /// one attached to its session: the files window attaches first, then asks for the browser on
    /// the task's folder, beside the agent's window rather than in front of it.
    #[tokio::test]
    async fn the_files_window_attaches_before_it_asks_for_the_window() {
        let (d, _home) = without_rex("files-window");
        let rex = rex::testing::MockServer::start().await;
        rex.require_attach();
        rex.on("session.attach", |p| Ok(json!({"client_id": "c", "view": {"revision": 1, "session_id": p["session_id"]}})));
        rex.reply("session.new_window", json!({"window_id": "window:f", "block_ids": ["block:f"], "revision": 2}));
        let c = rex.client().await.unwrap();
        files_window(&d, &c, "session:t", "task-u", "/home/agent/work", "u").await;
        let asked: Vec<_> = rex.requests().into_iter().filter(|r| r.method.starts_with("session.")).collect();
        assert_eq!(asked.iter().map(|r| r.method.as_str()).collect::<Vec<_>>(), ["session.attach", "session.new_window"]);
        let w = &asked[1].payload;
        assert_eq!((&w["session_id"], &w["window_label"], &w["focus"]), (&json!("session:t"), &json!("files"), &json!(false)));
        assert_eq!(w["idempotency_key"], "task-u-files");
        let b = &w["layout"]["block"];
        assert_eq!((&b["flavor"], &b["options"]["working_dir"]), (&json!("com.superlogical.fs.browser"), &json!("/home/agent/work")));
        assert!(d.attached.lock().await.contains("session:t"), "so delivery's own attach, next, asks nothing more");
    }

    fn req(uid: &str) -> TaskReq {
        serde_json::from_value(json!({"id": "a", "uid": uid, "agent": "scripted", "prompt": "Do the thing."})).unwrap()
    }

    #[tokio::test]
    async fn a_journal_that_cant_be_read_is_never_delivered_and_the_task_is_over() {
        let (d, home) = without_rex("unreadable");
        let uid = "0f8e2a4c-1b3d-4e5f-8a9b-0c1d2e3f4a5b";
        std::fs::create_dir_all(&d.tasks.dir).unwrap();
        std::fs::write(d.tasks.path(uid), b"{ cut off").unwrap();
        let a = d.tasks.state(&d, uid, None).await.unwrap();
        assert_eq!(a.state, Said::Interrupted);
        assert!(a.message.as_deref().is_some_and(|m| m.contains("journal")), "{:?}", a.message);
        // Not typed again: the delivery answers what the journal says before it opens Rex.
        let a = d.tasks.deliver(&d, &req(uid)).await.map_err(|_| "refused").unwrap();
        assert_eq!(a.state, Said::Interrupted);
        let a = d.tasks.cancel(&d, uid).await.unwrap();
        assert_eq!(a.state, Said::Interrupted);
        assert_eq!(std::fs::read(d.tasks.path(uid)).unwrap(), b"{ cut off", "left as it was");
        // One that parses but isn't a journal: serde would quote what it found, which the agent
        // (the same uid) could have written. Only where it broke goes in the message.
        let quoted = format!(r#"{{"uid":"{uid}","state":"PROMPT-TEXT"}}"#);
        std::fs::write(d.tasks.path(uid), quoted).unwrap();
        let a = d.tasks.state(&d, uid, None).await.unwrap();
        assert_eq!(a.state, Said::Interrupted);
        assert!(a.message.as_deref().is_some_and(|m| m.starts_with("its journal can't be read") && !m.contains("PROMPT-TEXT")), "{:?}", a.message);
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn a_tasks_message_holds_nothing_read_off_its_terminal() {
        // A task's message is readable with `read`; a dialog's title, the screen's lines, the name
        // of what runs in front and the agent's status word are the terminal's, which is attach's.
        let secret = "SCREEN-TEXT";
        for input in [
            Input::Dialog { title: secret.into(), dismissable: false },
            Input::Dialog { title: secret.into(), dismissable: true },
            Input::SignIn,
            Input::Busy,
            Input::Draft,
            Input::Unknown,
        ] {
            let m = not_taking_input(&input, "t1");
            assert!(m.starts_with("the agent isn't taking input (") && !m.contains(secret), "{m}");
        }
        assert_eq!(
            not_taking_input(&Input::Dialog { title: secret.into(), dismissable: false }, "t1"),
            "the agent isn't taking input (a dialog); its screen is attach's to see (yard screen SANDBOX --task t1)"
        );
        for (fg, words) in [("", "nothing runs in its terminal"), ("bash", "a shell is in front"), ("-zsh", "a shell is in front"), (secret, "another program is in front")] {
            assert_eq!(in_front_words(fg), words);
        }
        let (said, why) = judge(&screen(Some("working"), Input::Busy, Some(secret)), "scripted", false, true, false);
        assert_eq!(said, Said::Interrupted);
        assert_eq!(why.as_deref(), Some("its agent isn't running (another program is in front)"));
        assert_eq!(state_words(Some(secret)), "with another status");
        assert_eq!(state_words(Some("idle")), "idle");
    }

    #[tokio::test]
    async fn a_cancel_whose_interrupt_is_owed_reads_as_canceled_and_is_never_delivered() {
        let (d, home) = without_rex("canceling");
        let uid = "0f8e2a4c-1b3d-4e5f-8a9b-0c1d2e3f4a5b";
        let j = Journal {
            uid: uid.into(),
            id: "a".into(),
            agent: "scripted".into(),
            state: Journaled::Canceling,
            session_id: Some("s1".into()),
            block_id: Some("b1".into()),
            cwd: None,
            rex: Some("r1".into()),
            typed_at: None,
            message: None,
            outcome: None,
            finished_at: None,
        };
        d.tasks.write(&j).unwrap();
        assert_eq!(d.tasks.state(&d, uid, None).await.unwrap().state, Said::Canceled);
        assert_eq!(d.tasks.deliver(&d, &req(uid)).await.map_err(|_| "refused").unwrap().state, Said::Canceled);
        assert_eq!(d.tasks.canceled_blocks(), HashSet::from(["b1".to_string()]), "its agent waiting doesn't stretch idle");
        // Asked again, the interrupt is tried again: that needs Rex, which isn't there.
        assert!(d.tasks.cancel(&d, uid).await.is_err());
        assert_eq!(d.tasks.journal(uid).unwrap().unwrap().state, Journaled::Canceling, "still owed");
        std::fs::remove_dir_all(home).unwrap();
    }

    fn screen(state: Option<&str>, input: Input, fg: Option<&str>) -> Look {
        Look { there: true, state: state.map(Into::into), updated: None, foreground: fg.map(Into::into), input, screen: 0 }
    }

    #[test]
    fn an_agent_gone_mid_turn_is_interrupted_whatever_its_last_screen_says() {
        let j = |l: &Look, fresh, working, stalled| judge(l, "scripted", fresh, working, stalled).0;
        // A shell in front: the spinner, the status left at working, a question, are the last
        // frame of an agent that's gone.
        for l in [
            screen(Some("working"), Input::Busy, Some("bash")),
            screen(None, Input::Busy, Some("bash")),
            screen(Some("blocked"), Input::Dialog { title: "Allow?".into(), dismissable: false }, Some("bash")),
            screen(Some("idle"), Input::Ready, Some("")),
        ] {
            assert_eq!(j(&l, false, true, false), Said::Interrupted, "{:?} {:?}", l.state, l.input);
        }
        // What it said in this turn before it went stands.
        assert_eq!(j(&screen(Some("done"), Input::Unknown, Some("bash")), true, true, false), Said::Done);
        assert_eq!(j(&screen(Some("error"), Input::Unknown, Some("bash")), true, true, false), Said::Failed);
        // Alive, or can't be told (gVisor): the status and the screen say.
        for fg in [Some("scripted"), None] {
            assert_eq!(j(&screen(Some("working"), Input::Busy, fg), false, false, false), Said::Working);
            assert_eq!(j(&screen(None, Input::Busy, fg), false, false, false), Said::Working);
            assert_eq!(j(&screen(Some("blocked"), Input::Unknown, fg), false, true, false), Said::Waiting);
            assert_eq!(j(&screen(Some("idle"), Input::Ready, fg), false, true, false), Said::Done);
            assert_eq!(j(&screen(Some("idle"), Input::Ready, fg), false, false, false), Said::Delivered);
        }
        // Busy and still for STALL, where Rex can't tell what runs: taken for gone.
        let (said, why) = judge(&screen(Some("working"), Input::Busy, None), "scripted", false, true, true);
        assert_eq!(said, Said::Interrupted);
        assert!(why.is_some_and(|w| w.contains("didn't move")));
        // A terminal gone is gone.
        let gone = Look { there: false, ..screen(Some("working"), Input::Busy, None) };
        assert_eq!(j(&gone, true, true, false), Said::Interrupted);
    }

    #[test]
    fn the_agent_is_known_by_its_process() {
        assert!(is_agent("claude", "claude") && is_agent("node", "claude") && is_agent("scripted", "scripted"));
        assert!(!is_agent("bash", "scripted") && !is_agent("node", "scripted") && !is_agent("", "claude"));
    }

    fn journal(uid: &str, state: Journaled) -> Journal {
        Journal {
            uid: uid.into(),
            id: "a".into(),
            agent: "scripted".into(),
            state,
            session_id: Some(format!("s-{uid}")),
            block_id: Some("b1".into()),
            cwd: None,
            rex: Some("r1".into()),
            typed_at: None,
            message: None,
            outcome: None,
            finished_at: None,
        }
    }

    #[test]
    fn only_a_task_thats_over_has_a_session_that_may_be_closed() {
        let booted: jiff::Timestamp = "2026-12-18T00:00:00Z".parse().unwrap();
        let at: jiff::Timestamp = "2026-12-17T23:00:00Z".parse().unwrap();
        let uid = "0f8e2a4c-1b3d-4e5f-8a9b-0c1d2e3f4a5b";
        // Not over, or perhaps not: never closed.
        for state in [Journaled::Created, Journaled::Typing, Journaled::Canceling, Journaled::Delivered] {
            assert_eq!(finished(&journal(uid, state), "r1", booted), None, "{state:?}");
        }
        // Over, and when.
        for state in [Journaled::Interrupted, Journaled::Canceled] {
            let j = Journal { finished_at: Some(at), ..journal(uid, state) };
            assert_eq!(finished(&j, "r1", booted), Some(at), "{state:?}");
        }
        let done = Journal { outcome: Some(Said::Done), finished_at: Some(at), ..journal(uid, Journaled::Delivered) };
        assert_eq!(finished(&done, "r1", booted), Some(at));
        // From before deckhand kept the time: the oldest there is.
        assert_eq!(finished(&journal(uid, Journaled::Canceled), "r1", booted), Some(jiff::Timestamp::UNIX_EPOCH));
        // Delivered under an earlier boot, and not carried by the settle: over when this one began.
        assert_eq!(finished(&journal(uid, Journaled::Delivered), "r2", booted), Some(booted));
        // A canceled one's interrupt is still owed, whatever the boot.
        assert_eq!(finished(&journal(uid, Journaled::Canceling), "r2", booted), None);
    }

    #[test]
    fn a_session_quiet_for_less_than_an_hour_stays() {
        let t = |s: &str| s.parse::<jiff::Timestamp>().unwrap();
        let k = |uid: &str, at: &str| Kept { uid: uid.into(), session_id: format!("s-{uid}"), quiet_since: t(at) };
        let kept = vec![k("a", "2026-12-17T22:00:00Z"), k("b", "2026-12-17T23:30:00Z")];
        assert_eq!(stale(kept, t("2026-12-17T23:00:00Z")), vec![k("a", "2026-12-17T22:00:00Z")]);
    }

    #[tokio::test]
    async fn an_outcome_is_kept_with_its_time_and_said_again_without_rex() {
        let (d, home) = without_rex("outcome");
        let uid = "0f8e2a4c-1b3d-4e5f-8a9b-0c1d2e3f4a5b";
        let delivered = journal(uid, Journaled::Delivered);
        d.tasks.write(&delivered).unwrap();
        assert_eq!(d.tasks.journal(uid).unwrap().unwrap().finished_at, None, "not over yet");
        d.tasks.keep_outcome(&delivered, Said::Done, None).await;
        let j = d.tasks.journal(uid).unwrap().unwrap();
        assert_eq!((j.state, j.outcome), (Journaled::Delivered, Some(Said::Done)));
        let at = j.finished_at.expect("when it was over");
        // Said again with no look at a terminal (this deckhand has no Rex), and the time kept.
        assert_eq!(d.tasks.state(&d, uid, None).await.unwrap().state, Said::Done);
        d.tasks.keep_outcome(&delivered, Said::Failed, None).await;
        let j = d.tasks.journal(uid).unwrap().unwrap();
        assert_eq!((j.outcome, j.finished_at), (Some(Said::Done), Some(at)), "the first outcome stands");
        std::fs::remove_dir_all(home).unwrap();
    }

    #[tokio::test]
    async fn an_outcome_never_writes_over_a_cancel_or_a_carried_task() {
        let (d, home) = without_rex("outcome-cancel");
        let uid = "0f8e2a4c-1b3d-4e5f-8a9b-0c1d2e3f4a5b";
        let seen = journal(uid, Journaled::Delivered);
        d.tasks.write(&journal(uid, Journaled::Canceling)).unwrap();
        d.tasks.keep_outcome(&seen, Said::Done, None).await;
        let j = d.tasks.journal(uid).unwrap().unwrap();
        assert_eq!((j.state, j.outcome, j.finished_at), (Journaled::Canceling, None, None), "its interrupt is owed: not over");
        // Carried into another boot of Rex meanwhile: what was seen before isn't its outcome.
        d.tasks.write(&Journal { rex: Some("r2".into()), ..journal(uid, Journaled::Delivered) }).unwrap();
        d.tasks.keep_outcome(&seen, Said::Interrupted, None).await;
        assert_eq!(d.tasks.journal(uid).unwrap().unwrap().outcome, None);
        // A cancel that finishes says when.
        d.tasks.write(&journal(uid, Journaled::Canceled)).unwrap();
        assert!(d.tasks.journal(uid).unwrap().unwrap().finished_at.is_some());
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn the_agent_is_in_front_while_a_program_of_its_own_is() {
        let p = |pid: i64, name: &str| json!({"pid": pid, "name": name});
        let v = |fg: Value, child: Value, ancestors: Vec<Value>| json!({"foreground": fg, "child": child, "ancestors": ancestors});
        // runc: the agent in front.
        assert_eq!(front_for(&v(p(20, "scripted"), p(10, "bash"), vec![p(10, "bash")]), "scripted").as_deref(), Some("scripted"));
        // A tool, a pager or an editor of its own in front: still the agent.
        assert_eq!(front_for(&v(p(30, "sleep"), p(10, "bash"), vec![p(20, "scripted"), p(10, "bash")]), "scripted").as_deref(), Some("scripted"));
        assert_eq!(front_for(&v(p(30, "bash"), p(10, "bash"), vec![p(20, "node"), p(10, "bash")]), "claude").as_deref(), Some("claude"));
        // The agent gone: the shell it ran under is in front, with nothing between.
        assert_eq!(front_for(&v(p(10, "bash"), p(10, "bash"), vec![]), "scripted").as_deref(), Some("bash"));
        // Something else, with the agent nowhere above it.
        assert_eq!(front_for(&v(p(30, "vim"), p(10, "bash"), vec![p(10, "bash")]), "scripted").as_deref(), Some("vim"));
        // What's between not listed (more than 16, or one exited): can't be told.
        assert_eq!(front_for(&v(p(30, "sleep"), p(10, "bash"), vec![]), "scripted"), None);
        // gVisor: no foreground, the terminal's own program only.
        assert_eq!(front_for(&json!({"child": p(10, "scripted")}), "scripted").as_deref(), Some("scripted"));
        assert_eq!(front_for(&json!({"child": p(10, "bash")}), "scripted"), None);
    }
}
