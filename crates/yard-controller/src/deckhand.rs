//! The controller's calls to a sandbox's deckhand, at its pod's address.
//!
//! deckhand's answers are input, not truth: the agent runs as the same user on the same volume,
//! and can write deckhand's journal, or answer on its port. So every answer is read within a size
//! cap and a time limit, checked for shape, and taken only for the task the controller asked
//! about: an answer naming another task is refused. A task's outcome is the sandbox's own word.

use std::time::Duration as StdDuration;

use serde::{Deserialize, Serialize};
use serde_json::json;
use yard_types::{AgentName, GitRef, RepoName, TaskId, TemplateIdle};

use crate::{ctl::Ctl, objects::DECKHAND_PORT};

/// The most of an answer read: what deckhand says about one task or its activity is small.
const ANSWER_LIMIT: usize = 64 * 1024;
/// A message from deckhand is cut to this, and to one line of printable text.
const MESSAGE_LIMIT: usize = 512;

/// What deckhand says a task is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    /// It has no record of typing the prompt: deliver it.
    Undelivered,
    /// It's typing the prompt now.
    Delivering,
    /// The prompt is typed; the agent hasn't been seen working yet.
    Delivered,
    Working,
    /// The agent waits on a person.
    Waiting,
    /// The agent was seen working, then back at an empty prompt (or it said it's done), in this
    /// boot of Rex.
    Done,
    /// The agent stopped with an error.
    Failed,
    /// Cut off: a new boot of Rex, an agent that's gone, or typing that was cut short.
    Interrupted,
    Canceled,
    /// The agent isn't taking input (a dialog, a sign-in): try again later.
    NotReady,
    /// The task's ref isn't a branch of its repository.
    UnknownRef,
    /// Its sandbox's Rex has as many sessions as it allows, none a finished task's.
    Full,
    /// Rex refused its session for a reason asking again won't change.
    Undeliverable,
}

impl State {
    pub fn as_str(self) -> &'static str {
        match self {
            State::Undelivered => "undelivered",
            State::Delivering => "delivering",
            State::Delivered => "delivered",
            State::Working => "working",
            State::Waiting => "waiting",
            State::Done => "done",
            State::Failed => "failed",
            State::Interrupted => "interrupted",
            State::Canceled => "canceled",
            State::NotReady => "not_ready",
            State::UnknownRef => "unknown_ref",
            State::Full => "full",
            State::Undeliverable => "undeliverable",
        }
    }
}

/// One task as deckhand sees it.
#[derive(Debug, Clone, Deserialize)]
pub struct Seen {
    pub uid: String,
    pub state: State,
    #[serde(default)]
    pub message: Option<String>,
    #[serde(default)]
    pub session: Option<String>,
    #[serde(default)]
    pub pane: Option<String>,
}

impl Seen {
    /// Its message, made safe to keep: one printable line, cut short.
    pub fn message(&self) -> Option<String> {
        self.message.as_deref().map(|m| {
            let line: String = m.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
            let line = line.trim();
            match line.char_indices().nth(MESSAGE_LIMIT) {
                Some((i, _)) => format!("{}…", &line[..i]),
                None => line.to_string(),
            }
        })
    }

    /// A Rex ID as deckhand gave it, or nothing when it isn't one.
    fn id(v: &Option<String>) -> Option<String> {
        v.as_deref().filter(|s| !s.is_empty() && s.len() <= 128 && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | ':' | '.'))).map(str::to_string)
    }

    pub fn session(&self) -> Option<String> {
        Self::id(&self.session)
    }

    pub fn pane(&self) -> Option<String> {
        Self::id(&self.pane)
    }
}

/// What the controller hands deckhand to deliver: never anything of another task's.
#[derive(Debug, Clone, Serialize)]
pub struct Delivery {
    pub id: TaskId,
    pub uid: String,
    pub agent: AgentName,
    pub prompt: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repo: Option<RepoName>,
    #[serde(rename = "ref", skip_serializing_if = "Option::is_none")]
    pub git_ref: Option<GitRef>,
}

