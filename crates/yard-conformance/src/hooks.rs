//! What a case needs beyond the API: moving the target's clock, scripting an agent, injecting
//! faults. [`ControlHooks`] does each through the control protocol: `yard-fake`'s control
//! surface, or a real target's own (waiting instead of moving a clock, deleting a pod,
//! restarting the controller).

use std::{collections::BTreeSet, future::Future, pin::Pin, time::Duration};

pub type BoxFut<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
type R = Result<(), String>;

/// One thing a case may need of the target beyond its API.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Hook {
    /// Move its clock forward, or wait that long.
    Advance,
    /// Script a task's agent.
    Agent,
    /// Make a sandbox's next start fail.
    FailNextStart,
    /// Kill a sandbox's pod.
    KillPod,
    /// Delete a sandbox outside the API.
    DeleteOutside,
    /// Make the API answer 503.
    ApiDown,
    /// Restart the controller.
    Restart,
}

impl Hook {
    pub const ALL: [Hook; 7] = [Hook::Advance, Hook::Agent, Hook::FailNextStart, Hook::KillPod, Hook::DeleteOutside, Hook::ApiDown, Hook::Restart];

    /// Its name in the control protocol (`GET /control/hooks`).
    pub fn as_str(self) -> &'static str {
        match self {
            Hook::Advance => "advance",
            Hook::Agent => "agent",
            Hook::FailNextStart => "fail-next-start",
            Hook::KillPod => "kill-pod",
            Hook::DeleteOutside => "delete",
            Hook::ApiDown => "api",
            Hook::Restart => "restart",
        }
    }

    pub fn from_name(s: &str) -> Option<Hook> {
        Hook::ALL.into_iter().find(|h| h.as_str() == s)
    }
}

pub trait Hooks: Send + Sync {
    /// Whether it offers the hook.
    fn supports(&self, hook: Hook) -> bool;
    /// Moves the target's clock forward (or waits that long).
    fn advance(&self, by: Duration) -> BoxFut<'_, R>;
    /// The task's agent: `working`, `waiting`, `idle` (back at an empty prompt) or `error`.
    fn agent(&self, tenant: &str, task: &str, step: &str) -> BoxFut<'_, R>;
    /// Whether a waiting agent is still there after its pod is replaced.
    fn agent_survives_restart(&self, tenant: &str, task: &str, survives: bool) -> BoxFut<'_, R>;
    /// The commits a task's bundle route answers, as a git bundle.
    fn agent_commits(&self, tenant: &str, task: &str, bundle: Vec<u8>) -> BoxFut<'_, R>;
    /// The sandbox's next start fails, with its volume made or before.
    fn fail_next_start(&self, tenant: &str, sandbox: &str, volume: bool) -> BoxFut<'_, R>;
    /// Its pod dies. Returns once the pod is gone.
    fn kill_pod(&self, tenant: &str, sandbox: &str) -> BoxFut<'_, R>;
    /// It's deleted outside the API.
    fn delete_outside(&self, tenant: &str, sandbox: &str) -> BoxFut<'_, R>;
    /// The API answers 503 while down.
    fn api_down(&self, down: bool) -> BoxFut<'_, R>;
    /// The controller restarts: in-memory events are lost. Returns once it answers again.
    fn restart(&self) -> BoxFut<'_, R>;
}

/// The control protocol over HTTP: `yard-fake`'s control surface, or a target's own (such as
/// `yard-kind-hooks` for the kind cluster), which says at `GET /control/hooks` what it offers.
pub struct ControlHooks {
    base: String,
    http: reqwest::Client,
    offers: BTreeSet<Hook>,
}

impl ControlHooks {
    /// One that offers every hook, as `yard-fake` does.
    pub fn all(control_url: &str) -> Self {
        ControlHooks { base: control_url.trim_end_matches('/').into(), http: reqwest::Client::new(), offers: Hook::ALL.into_iter().collect() }
    }

    /// Asks the control surface which hooks it offers.
    pub async fn discover(control_url: &str) -> Result<Self, String> {
        let mut h = Self::all(control_url);
        let url = format!("{}/control/hooks", h.base);
        let r = h.http.get(&url).send().await.map_err(|e| format!("{url}: {e}"))?;
        let bytes = r.bytes().await.map_err(|e| format!("{url}: {e}"))?;
        let v: serde_json::Value = serde_json::from_slice(&bytes).map_err(|e| format!("{url}: {e}"))?;
        h.offers = v["hooks"].as_array().ok_or_else(|| format!("{url}: no hooks list"))?.iter().filter_map(|n| n.as_str().and_then(Hook::from_name)).collect();
        Ok(h)
    }

    fn call(&self, method: reqwest::Method, path: String, body: Vec<u8>) -> BoxFut<'_, R> {
        Box::pin(async move {
            let r = self
                .http
                .request(method, format!("{}{path}", self.base))
                .header("content-type", "application/json")
                .body(body)
                .send()
                .await
                .map_err(|e| format!("control {path}: {e}"))?;
            let status = r.status();
            if status.is_success() { Ok(()) } else { Err(format!("control {path}: {status}: {}", r.text().await.unwrap_or_default())) }
        })
    }

    fn post(&self, path: String, body: serde_json::Value) -> BoxFut<'_, R> {
        self.call(reqwest::Method::POST, path, body.to_string().into_bytes())
    }
}

impl Hooks for ControlHooks {
    fn supports(&self, hook: Hook) -> bool {
        self.offers.contains(&hook)
    }

    fn advance(&self, by: Duration) -> BoxFut<'_, R> {
        self.post("/control/advance".into(), serde_json::json!({"ms": by.as_millis() as u64}))
    }

    fn agent(&self, tenant: &str, task: &str, step: &str) -> BoxFut<'_, R> {
        self.post(format!("/control/tenants/{tenant}/tasks/{task}/agent"), serde_json::json!({"step": step}))
    }

    fn agent_survives_restart(&self, tenant: &str, task: &str, survives: bool) -> BoxFut<'_, R> {
        self.post(format!("/control/tenants/{tenant}/tasks/{task}/survives-restart"), serde_json::json!({"survives": survives}))
    }

    fn agent_commits(&self, tenant: &str, task: &str, bundle: Vec<u8>) -> BoxFut<'_, R> {
        self.call(reqwest::Method::PUT, format!("/control/tenants/{tenant}/tasks/{task}/commits"), bundle)
    }

    fn fail_next_start(&self, tenant: &str, sandbox: &str, volume: bool) -> BoxFut<'_, R> {
        self.post(format!("/control/tenants/{tenant}/sandboxes/{sandbox}/fail-next-start"), serde_json::json!({"volume": volume}))
    }

    fn kill_pod(&self, tenant: &str, sandbox: &str) -> BoxFut<'_, R> {
        self.post(format!("/control/tenants/{tenant}/sandboxes/{sandbox}/kill-pod"), serde_json::json!(null))
    }

    fn delete_outside(&self, tenant: &str, sandbox: &str) -> BoxFut<'_, R> {
        self.post(format!("/control/tenants/{tenant}/sandboxes/{sandbox}/delete"), serde_json::json!(null))
    }

    fn api_down(&self, down: bool) -> BoxFut<'_, R> {
        self.post("/control/api".into(), serde_json::json!({"down": down}))
    }

    fn restart(&self) -> BoxFut<'_, R> {
        self.post("/control/restart".into(), serde_json::json!(null))
    }
}
