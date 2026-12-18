//! Tasks: Yard's own scheduling. One agent, one prompt, in a sandbox.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{AgentName, Cursor, GitRef, Labels, Phase, RepoName, SandboxName, SandboxSpec, TaskId, Template, Time, ValidationError, fields};

/// Where a task is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TaskPhase {
    /// Its sandbox is waiting for admission (`position` says where).
    Queued,
    /// Not delivered yet: its sandbox is starting or resuming, or is ready and deckhand hasn't
    /// typed the prompt yet.
    Starting,
    /// deckhand typed the prompt.
    Delivered,
    /// The agent is working.
    Working,
    /// The agent is waiting on a person. It stays `waiting` across a pause, and
    /// `sandbox_phase` shows it.
    Waiting,
    /// The agent was seen working, then back at an empty prompt, all in one pod (one
    /// `generation` of its sandbox). Its commits come back as a bundle.
    Done,
    /// It ended without finishing (see `reason`).
    Failed,
    /// A client canceled it: never delivered if it hadn't been, else its agent was interrupted.
    Canceled,
}

impl TaskPhase {
    /// Every phase, in the order of a task's life.
    pub const ALL: [TaskPhase; 8] =
        [TaskPhase::Queued, TaskPhase::Starting, TaskPhase::Delivered, TaskPhase::Working, TaskPhase::Waiting, TaskPhase::Done, TaskPhase::Failed, TaskPhase::Canceled];

    /// Whether it has ended: nothing moves it after.
    pub fn is_finished(self) -> bool {
        matches!(self, TaskPhase::Done | TaskPhase::Failed | TaskPhase::Canceled)
    }

    /// Its name on the wire: `queued`, `starting`, and so on.
    pub fn as_str(self) -> &'static str {
        match self {
            TaskPhase::Queued => "queued",
            TaskPhase::Starting => "starting",
            TaskPhase::Delivered => "delivered",
            TaskPhase::Working => "working",
            TaskPhase::Waiting => "waiting",
            TaskPhase::Done => "done",
            TaskPhase::Failed => "failed",
            TaskPhase::Canceled => "canceled",
        }
    }
}

impl std::fmt::Display for TaskPhase {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Why a task ended as it did: the `reason` field's known values. More may come.
pub mod task_reasons {
    /// `failed`: its sandbox was deleted under it.
    pub const SANDBOX_DELETED: &str = "sandbox_deleted";
    /// `failed`: its sandbox couldn't start.
    pub const SANDBOX_FAILED: &str = "sandbox_failed";
    /// `failed`: its sandbox's pod went (a pause, a pod that died) while it was `delivered` or
    /// `working`; or it was `waiting`, and after the resume what it waited on was gone.
    pub const INTERRUPTED: &str = "interrupted";
    /// `failed`: its `ref` isn't a branch of its repository, or it has no `ref` and the repository
    /// has no default branch and not exactly one branch.
    pub const UNKNOWN_REF: &str = "unknown_ref";
    /// `failed`: the agent stopped with an error.
    pub const AGENT_FAILED: &str = "agent_failed";
    /// `failed`: its sandbox had as many Rex sessions as it allows, each an unfinished task's or
    /// a person's (a finished task's session is closed to make room).
    pub const SANDBOX_FULL: &str = "sandbox_full";
    /// `failed`: its sandbox's Rex refused it a session, for a reason asking again won't change.
    pub const UNDELIVERABLE: &str = "undeliverable";
    /// `canceled`: a client canceled it.
    pub const REQUESTED: &str = "requested";
    /// `canceled`: not through the API (its record was deleted outside Yard, or it was canceled in
    /// its sandbox).
    pub const EXTERNAL: &str = "external";
}

/// `PUT /v1/tasks/{id}`: give an agent a prompt in a sandbox.
///
/// The spec a `PUT` compares is everything but `create`, which is used only to make the sandbox
/// when there's none by that name, and never compared.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TaskSpec {
    /// The sandbox it runs in.
    pub sandbox: SandboxName,
    /// What to make the sandbox with, when there's none by that name (or only a deleted one).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub create: Option<SandboxSpec>,
    /// One of the template's agents.
    pub agent: AgentName,
    /// What deckhand types into the agent: not empty, no NUL byte, at most 64 KiB.
    pub prompt: String,
    /// A repository already put in the sandbox: the task works on a branch of its own,
    /// `yard/<id>`, in a worktree of its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<RepoName>,
    /// The branch it starts from (needs `repo`). Left out: the repository's default branch, or its
    /// only branch if it has no default; with neither, the task fails `unknown_ref`.
    #[serde(default, rename = "ref", skip_serializing_if = "Option::is_none")]
    pub git_ref: Option<GitRef>,
    /// Its labels, for `?label=` on lists and events. Fixed once it's made.
    #[serde(default, skip_serializing_if = "Labels::is_empty")]
    pub labels: Labels,
}

