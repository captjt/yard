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
    /// Its name, as a sandbox's spec gives it.
    pub name: TemplateName,
    /// One line about it, for people.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// What a sandbox of it has: its agents and tools.
    pub capabilities: Capabilities,
    /// How its pods are kept from the node.
    pub isolation: Isolation,
    /// A tenant's sandboxes of this template at once: those `starting`, `ready` or `paused`.
    pub max: u32,
    /// How long a start may take before the sandbox is `failed` (reason `start_timeout`). Yard
    /// may say so sooner for what waiting won't fix.
    pub start_timeout: Duration,
    /// Its idle rules, which a sandbox's spec can override.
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
    /// Its file slot by that key, if it has one.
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

/// How a template's pods are kept from the node they run on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Isolation {
    /// gVisor: the pod's programs talk to gVisor's kernel, not the node's.
    Gvisor,
    /// The node's own kernel, as any pod.
    Runc,
    /// A virtual machine per pod. Named for later: no cluster offers it yet.
    Microvm,
}

/// A template's idle rules. A sandbox's spec can override the three times.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TemplateIdle {
    /// How long a ready sandbox may sit idle before it's paused.
    pub after: Limit,
    /// The same, while an agent in it is waiting on a person.
    pub waiting_after: Limit,
    /// How long a paused sandbox keeps its place before it's released.
    pub release_after: Limit,
    /// Rex client names that aren't people, such as a supervisor's own connection: a client by
    /// one of these names doesn't keep a sandbox up.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ignore_clients: Vec<String>,
    /// Programs in the pod to ask too, before a pause. A sandbox is idle only when deckhand and
    /// every probe say so, and a probe that doesn't answer counts as busy.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub probes: Vec<IdleProbe>,
}

/// An address in the pod that answers `GET` with `{busy, reason, last_activity}`:
/// `http://127.0.0.1:<port><path>`, asked by deckhand from inside the pod.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct IdleProbe {
    /// The port it listens on, on `127.0.0.1`; not 0.
    pub port: u16,
    /// Starts with `/`; at most 256 printable characters.
    pub path: String,
}

/// The most clients `ignore_clients` names.
pub const MAX_IGNORED_CLIENTS: usize = 16;
/// The most probes a template has.
pub const MAX_PROBES: usize = 8;

impl TemplateIdle {
    /// The checks on the two lists: short, printable, and no more than a few of each.
    pub fn validate(&self) -> Result<(), crate::ValidationError> {
        use crate::ValidationError;
        if self.ignore_clients.len() > MAX_IGNORED_CLIENTS {
            return Err(ValidationError::new("idle.ignore_clients", format!("names at most {MAX_IGNORED_CLIENTS} clients")));
        }
        for c in &self.ignore_clients {
            if c.is_empty() || c.len() > 128 || c.chars().any(|ch| ch.is_control()) {
                return Err(ValidationError::new("idle.ignore_clients", "each is 1 to 128 printable characters"));
            }
        }
        if self.probes.len() > MAX_PROBES {
            return Err(ValidationError::new("idle.probes", format!("at most {MAX_PROBES}")));
        }
        for p in &self.probes {
            let ok = p.port != 0 && p.path.starts_with('/') && p.path.len() <= 256 && p.path.chars().all(|c| c.is_ascii_graphic());
            if !ok {
                return Err(ValidationError::new("idle.probes", "each has a port, and a path starting with / of at most 256 printable characters"));
            }
        }
        Ok(())
    }
}

/// One file a sandbox of the template takes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FileSlot {
    /// Its key: the file's name under `/run/yard/files/`.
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
    /// The templates its tenant is allowed.
    pub templates: Vec<Template>,
}
