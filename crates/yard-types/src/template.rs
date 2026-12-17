//! Templates, as the API shows them. A template is cluster configuration (a `YardTemplate` the
//! operator applies), so the API only reads them. This is the part a client needs to choose one
//! and fill it: how its pods are built stays with the controller.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{AgentName, Duration, FileKey, Limit, TemplateName};

/// A template's `start_timeout` when it doesn't give one.
pub const DEFAULT_START_TIMEOUT: Duration = match Duration::from_secs_const(5 * 60) {
    Some(d) => d,
    None => panic!("5m is a duration"),
};

/// A template: what its sandboxes can do, how many a tenant may have at once, and the file slots
/// a sandbox of it takes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Template {
    pub name: TemplateName,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub capabilities: Capabilities,
    pub isolation: Isolation,
    /// A tenant's sandboxes of this template at once: those `starting`, `ready` or `paused`.
    pub max: u32,
    /// How long a start may take before the sandbox is `failed` (reason `start_timeout`). Yard
    /// may say so sooner for what waiting won't fix.
    pub start_timeout: Duration,
    pub idle: TemplateIdle,
    /// Whether its sandboxes take tasks. With `false`, `PUT /v1/tasks` to one answers 409
    /// `tasks_disabled`.
    pub tasks: bool,
    /// The files a sandbox of this template takes, each mounted read only at
    /// `/run/yard/files/<key>` in the containers the slot names.
    #[serde(default)]
    pub files: Vec<FileSlot>,
}

impl Template {
    pub fn slot(&self, key: &FileKey) -> Option<&FileSlot> {
        self.files.iter().find(|s| &s.key == key)
    }
}

/// What a sandbox of the template has, in Yard's own words.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Capabilities {
    /// `linux`.
    pub os: String,
    /// `arm64` or `amd64`.
    pub arch: String,
    /// The agents a task may name.
    #[serde(default)]
    pub agents: Vec<AgentName>,
    /// Tools installed, by name (`git`, `node`, `cargo`).
    #[serde(default)]
    pub tools: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Isolation {
    Gvisor,
    Runc,
    Microvm,
}

/// A template's idle rules. A sandbox's spec can override each.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TemplateIdle {
    /// How long a ready sandbox may sit idle before it's paused.
    pub after: Limit,
    /// The same, while an agent in it is waiting on a person.
    pub waiting_after: Limit,
    /// How long a paused sandbox keeps its place before it's released.
    pub release_after: Limit,
}

/// One file a sandbox of the template takes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FileSlot {
    pub key: FileKey,
    /// Whether a sandbox must be given it when it's made.
    #[serde(default)]
    pub required: bool,
    /// The containers that see it.
    #[serde(default)]
    pub containers: Vec<String>,
}

/// `GET /v1/templates`: the templates this token may use.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct TemplateList {
    pub templates: Vec<Template>,
}