impl TaskSpec {
    /// The checks that need no template.
    pub fn validate(&self) -> Result<(), ValidationError> {
        if self.prompt.trim().is_empty() {
            return Err(ValidationError::new("prompt", "is empty"));
        }
        if self.prompt.len() > fields::MAX_PROMPT_BYTES {
            return Err(ValidationError::too_large("prompt", format!("is {} bytes; the most is {}", self.prompt.len(), fields::MAX_PROMPT_BYTES)));
        }
        if self.prompt.contains('\0') {
            return Err(ValidationError::new("prompt", "holds a NUL byte"));
        }
        if self.git_ref.is_some() && self.repo.is_none() {
            return Err(ValidationError::new("ref", "needs repo"));
        }
        fields::validate_labels(&self.labels)?;
        if let Some(c) = &self.create {
            c.validate().map_err(|e| e.within("create"))?;
        }
        Ok(())
    }

    /// The checks against its sandbox's template: the agent is one of its agents.
    pub fn validate_for(&self, template: &Template) -> Result<(), ValidationError> {
        if !template.capabilities.agents.contains(&self.agent) {
            return Err(ValidationError::new("agent", format!("{} isn't one of template {}'s agents", self.agent, template.name)));
        }
        Ok(())
    }

    /// Whether `other` asks for the same task: everything but `create` is equal.
    pub fn same_spec(&self, other: &TaskSpec) -> bool {
        self.sandbox == other.sandbox
            && self.agent == other.agent
            && self.prompt == other.prompt
            && self.repo == other.repo
            && self.git_ref == other.git_ref
            && self.labels == other.labels
    }

    /// The branch it works on, when it has a repository.
    pub fn branch(id: &TaskId) -> String {
        format!("yard/{id}")
    }
}

/// How long a finished task's record is kept, then removed, which frees its ID. Never shorter
/// than events are kept. An unfinished task is kept as long as it takes.
pub const TASK_RETENTION: crate::Duration = match crate::Duration::from_secs_const(7 * 86_400) {
    Some(d) => d,
    None => panic!("7d is a duration"),
};

/// A task, as it is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Task {
    /// Its ID, chosen by the client, unique in its tenant while its record is kept.
    pub id: TaskId,
    /// New each time the ID is used again after its record is gone.
    pub uid: String,
    /// The sandbox it runs in.
    pub sandbox: SandboxName,
    /// That sandbox's `uid`: a name can be made again after a delete, and this tells the two apart.
    pub sandbox_uid: String,
    /// The agent it runs.
    pub agent: AgentName,
    /// The prompt, as given.
    pub prompt: String,
    /// The repository it works in, if it has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<RepoName>,
    /// The branch it started from, if one was given.
    #[serde(default, rename = "ref", skip_serializing_if = "Option::is_none")]
    pub git_ref: Option<GitRef>,
    /// Its labels.
    #[serde(default)]
    pub labels: Labels,
    /// Where it is.
    pub phase: TaskPhase,
    /// In `queued`: its sandbox's place in the queue.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub position: Option<u32>,
    /// Why it's in this phase: `interrupted`, `sandbox_failed`, `sandbox_deleted`, `unknown_ref`,
    /// `agent_failed`, `sandbox_full`, `undeliverable`, `requested`, `external`. More may come.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// More about its phase, for people, in Yard's own words: why it isn't delivered yet, why it
    /// was interrupted, or that an interrupt is still to come.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// Its sandbox's phase now, while the sandbox exists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox_phase: Option<Phase>,
    /// The Rex session and pane its agent runs in, once delivered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    /// The pane, in that session, its agent runs in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pane: Option<String>,
    /// `yard/<id>`, when it has a repository.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// When it was made.
    pub created_at: Time,
    /// When it entered its phase.
    pub phase_at: Time,
    /// When deckhand typed its prompt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivered_at: Option<Time>,
    /// When it ended: its record is removed 7 days after.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<Time>,
}

/// `GET /v1/tasks`: the tasks, and the cursor to watch from.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct TaskList {
    /// The tasks whose records are kept.
    pub tasks: Vec<Task>,
    /// Where a watch from this list starts: give it to `GET /v1/events`.
    pub cursor: Cursor,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn specs() {
        let a: TaskSpec = serde_json::from_value(serde_json::json!({"sandbox": "sb1", "agent": "claude", "prompt": "hi", "repo": "r", "ref": "main"})).unwrap();
        assert!(a.validate().is_ok());
        let mut b = a.clone();
        b.create = Some(SandboxSpec::new("t".parse().unwrap()));
        assert!(a.same_spec(&b), "create isn't compared");
        b.prompt = "other".into();
        assert!(!a.same_spec(&b));
        let no_repo: TaskSpec = serde_json::from_value(serde_json::json!({"sandbox": "sb1", "agent": "claude", "prompt": "hi", "ref": "main"})).unwrap();
        assert!(no_repo.validate().is_err());
        let empty: TaskSpec = serde_json::from_value(serde_json::json!({"sandbox": "sb1", "agent": "claude", "prompt": "  "})).unwrap();
        assert!(empty.validate().is_err());
        assert_eq!(TaskSpec::branch(&"t1".parse().unwrap()), "yard/t1");
        assert!(serde_json::to_value(&a).unwrap().get("ref").is_some());
    }
}
