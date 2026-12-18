//! The event stream (`GET /v1/events`), and the scopes a token can hold.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{Cursor, Phase, Revision, SandboxName, TaskId, TaskPhase, Time, ValidationError, VolumeState};

/// The longest a poll of `GET /v1/events` waits for an event, in seconds. A longer `wait` is
/// taken as this.
pub const MAX_WAIT_SECS: u64 = 30;
/// The least time events are kept, in seconds. A cursor older than what's kept answers 410.
pub const MIN_EVENT_RETENTION_SECS: u64 = 600;

/// What happened to a sandbox.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SandboxEventType {
    /// Made, or resumed, and waiting for admission.
    Queued,
    /// A pod is starting: made and admitted, a place came free, or a pod died and another starts.
    Starting,
    /// Its pod is up, and Rex answers.
    Ready,
    /// Its pod went, by a request or for idle; its volume and place stay.
    Paused,
    /// A resume, or a connection that woke it. `phase` says whether it's `starting` or `queued`.
    Resumed,
    /// It gave up its place, by a request or after `release_after`; its volume stays.
    Released,
    /// It's gone, with its volume: by a request, after its `ttl`, or outside the API.
    Deleted,
    /// It couldn't start, or wasn't ready within `start_timeout`.
    Failed,
    /// Its annotations or a file changed: `revision` is the new one.
    Updated,
}

/// One event about a sandbox.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SandboxEvent {
    /// Its place in the stream: rises by one with each event of the tenant's.
    pub seq: u64,
    /// When it happened.
    pub at: Time,
    /// What happened.
    #[serde(rename = "type")]
    pub kind: SandboxEventType,
    /// The sandbox's name.
    pub sandbox: SandboxName,
    /// The sandbox's uid: which incarnation of the name it's about.
    pub uid: String,
    /// Its phase after the event.
    pub phase: Phase,
    /// Its generation after the event: raised each time a pod starts for it.
    pub generation: u64,
    /// What has become of its volume, after the event.
    pub volume: VolumeState,
    /// Its revision after the event.
    pub revision: Revision,
    /// In `queued`: its place in its template's queue, from 1.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub position: Option<u32>,
    /// Why, as the sandbox's `reason` says it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// One event about a task: it moved to `phase`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TaskEvent {
    /// Its place in the stream, shared with the tenant's sandbox events.
    pub seq: u64,
    /// When it happened.
    pub at: Time,
    /// The phase it moved to.
    #[serde(rename = "type")]
    pub kind: TaskPhase,
    /// The task's ID.
    pub task: TaskId,
    /// The task's uid: which incarnation of the ID it's about.
    pub uid: String,
    /// The sandbox it runs in.
    pub sandbox: SandboxName,
    /// In `queued`: its sandbox's place in its template's queue, from 1.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub position: Option<u32>,
    /// Why, as the task's `reason` says it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// An event: `object` says whether it's about a sandbox or a task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "object", rename_all = "snake_case")]
pub enum Event {
    /// About a sandbox: `"object": "sandbox"`.
    Sandbox(SandboxEvent),
    /// About a task: `"object": "task"`.
    Task(TaskEvent),
}

impl Event {
    /// Its place in the stream.
    pub fn seq(&self) -> u64 {
        match self {
            Event::Sandbox(e) => e.seq,
            Event::Task(e) => e.seq,
        }
    }

    /// The sandbox it's about, or the task's sandbox.
    pub fn sandbox(&self) -> &SandboxName {
        match self {
            Event::Sandbox(e) => &e.sandbox,
            Event::Task(e) => &e.sandbox,
        }
    }
}

/// `GET /v1/events`: the events after the cursor given, oldest first, and the cursor to give
/// next. A poll that found nothing answers the cursor it was given.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct EventPage {
    /// The events, oldest first.
    pub events: Vec<Event>,
    /// The cursor to give the next poll.
    pub cursor: Cursor,
}

/// What a token may do. Each route needs one; none implies another.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    /// Read templates, sandboxes, tasks and events.
    Read,
    /// Make, pause, resume, change and delete sandboxes; put repositories in; tasks and their
    /// bundles.
    Manage,
    /// The gateway's routes into a sandbox, which give full control of its Rex.
    Attach,
}

impl Scope {
    /// Its name on the wire: `read`, `manage` or `attach`.
    pub fn as_str(self) -> &'static str {
        match self {
            Scope::Read => "read",
            Scope::Manage => "manage",
            Scope::Attach => "attach",
        }
    }
}

/// `wait=` on `GET /v1/events`: whole seconds, at most [`MAX_WAIT_SECS`] (more is taken as that).
pub fn parse_wait(s: &str) -> Result<u64, ValidationError> {
    let n: u64 = s.parse().map_err(|_| ValidationError::new("wait", "must be whole seconds"))?;
    Ok(n.min(MAX_WAIT_SECS))
}

/// The revision an `If-Match` header names: as it is, or in quotes as an ETag.
pub fn parse_if_match(header: &str) -> Result<Revision, ValidationError> {
    let h = header.trim();
    let h = h.strip_prefix('"').and_then(|h| h.strip_suffix('"')).unwrap_or(h);
    if h == "*" {
        return Err(ValidationError::new("If-Match", "must name a revision, not *"));
    }
    Revision::new(h).map_err(|e| ValidationError::new("If-Match", e.message))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_are_tagged_by_object() {
        let e: Event = serde_json::from_value(serde_json::json!({
            "object": "sandbox", "seq": 3, "at": "2026-12-17T10:00:00Z", "type": "resumed", "sandbox": "sb1", "uid": "u",
            "phase": "starting", "generation": 2, "volume": "kept", "revision": "1", "reason": "resumed",
        }))
        .unwrap();
        assert_eq!(e.seq(), 3);
        let Event::Sandbox(s) = &e else { panic!() };
        assert_eq!(s.kind, SandboxEventType::Resumed);
        let t = serde_json::to_value(Event::Task(TaskEvent {
            seq: 4,
            at: s.at,
            kind: TaskPhase::Done,
            task: "t1".parse().unwrap(),
            uid: "u2".into(),
            sandbox: "sb1".parse().unwrap(),
            position: None,
            reason: None,
        }))
        .unwrap();
        assert_eq!(t["object"], "task");
        assert_eq!(t["type"], "done");
    }

    #[test]
    fn query_helpers() {
        assert_eq!(parse_wait("25").unwrap(), 25);
        assert_eq!(parse_wait("90").unwrap(), MAX_WAIT_SECS);
        assert!(parse_wait("-1").is_err());
        assert!(parse_wait("2s").is_err());
        assert_eq!(parse_if_match("\"7\"").unwrap(), "7");
        assert_eq!(parse_if_match("7").unwrap(), "7");
        assert!(parse_if_match("*").is_err());
        assert!(parse_if_match("").is_err());
    }
}
