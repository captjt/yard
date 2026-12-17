//! What a fake is made with: its tenants, tokens, templates and clock, fixed for its life.

use serde::Deserialize;
use yard_types::{Scope, Template, TemplateName};

use crate::clock::Clock;

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub tenants: Vec<TenantConfig>,
    pub tokens: Vec<TokenConfig>,
    pub templates: Vec<FakeTemplate>,
    #[serde(default)]
    pub timing: Timing,
    #[serde(default)]
    pub agent: AgentMode,
    #[serde(skip, default = "Clock::system")]
    pub clock: Clock,
}

/// A tenant, and the templates it's allowed.
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TenantConfig {
    pub name: String,
    pub templates: Vec<TemplateName>,
}

/// A token: a tenant and scopes. Each is made up for the fake; never put a real one here.
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TokenConfig {
    pub token: String,
    pub tenant: String,
    pub scopes: Vec<Scope>,
}

/// A template as the API shows it, and how the fake's sandboxes of it behave.
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FakeTemplate {
    pub template: Template,
    #[serde(default)]
    pub start: Start,
}

/// What happens when a sandbox's pod starts.
#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Start {
    /// Ready this long after it starts (on the fake's clock).
    Ready { after_ms: u64 },
    /// Never ready: it stays `starting`, as a pod whose probe never passes.
    Never,
    /// Fails this long after it starts. With `volume: false` it never got its volume (one it
    /// had from an earlier start is kept).
    Fail { after_ms: u64, volume: bool },
}

impl Default for Start {
    fn default() -> Self {
        Start::Ready { after_ms: 300 }
    }
}

/// How long things take, on the fake's clock.
#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Timing {
    /// How long events, and deleted sandboxes' records, are kept. At least 600 (the contract's
    /// 10 minutes).
    pub event_retention_secs: u64,
    /// How long the gateway, and the repos and bundle routes, hold a request for a sandbox to
    /// become ready before answering 504.
    pub wake_timeout_secs: u64,
    /// How long deckhand takes to type a task's prompt once its sandbox is ready.
    pub delivery_ms: u64,
}

impl Default for Timing {
    fn default() -> Self {
        Timing { event_retention_secs: 600, wake_timeout_secs: 120, delivery_ms: 100 }
    }
}

/// How a task's agent behaves once its prompt is delivered.
#[derive(Clone, Copy, Debug, Default, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AgentMode {
    /// Only as the control surface scripts it.
    #[default]
    Scripted,
    /// Working as soon as it's delivered, and done this long after.
    Auto { work_ms: u64 },
}

impl Config {
    /// The setup the conformance suite expects, and the binary's default. Tenants `yard` and
    /// `other`; tokens, all made up:
    ///
    /// | Token | Tenant | Scopes |
    /// | --- | --- | --- |
    /// | `yard-full` | yard | read, manage, attach |
    /// | `yard-read` | yard | read |
    /// | `yard-manage` | yard | manage |
    /// | `yard-attach` | yard | attach |
    /// | `other-full` | other | read, manage, attach |
    ///
    /// Templates (each takes an optional file `token`, and the agent `claude`): `basic` (max
    /// 50), `small` (max 1), `no-tasks` (`tasks: false`), `files` (also a required file `seed`),
    /// `stuck` (never ready), `broken` (fails, with a volume), `broken-no-volume` (fails before
    /// it has one), and `elsewhere`, which only `other` is allowed (`other` is also allowed `basic`
    /// and `small`).
    pub fn example() -> Config {
        let t = |name: &str, max: u32, tasks: bool, required_seed: bool, start: Start| {
            let mut files = vec![serde_json::json!({"key": "token", "required": false, "containers": ["rex"]})];
            if required_seed {
                files.push(serde_json::json!({"key": "seed", "required": true, "containers": ["rex"]}));
            }
            let template: Template = serde_json::from_value(serde_json::json!({
                "name": name,
                "description": "A template of the fake's.",
                "capabilities": {"os": "linux", "arch": "arm64", "agents": ["claude"], "tools": ["git"]},
                "isolation": "runc",
                "max": max,
                "start_timeout": if matches!(start, Start::Never) { "1h" } else { "5m" },
                "idle": {"after": "15m", "waiting_after": "2h", "release_after": "1d"},
                "tasks": tasks,
                "files": files,
            }))
            .expect("the example's templates are valid");
            FakeTemplate { template, start }
        };
        let ready = Start::default();
        let templates = vec![
            t("basic", 50, true, false, ready),
            t("small", 1, true, false, ready),
            t("no-tasks", 50, false, false, ready),
            t("files", 50, true, true, ready),
            t("stuck", 50, true, false, Start::Never),
            t("broken", 50, true, false, Start::Fail { after_ms: 300, volume: true }),
            t("broken-no-volume", 50, true, false, Start::Fail { after_ms: 300, volume: false }),
            t("elsewhere", 50, true, false, ready),
        ];
        let names = |ns: &[&str]| ns.iter().map(|n| n.parse().expect("a template name")).collect();
        let token = |token: &str, tenant: &str, scopes: &[Scope]| TokenConfig { token: token.into(), tenant: tenant.into(), scopes: scopes.to_vec() };
        let all = [Scope::Read, Scope::Manage, Scope::Attach];
        Config {
            tenants: vec![
                TenantConfig { name: "yard".into(), templates: names(&["basic", "small", "no-tasks", "files", "stuck", "broken", "broken-no-volume"]) },
                TenantConfig { name: "other".into(), templates: names(&["basic", "small", "elsewhere"]) },
            ],
            tokens: vec![
                token("yard-full", "yard", &all),
                token("yard-read", "yard", &[Scope::Read]),
                token("yard-manage", "yard", &[Scope::Manage]),
                token("yard-attach", "yard", &[Scope::Attach]),
                token("other-full", "other", &all),
            ],
            templates,
            timing: Timing::default(),
            agent: AgentMode::Scripted,
            clock: Clock::system(),
        }
    }
}
