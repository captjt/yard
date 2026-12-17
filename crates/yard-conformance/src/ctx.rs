//! What a case works with: the API as each token, unique names, labels that find its own
//! sandboxes and events, sandboxes made in a given phase, waits, and clean-up afterwards.

use std::{
    hash::{BuildHasher, RandomState},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    time::{Duration, Instant},
};

use serde_json::{Value, json};
use yard_types::{Event, EventPage, Phase, Sandbox, Task, TaskPhase};

use crate::{Api, Body, Fixtures, Hooks, Resp, Target};

/// The git bundle the suite puts in sandboxes: one commit on `main`.
pub const TINY_BUNDLE: &[u8] = include_bytes!("../data/tiny.bundle");

static COUNTER: AtomicU32 = AtomicU32::new(0);

/// Five characters to tell one run's sandboxes from another's.
pub fn run_id() -> String {
    let n = RandomState::new().hash_one(std::time::SystemTime::now());
    (0..5).map(|i| b"abcdefghijklmnopqrstuvwxyz0123456789"[((n >> (i * 6)) % 36) as usize] as char).collect()
}

/// A phase to make a sandbox in, for a column of the action table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum At {
    Queued,
    Starting,
    Ready,
    Paused,
    Released,
    Failed,
    /// Failed before it had a volume.
    FailedNoVolume,
    Deleted,
}

impl At {
    pub fn phase(self) -> Phase {
        match self {
            At::Queued => Phase::Queued,
            At::Starting => Phase::Starting,
            At::Ready => Phase::Ready,
            At::Paused => Phase::Paused,
            At::Released => Phase::Released,
            At::Failed | At::FailedNoVolume => Phase::Failed,
            At::Deleted => Phase::Deleted,
        }
    }

    pub fn id(self) -> &'static str {
        match self {
            At::FailedNoVolume => "failed-no-volume",
            other => other.phase().as_str(),
        }
    }
}

/// A sandbox a case made, and the spec it was made with.
pub struct Made {
    pub sandbox: Sandbox,
    pub spec: Value,
}

impl Made {
    pub fn name(&self) -> &str {
        self.sandbox.name.as_str()
    }
}

#[derive(Clone)]
pub struct Ctx {
    inner: Arc<Inner>,
}

struct Inner {
    target: Arc<Target>,
    http: reqwest::Client,
    run: String,
    case: String,
    made: Mutex<Vec<(String, String)>>,
    tasks: Mutex<Vec<String>>,
    api_touched: AtomicBool,
}