/// The header that says which sandbox a call is for: its uid. deckhand refuses a call for another
/// sandbox (421), so one that reaches the wrong pod, at an address since given to another, does
/// nothing there.
pub const SANDBOX_HEADER: &str = "x-yard-sandbox";

/// Where a sandbox's deckhand is: its pod's address, and the sandbox it must be.
#[derive(Debug, Clone)]
pub struct At {
    pub ip: String,
    pub sandbox: String,
}

impl At {
    fn url(&self, path: &str) -> String {
        format!("http://{}:{DECKHAND_PORT}{path}", self.ip)
    }
}

/// `k=v&…`, each value percent-encoded.
fn query(pairs: &[(&str, String)]) -> String {
    let enc = |s: &str| s.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-._~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect::<String>();
    pairs.iter().map(|(k, v)| format!("{k}={}", enc(v))).collect::<Vec<_>>().join("&")
}

/// Reads an answer's body, refusing one over the cap.
async fn body(mut r: reqwest::Response) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    while let Some(chunk) = r.chunk().await.map_err(|e| format!("its answer broke off: {e}"))? {
        if out.len() + chunk.len() > ANSWER_LIMIT {
            return Err(format!("its answer is over {ANSWER_LIMIT} bytes"));
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

/// An answer about the task with `uid`, from any status deckhand uses for one (200, and 409 or
/// 422 for a delivery it can't make).
async fn seen(r: Result<reqwest::Response, reqwest::Error>, uid: &str) -> Result<Seen, String> {
    let r = r.map_err(|e| format!("deckhand didn't answer: {e}"))?;
    let status = r.status();
    let bytes = body(r).await?;
    if !matches!(status.as_u16(), 200 | 409 | 422) {
        // The status goes on the task while the controller asks again; what deckhand said, to the
        // log. A task's message is readable with `read`, and deckhand's own words for a failure
        // can carry what Rex or git said about the sandbox's files.
        let why = serde_json::from_slice::<serde_json::Value>(&bytes).ok().and_then(|v| v["error"].as_str().map(str::to_string));
        crate::ctl::log("deckhand refused", json!({"task_uid": uid, "status": status.as_u16(), "error": why}));
        return Err(format!("deckhand answered {status}"));
    }
    let s: Seen = serde_json::from_slice(&bytes).map_err(|e| format!("deckhand's answer isn't one: {e}"))?;
    if s.uid != uid {
        return Err("deckhand answered about another task".into());
    }
    Ok(s)
}

/// Delivers a task, once per uid: deckhand's journal makes a retry safe.
pub async fn deliver(ctl: &Ctl, at: &At, d: &Delivery) -> Result<Seen, String> {
    // deckhand waits up to 90 s for the agent to take input, then types and watches it start.
    let r = ctl
        .http
        .post(at.url("/v1/tasks"))
        .header(SANDBOX_HEADER, &at.sandbox)
        .header("content-type", "application/json")
        .body(serde_json::to_vec(d).expect("JSON"))
        .timeout(StdDuration::from_secs(150))
        .send()
        .await;
    seen(r, &d.uid).await
}

/// The task as deckhand sees it. With `after`, waits up to `wait` for it to be something else;
/// with `settle`, waits up to that long for an agent from before a restart to come back. `seen`
/// is the furthest the controller saw the agent go in this pod (`working`): a deckhand that
/// restarted meanwhile picks up from there.
pub async fn look(ctl: &Ctl, at: &At, uid: &str, after: Option<State>, wait: StdDuration, settle: Option<StdDuration>, furthest: Option<State>) -> Result<Seen, String> {
    let mut query = vec![("wait", format!("{}s", wait.as_secs()))];
    if let Some(a) = after {
        query.push(("after", a.as_str().to_string()));
    }
    if let Some(s) = furthest {
        query.push(("seen", s.as_str().to_string()));
    }
    if let Some(s) = settle {
        query.push(("settle", format!("{}s", s.as_secs())));
    }
    let limit = wait + settle.unwrap_or_default() + StdDuration::from_secs(10);
    let r = ctl.http.get(at.url(&format!("/v1/tasks/{uid}?{}", self::query(&query)))).header(SANDBOX_HEADER, &at.sandbox).timeout(limit).send().await;
    seen(r, uid).await
}

/// Interrupts the task's agent, with the keys a person would press, and marks it canceled.
/// deckhand waits up to 30 s for an agent from an earlier pod to come back before it interrupts
/// it, so an interrupt left pending at a pause needs `limit` past that.
pub async fn cancel(ctl: &Ctl, at: &At, uid: &str, limit: StdDuration) -> Result<Seen, String> {
    let r = ctl.http.delete(at.url(&format!("/v1/tasks/{uid}"))).header(SANDBOX_HEADER, &at.sandbox).timeout(limit).send().await;
    seen(r, uid).await
}

/// deckhand's `GET /v1/activity`.
#[derive(Debug, Deserialize)]
pub struct Activity {
    pub busy: bool,
    #[serde(default)]
    pub last_activity: Option<jiff::Timestamp>,
    /// An agent is waiting on a person.
    #[serde(default)]
    pub waiting: bool,
}

/// Whether anything is going on in the pod: deckhand's own view, and each probe's, asked from
/// inside the pod.
pub async fn activity(ctl: &Ctl, at: &At, idle: &TemplateIdle) -> Result<Activity, String> {
    let mut query: Vec<(&str, String)> = idle.ignore_clients.iter().map(|c| ("ignore_client", c.clone())).collect();
    query.extend(idle.probes.iter().map(|p| ("probe", format!("{}{}", p.port, p.path))));
    let r = ctl
        .http
        .get(at.url(&format!("/v1/activity?{}", self::query(&query))))
        .header(SANDBOX_HEADER, &at.sandbox)
        .timeout(StdDuration::from_secs(20))
        .send()
        .await
        .map_err(|e| e.to_string())?;
    let status = r.status();
    let bytes = body(r).await?;
    if !status.is_success() {
        return Err(format!("deckhand answered {status}"));
    }
    serde_json::from_slice(&bytes).map_err(|e| e.to_string())
}

/// For logs: what was asked.
pub fn describe(d: &Delivery) -> serde_json::Value {
    json!({"task": d.id, "uid": d.uid, "agent": d.agent, "repo": d.repo, "ref": d.git_ref})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_message_is_one_short_printable_line_and_ids_are_ids() {
        let s: Seen =
            serde_json::from_value(json!({"uid": "u", "state": "failed", "message": format!("a\nb\u{1b}[31m{}", "x".repeat(2000)), "session": "s-1", "pane": "bad id; rm"}))
                .unwrap();
        let m = s.message().unwrap();
        assert!(!m.chars().any(char::is_control));
        assert!(m.chars().count() <= MESSAGE_LIMIT + 1);
        assert_eq!(s.session().as_deref(), Some("s-1"));
        assert_eq!(s.pane(), None);
    }

    #[test]
    fn query_values_are_encoded() {
        assert_eq!(query(&[("probe", "7400/idle?x=1".into()), ("ignore_client", "a b&c".into())]), "probe=7400%2Fidle%3Fx%3D1&ignore_client=a%20b%26c");
    }

    #[test]
    fn a_state_it_doesnt_know_is_refused() {
        assert!(serde_json::from_value::<Seen>(json!({"uid": "u", "state": "finished"})).is_err());
    }

    #[tokio::test]
    async fn what_deckhand_said_of_a_failure_stays_off_the_task() {
        // Its words can carry what git or Rex said about the sandbox's files; a task's message is
        // readable with `read`.
        let r = http::Response::builder().status(502).body(r#"{"error": "git -C /home/agent/work/demo: fatal: secret.txt"}"#).unwrap();
        let e = seen(Ok(reqwest::Response::from(r)), "u").await.err().unwrap();
        assert_eq!(e, "deckhand answered 502 Bad Gateway");
    }
}
