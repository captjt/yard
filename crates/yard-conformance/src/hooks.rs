//! What a case needs beyond the API: moving the target's clock, scripting an agent, injecting
//! faults. [`FakeHooks`] does each through `yard-fake`'s control surface; a real target needs
//! its own (waiting instead of moving a clock, deleting a pod, restarting the controller).

use std::{future::Future, pin::Pin, time::Duration};

use crate::Group;

pub type BoxFut<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
type R = Result<(), String>;

pub trait Hooks: Send + Sync {
    /// Whether it can do what the group's cases need.
    fn supports(&self, group: Group) -> bool;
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
    /// Its pod dies.
    fn kill_pod(&self, tenant: &str, sandbox: &str) -> BoxFut<'_, R>;
    /// It's deleted outside the API.
    fn delete_outside(&self, tenant: &str, sandbox: &str) -> BoxFut<'_, R>;
    /// The API answers 503 while down.
    fn api_down(&self, down: bool) -> BoxFut<'_, R>;
    /// The controller restarts: in-memory events are lost.
    fn restart(&self) -> BoxFut<'_, R>;
}

/// `yard-fake`'s control surface, over HTTP.
pub struct FakeHooks {
    base: String,
    http: reqwest::Client,
}

impl FakeHooks {
    pub fn new(control_url: &str) -> Self {
        FakeHooks { base: control_url.trim_end_matches('/').into(), http: reqwest::Client::new() }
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

impl Hooks for FakeHooks {
    fn supports(&self, _: Group) -> bool {
        true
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
