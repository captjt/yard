//! Following a sandbox or a task until it gets where it's going, as the API means a client to:
//! take a cursor, read the thing, then long-poll events from the cursor and read it again when
//! one is about it. A 410 takes a fresh cursor and reads again. While it's queued, the poll is
//! short, since a place moving up in line has no event of its own.

use std::time::{Duration, Instant};

use reqwest::Method;
use serde_json::Value;
use yard_types::{Phase, Sandbox, SandboxName, Task, TaskId, TaskPhase, Time};

use crate::{
    api::{Api, Got},
    fail::{Fail, R, exit},
    out::{Out, Style, took},
};

/// How long the API may stay unreachable while something is followed before yard gives up.
const PATIENCE: Duration = Duration::from_secs(120);

/// A cursor from now: a poll with no cursor and no wait answers one at once.
async fn cursor_now(api: &Api) -> R<String> {
    let got: Got<Value> = api.json(api.get("/v1/events").query(&[("wait", "0")])).await?;
    got.value["cursor"].as_str().map(str::to_string).ok_or_else(|| Fail::new("the API's event page has no cursor"))
}

/// Waits up to `wait` seconds for an event that `about` picks. Moves the cursor on. A cursor
/// that expired is replaced with one from now, and counts as news: read again.
async fn news(api: &Api, cursor: &mut String, wait: u64, about: &dyn Fn(&Value) -> bool) -> R<bool> {
    let page: R<Got<Value>> = api.json(api.get("/v1/events").query(&[("cursor", cursor.as_str()), ("wait", &wait.to_string())])).await;
    match page {
        Ok(p) => {
            if let Some(c) = p.value["cursor"].as_str() {
                *cursor = c.to_string();
            }
            Ok(p.value["events"].as_array().is_some_and(|es| es.iter().any(about)))
        }
        Err(e) if e.is("cursor_expired") => {
            *cursor = cursor_now(api).await?;
            Ok(true)
        }
        Err(e) => Err(e),
    }
}

/// Whether a failure is worth waiting out: the API unreachable, or saying it can't answer now.
fn passing(e: &Fail) -> bool {
    e.api.is_none() || e.is("unavailable") || e.status().is_some_and(|s| s == 502 || s == 503 || s == 504)
}

/// Keeps a follow going through an API that's down for a while.
struct Patience {
    since: Option<Instant>,
    said: bool,
}

impl Patience {
    fn new() -> Self {
        Patience { since: None, said: false }
    }

    /// `Ok` to try again after a pause; the failure itself once it's gone on too long.
    async fn bear(&mut self, out: &Out, e: Fail, gave_up: &dyn Fn() -> String) -> R<()> {
        if !passing(&e) {
            return Err(e);
        }
        let since = *self.since.get_or_insert_with(Instant::now);
        if since.elapsed() > PATIENCE {
            return Err(Fail::new(format!("{e}; gave up waiting. {}", gave_up())).exit(exit::GAVE_UP));
        }
        if !self.said {
            out.progress(out.paint_err(&format!("yard: {e}; trying again"), Style::Quiet));
            self.said = true;
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
        Ok(())
    }

    fn ok(&mut self) {
        self.since = None;
        self.said = false;
    }
}

fn past(deadline: Option<Instant>) -> bool {
    deadline.is_some_and(|d| Instant::now() >= d)
}

/// How long to poll for: short while queued, and never past the deadline.
fn poll_secs(queued: bool, deadline: Option<Instant>) -> u64 {
    let want = if queued { 5 } else { 25 };
    match deadline {
        Some(d) => d.saturating_duration_since(Instant::now()).as_secs().clamp(1, want),
        None => want,
    }
}

/// What `up` and `run` wait a sandbox for.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Until {
    /// `ready`.
    Ready,
    /// Out of the queue: `starting` or `ready` (the repos route waits for the rest).
    Placed,
}

/// Follows a sandbox until it's `until`, printing each phase it passes through once.
/// Ctrl-C from now on. One pressed while nothing is waiting for it is kept for the next wait,
/// not lost (and, once yard watches for it, it no longer stops yard by itself).
pub fn interrupts() -> R<tokio::signal::unix::Signal> {
    use tokio::signal::unix::{SignalKind, signal};
    signal(SignalKind::interrupt()).map_err(|e| Fail::new(format!("can't watch for Ctrl-C: {e}")))
}