fn enc(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

impl Ctx {
    pub(crate) fn new(target: Arc<Target>, run: &str, case: &str) -> Ctx {
        Ctx {
            inner: Arc::new(Inner {
                target,
                http: reqwest::Client::new(),
                run: run.into(),
                case: case.into(),
                made: Mutex::new(Vec::new()),
                tasks: Mutex::new(Vec::new()),
                api_touched: AtomicBool::new(false),
            }),
        }
    }

    pub fn target(&self) -> &Target {
        &self.inner.target
    }

    pub fn fx(&self) -> &Fixtures {
        &self.inner.target.fixtures
    }

    pub fn as_token(&self, token: &str) -> Api {
        Api { http: self.inner.http.clone(), base: self.target().base_url.clone(), token: Some(token.into()) }
    }

    /// The full token: read, manage and attach.
    pub fn api(&self) -> Api {
        self.as_token(&self.target().tokens.full)
    }

    pub fn other(&self) -> Api {
        self.as_token(&self.target().tokens.other)
    }

    pub fn anonymous(&self) -> Api {
        Api { http: self.inner.http.clone(), base: self.target().base_url.clone(), token: None }
    }

    pub fn hooks(&self) -> &dyn Hooks {
        self.target().hooks.as_deref().expect("a case that needs hooks runs only with them")
    }

    /// A name no other case or run uses.
    pub fn name(&self) -> String {
        format!("c{}-{}", self.inner.run, COUNTER.fetch_add(1, Ordering::Relaxed))
    }

    /// The labels every sandbox and task of this case carries.
    pub fn labels(&self) -> Value {
        json!({"conformance/run": self.inner.run, "conformance/case": self.inner.case})
    }

    /// `label=` filters that find this case's own.
    pub fn label_query(&self) -> String {
        format!("label={}&label={}", enc(&format!("conformance/run={}", self.inner.run)), enc(&format!("conformance/case={}", self.inner.case)))
    }

    pub fn spec(&self, template: &str) -> Value {
        json!({"template": template, "labels": self.labels()})
    }

    // ---- Sandboxes ----

    /// `PUT /v1/sandboxes/{name}` as `api`; remembers the name, to delete it after.
    pub async fn put_as(&self, api: &Api, name: &str, spec: Value) -> Result<Resp, String> {
        self.inner.made.lock().unwrap().push((api.token.clone().unwrap_or_default(), name.into()));
        api.put(&format!("/v1/sandboxes/{name}"), spec).await
    }

    pub async fn put(&self, name: &str, spec: Value) -> Result<Resp, String> {
        self.put_as(&self.api(), name, spec).await
    }

    /// A new sandbox of `template`, made with this case's labels: 201.
    pub async fn create(&self, template: &str) -> Result<Made, String> {
        self.create_with(self.spec(template)).await
    }

    pub async fn create_with(&self, spec: Value) -> Result<Made, String> {
        let name = self.name();
        let sandbox = self.put(&name, spec.clone()).await?.expect(201)?.sandbox()?;
        Ok(Made { sandbox, spec })
    }

    pub async fn get(&self, name: &str) -> Result<Sandbox, String> {
        self.api().get(&format!("/v1/sandboxes/{name}")).await?.expect(200)?.sandbox()
    }

    pub async fn pause(&self, name: &str) -> Result<Resp, String> {
        self.api().post(&format!("/v1/sandboxes/{name}/pause")).await
    }

    pub async fn resume(&self, name: &str) -> Result<Resp, String> {
        self.api().post(&format!("/v1/sandboxes/{name}/resume")).await
    }

    pub async fn delete(&self, name: &str, volume: &str) -> Result<Resp, String> {
        self.api().delete(&format!("/v1/sandboxes/{name}?volume={volume}")).await
    }

    pub async fn patch(&self, name: &str, if_match: Option<&str>, body: Value) -> Result<Resp, String> {
        let headers: Vec<(&str, &str)> = if_match.map(|r| ("if-match", r)).into_iter().collect();
        self.api().call("PATCH", &format!("/v1/sandboxes/{name}"), Body::Json(body), &headers).await
    }

    pub async fn put_file(&self, name: &str, key: &str, bytes: &[u8], if_match: Option<&str>) -> Result<Resp, String> {
        let headers: Vec<(&str, &str)> = if_match.map(|r| ("if-match", r)).into_iter().collect();
        self.api().call("PUT", &format!("/v1/sandboxes/{name}/files/{key}"), Body::Bytes(bytes.to_vec()), &headers).await
    }

    pub async fn put_repo(&self, name: &str, repo: &str) -> Result<Resp, String> {
        self.api().call("PUT", &format!("/v1/sandboxes/{name}/repos/{repo}"), Body::Bytes(TINY_BUNDLE.to_vec()), &[("content-type", yard_types::api::GIT_BUNDLE)]).await
    }

    pub async fn gateway(&self, api: &Api, name: &str, rex: bool) -> Result<Resp, String> {
        let path = if rex { format!("/s/{name}/api/{}", self.target().rex_path) } else { format!("/s/{name}/deckhand/{}", self.target().deckhand_path) };
        api.get(&path).await
    }

    /// Polls until `ok` holds of the sandbox, for up to twice the ready timeout.
    pub async fn wait_for(&self, name: &str, what: &str, ok: impl Fn(&Sandbox) -> bool) -> Result<Sandbox, String> {
        let deadline = Instant::now() + self.target().ready_timeout * 2;
        loop {
            let s = self.get(name).await?;
            if ok(&s) {
                return Ok(s);
            }
            if Instant::now() > deadline {
                return Err(format!("sandbox {name} never became {what}: it's {} ({:?})", s.phase, s.reason));
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    pub async fn wait_phase(&self, name: &str, phase: Phase) -> Result<Sandbox, String> {
        self.wait_for(name, phase.as_str(), |s| s.phase == phase).await
    }

    /// A sandbox in the phase `at`, made the way the fixtures allow. `Queued` fills `small`,
    /// so a case that uses it runs alone.
    pub async fn in_phase(&self, at: At) -> Result<Made, String> {
        let fx = self.fx().clone();
        let made = match at {
            At::Queued => {
                self.create(&fx.small).await?;
                let m = self.create(&fx.small).await?;
                crate::ensure_eq!(m.sandbox.phase, Phase::Queued, "a second sandbox of a max-1 template");
                m
            }
            At::Starting => self.create(&fx.stuck).await?,
            At::Ready | At::Paused | At::Released => {
                let m = self.create(&fx.basic).await?;
                self.wait_phase(m.name(), Phase::Ready).await?;
                match at {
                    At::Paused => {
                        self.pause(m.name()).await?.expect(200)?;
                    }
                    At::Released => {
                        self.delete(m.name(), "keep").await?.expect(200)?;
                    }
                    _ => {}
                }
                m
            }
            At::Failed => {
                let m = self.create(&fx.broken).await?;
                self.wait_phase(m.name(), Phase::Failed).await?;
                m
            }
            At::FailedNoVolume => {
                let m = self.create(&fx.broken_no_volume).await?;
                self.wait_phase(m.name(), Phase::Failed).await?;
                m
            }
            At::Deleted => {
                let m = self.create(&fx.basic).await?;
                self.delete(m.name(), "delete").await?.expect(200)?;
                m
            }
        };
        let sandbox = self.get(made.name()).await?;
        crate::ensure_eq!(sandbox.phase, at.phase(), "sandbox {} made to be {}", made.name(), at.id());
        Ok(Made { sandbox, spec: made.spec })
    }

    // ---- Events ----

    /// A cursor from a list: the stream as it is now.
    pub async fn cursor(&self) -> Result<String, String> {
        let v = self.api().get(&format!("/v1/sandboxes?{}", self.label_query())).await?.expect(200)?.json()?;
        v["cursor"].as_str().map(String::from).ok_or_else(|| "a list without a cursor".into())
    }

    /// One poll for this case's events after `cursor`.
    pub async fn poll(&self, cursor: &str, wait: u64) -> Result<EventPage, String> {
        let r = self.api().get(&format!("/v1/events?cursor={}&wait={wait}&{}", enc(cursor), self.label_query())).await?.expect(200)?;
        serde_json::from_slice(&r.bytes).map_err(|e| format!("not an event page: {e}"))
    }

    /// This case's events after `cursor`, polling until `done` holds of all of them so far.
    pub async fn events_until(&self, cursor: &str, what: &str, done: impl Fn(&[Event]) -> bool) -> Result<Vec<Event>, String> {
        let deadline = Instant::now() + self.target().ready_timeout * 2;
        let (mut cursor, mut events) = (cursor.to_string(), Vec::new());
        while !done(&events) {
            if Instant::now() > deadline {
                return Err(format!("never saw {what}; saw {}", describe(&events)));
            }
            let page = self.poll(&cursor, 2).await?;
            events.extend(page.events);
            cursor = page.cursor.to_string();
        }
        Ok(events)
    }

    // ---- Tasks ----

    pub fn task_spec(&self, sandbox: &str) -> Value {
        json!({"sandbox": sandbox, "agent": self.fx().agent, "prompt": "Say hello.", "labels": self.labels()})
    }

    pub async fn put_task(&self, id: &str, spec: Value) -> Result<Resp, String> {
        self.inner.tasks.lock().unwrap().push(id.into());
        self.api().put(&format!("/v1/tasks/{id}"), spec).await
    }

    pub async fn task(&self, id: &str) -> Result<Task, String> {
        self.api().get(&format!("/v1/tasks/{id}")).await?.expect(200)?.task()
    }

    pub async fn wait_task(&self, id: &str, phase: TaskPhase) -> Result<Task, String> {
        let deadline = Instant::now() + self.target().ready_timeout * 2;
        loop {
            let t = self.task(id).await?;
            if t.phase == phase {
                return Ok(t);
            }
            if Instant::now() > deadline {
                return Err(format!("task {id} never became {phase}: it's {} ({:?})", t.phase, t.reason));
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// A ready sandbox with a task delivered in it.
    pub async fn delivered_task(&self) -> Result<(Made, String), String> {
        let m = self.create(&self.fx().basic.clone()).await?;
        let id = self.name();
        self.put_task(&id, self.task_spec(m.name())).await?.expect(201)?;
        self.wait_task(&id, TaskPhase::Delivered).await?;
        Ok((m, id))
    }

    pub async fn agent(&self, task: &str, step: &str) -> Result<(), String> {
        self.hooks().agent(&self.target().tenant, task, step).await
    }

    // ---- Hooks ----

    pub async fn advance(&self, by: Duration) -> Result<(), String> {
        self.hooks().advance(by).await
    }

    pub async fn api_down(&self, down: bool) -> Result<(), String> {
        self.inner.api_touched.store(true, Ordering::Relaxed);
        self.hooks().api_down(down).await
    }

    /// Deletes what the case made, so it holds no place and costs nothing on a real target.
    pub(crate) async fn clean_up(&self) {
        if self.inner.api_touched.load(Ordering::Relaxed) {
            let _ = self.hooks().api_down(false).await;
        }
        let tasks = std::mem::take(&mut *self.inner.tasks.lock().unwrap());
        for id in tasks {
            let _ = self.api().delete(&format!("/v1/tasks/{id}")).await;
        }
        let made = std::mem::take(&mut *self.inner.made.lock().unwrap());
        for (token, name) in made {
            let _ = self.as_token(&token).delete(&format!("/v1/sandboxes/{name}?volume=delete")).await;
        }
    }
}

/// Events, briefly, for a failure's message.
pub fn describe(events: &[Event]) -> String {
    let parts: Vec<String> = events
        .iter()
        .map(|e| match e {
            Event::Sandbox(s) => format!("{}:{:?}({})", s.sandbox, s.kind, s.phase),
            Event::Task(t) => format!("task {}:{}", t.task, t.kind),
        })
        .collect();
    if parts.is_empty() { "nothing".into() } else { parts.join(", ") }
}