/// Waits for sandbox `name` to be `until`, printing each phase (and place in line) once.
/// `queued` says, on each line in the queue, what waits on it.
pub async fn sandbox(api: &Api, out: &Out, name: &SandboxName, until: Until, deadline: Option<Instant>, queued: Option<&str>) -> R<Got<Sandbox>> {
    let t0 = Instant::now();
    let mut cursor = cursor_now(api).await?;
    let mut last: Option<(Phase, Option<u32>)> = None;
    let mut patience = Patience::new();
    let gave_up = || format!("{name} carries on: yard get {name}");
    loop {
        let got: Got<Sandbox> = match api.json(api.get(&format!("/v1/sandboxes/{name}"))).await {
            Ok(g) => g,
            Err(e) => {
                patience.bear(out, e, &gave_up).await?;
                continue;
            }
        };
        patience.ok();
        let s = &got.value;
        if last != Some((s.phase, s.position)) {
            last = Some((s.phase, s.position));
            let mut line = format!("{name}: {}", out.paint_err(s.phase.as_str(), crate::out::phase_style(s.phase)));
            if let Some(p) = s.position {
                line.push_str(&format!(" (position {p} in line for {})", s.template));
            }
            if let (Phase::Queued, Some(why)) = (s.phase, queued) {
                line.push_str(&format!(": {why}"));
            }
            if s.phase == Phase::Ready {
                line.push_str(&format!(" in {}", took(t0.elapsed())));
            }
            out.progress(line);
        }
        match s.phase {
            Phase::Ready => return Ok(got),
            Phase::Starting if until == Until::Placed => return Ok(got),
            Phase::Failed => {
                let why = [s.reason.as_deref(), s.message.as_deref()].into_iter().flatten().collect::<Vec<_>>().join(": ");
                return Err(Fail::new(format!("{name} failed: {why}. Try again with: yard resume {name}")).exit(exit::FAILED));
            }
            Phase::Deleted => return Err(Fail::new(format!("{name} was deleted while yard waited")).exit(exit::FAILED)),
            Phase::Paused | Phase::Released => return Err(Fail::new(format!("{name} is {} and won't come up by itself: yard resume {name}", s.phase)).exit(exit::FAILED)),
            Phase::Queued | Phase::Starting => {}
        }
        if past(deadline) {
            return Err(Fail::new(format!("gave up waiting: {name} is still {}. {}", s.phase, gave_up())).exit(exit::GAVE_UP));
        }
        let wait = poll_secs(s.phase == Phase::Queued, deadline);
        let about = |e: &Value| e["sandbox"].as_str() == Some(name.as_str());
        if let Err(e) = news(api, &mut cursor, wait, &about).await {
            patience.bear(out, e, &gave_up).await?;
        }
    }
}

/// The exit code a finished task ends `yard run` with.
pub fn task_exit(p: TaskPhase) -> i32 {
    match p {
        TaskPhase::Done => exit::OK,
        TaskPhase::Canceled => exit::CANCELED,
        _ => exit::FAILED,
    }
}

/// When a task ended: `finished_at`, else when it took its last phase.
pub fn ended_at(t: &Task) -> Time {
    t.finished_at.unwrap_or(t.phase_at)
}

/// What a task is doing, in a line. How long a done one took is the task's own record, from when
/// it was made to when it ended, whenever it's followed.
pub fn task_line(out: &Out, t: &Task) -> String {
    let id = &t.id;
    let phase = out.paint_err(t.phase.as_str(), crate::out::task_style(t.phase));
    let why = [t.reason.as_deref(), t.message.as_deref()].into_iter().flatten().collect::<Vec<_>>().join(": ");
    match t.phase {
        TaskPhase::Queued => match t.position {
            Some(p) => format!("{id}: {phase} (sandbox {} is position {p} in line)", t.sandbox),
            None => format!("{id}: {phase} (sandbox {} is in line)", t.sandbox),
        },
        TaskPhase::Starting => {
            let line = match t.sandbox_phase {
                Some(Phase::Paused) => format!("{id}: {phase} (sandbox {} is paused: it goes on after yard resume {})", t.sandbox, t.sandbox),
                Some(p) => format!("{id}: {phase} (sandbox {} is {p})", t.sandbox),
                None => format!("{id}: {phase}"),
            };
            // Why it isn't delivered yet, when its sandbox says: a delivery refused and asked again,
            // an agent not taking input.
            match &t.message {
                Some(m) => format!("{line}: {m}"),
                None => line,
            }
        }
        TaskPhase::Delivered => format!("{id}: {phase} to {} in {}", t.agent, t.sandbox),
        TaskPhase::Working => format!("{id}: {phase}"),
        TaskPhase::Waiting => format!("{id}: {phase} on a person (see it: yard screen {} --task {id})", t.sandbox),
        TaskPhase::Done => format!("{id}: {phase} in {}", took(ended_at(t).0.duration_since(t.created_at.0).unsigned_abs())),
        TaskPhase::Failed | TaskPhase::Canceled if !why.is_empty() => format!("{id}: {phase}: {why}"),
        TaskPhase::Failed | TaskPhase::Canceled => format!("{id}: {phase}"),
    }
}

/// A task as a follow sees it: when this changes, it prints a line.
type Shown = (TaskPhase, Option<u32>, Option<Phase>, Option<String>);

/// What a follow prints a line for: each phase once; within `starting`, a pause of its sandbox,
/// and each new word on why it isn't delivered yet.
fn shown(t: &Task) -> Shown {
    let starting = t.phase == TaskPhase::Starting;
    let paused = if starting && t.sandbox_phase == Some(Phase::Paused) { t.sandbox_phase } else { None };
    (t.phase, t.position, paused, if starting { t.message.clone() } else { None })
}

/// Follows a task to its end, printing a line as [`shown`] says. Answers the task as it ended.
pub async fn task(api: &Api, out: &Out, id: &TaskId, deadline: Option<Instant>) -> R<Got<Task>> {
    let mut first = true;
    let mut cursor = cursor_now(api).await?;
    let mut last: Option<Shown> = None;
    let mut patience = Patience::new();
    let gave_up = || format!("{id} carries on: yard task {id} --follow");
    loop {
        let got: Got<Task> = match api.json(api.request(Method::GET, &format!("/v1/tasks/{id}"))).await {
            Ok(g) => g,
            Err(e) => {
                patience.bear(out, e, &gave_up).await?;
                continue;
            }
        };
        patience.ok();
        let t = &got.value;
        let now = Some(shown(t));
        if last != now {
            last = now;
            let mut line = task_line(out, t);
            // Ended before this follow began: it says when.
            if first && t.phase.is_finished() {
                line.push_str(&format!(" ({} ago)", crate::out::ago(ended_at(t))));
            }
            out.progress(line);
        }
        first = false;
        if t.phase.is_finished() {
            return Ok(got);
        }
        if past(deadline) {
            return Err(Fail::new(format!("gave up waiting: {id} is still {}. {}", t.phase, gave_up())).exit(exit::GAVE_UP));
        }
        let wait = poll_secs(t.phase == TaskPhase::Queued, deadline);
        let sandbox = t.sandbox.to_string();
        let about = |e: &Value| e["task"].as_str() == Some(id.as_str()) || e["sandbox"].as_str() == Some(sandbox.as_str());
        if let Err(e) = news(api, &mut cursor, wait, &about).await {
            patience.bear(out, e, &gave_up).await?;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::out::Format;

    fn task(phase: &str, sandbox_phase: Option<&str>, message: Option<&str>) -> Task {
        serde_json::from_value(serde_json::json!({
            "id": "t1", "uid": "u", "sandbox": "sb1", "sandbox_uid": "su", "agent": "claude", "prompt": "Say hello.",
            "phase": phase, "sandbox_phase": sandbox_phase, "message": message,
            "created_at": "2026-12-18T00:00:00Z", "phase_at": "2026-12-18T00:00:00Z",
        }))
        .unwrap()
    }

    #[test]
    fn a_starting_task_says_why_it_isnt_delivered_and_says_it_again_when_that_changes() {
        let out = Out::new(Format::Table);
        let why = "not delivered yet, and asked again: deckhand answered 502 Bad Gateway";
        let line = task_line(&out, &task("starting", Some("ready"), Some(why)));
        assert!(line.starts_with("t1: ") && line.contains("starting") && line.ends_with(&format!("(sandbox sb1 is ready): {why}")), "{line}");
        let line = task_line(&out, &task("starting", Some("ready"), None));
        assert!(line.ends_with("(sandbox sb1 is ready)"), "{line}");

        // A new word is a new line; the sandbox going from starting to ready isn't.
        assert_ne!(shown(&task("starting", Some("ready"), None)), shown(&task("starting", Some("ready"), Some(why))));
        assert_ne!(shown(&task("starting", Some("ready"), Some(why))), shown(&task("starting", Some("ready"), Some("the agent isn't taking input"))));
        assert_eq!(shown(&task("starting", Some("starting"), None)), shown(&task("starting", Some("ready"), None)));
        assert_ne!(shown(&task("starting", Some("ready"), None)), shown(&task("starting", Some("paused"), None)));
        // Past starting, the message isn't what moves a follow: its phase is.
        assert_eq!(shown(&task("working", None, None)), shown(&task("working", None, Some("anything"))));
    }

    #[test]
    fn how_long_a_done_task_took_is_its_own_record_not_how_long_it_was_followed() {
        let out = Out::new(Format::Table);
        let mut t = task("done", None, None);
        t.finished_at = Some(Time("2026-12-18T00:00:07.5Z".parse().unwrap()));
        assert_eq!(task_line(&out, &t), "t1: done in 7.5s");
        // Without finished_at, when it took its last phase.
        t.finished_at = None;
        t.phase_at = Time("2026-12-18T00:02:03Z".parse().unwrap());
        assert_eq!(task_line(&out, &t), "t1: done in 2m03s");
    }
}
