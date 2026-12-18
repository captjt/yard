//! Yard API v0 over HTTP, in memory, for tests: a client's, and the conformance suite's.
//!
//! ```no_run
//! # async fn example() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
//! let fake = yard_fake::Fake::start(yard_fake::Config::example()).await?;
//! // Point the client under test at fake.api_url(), with the token "yard-full".
//! fake.control().advance(std::time::Duration::from_secs(15 * 60)); // idle sandboxes pause
//! # Ok(()) }
//! ```
//!
//! It keeps every rule a client can see: phases and the action table, admission with `max` and
//! queue positions, idle pausing, `release_after` and `ttl`, `PUT` and `PATCH` and files with
//! their revisions, events and cursors (410 included), scopes and tenant walls, and tasks. It
//! runs no pods, Rex or git: a sandbox's start takes its template's latency on the fake's clock,
//! the gateway answers for Rex and deckhand itself, and a task's agent does what the test
//! scripts. The control surface ([`Control`], and the same over HTTP on a port of its own)
//! moves the clock, scripts agents, and injects faults.

mod api;
pub mod clock;
pub mod config;
mod control;
mod state;

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    net::SocketAddr,
    sync::{Arc, Mutex},
};

use tokio::{net::TcpListener, sync::watch, task::JoinHandle};
use yard_types::{EgressDecision, ErrorCode, LogContainer, SandboxName, Task, TaskId, Time};

use crate::state::{Principal, State, Tenant};
pub use crate::{
    clock::Clock,
    config::{AgentMode, Config, FakeTemplate, Start, TenantConfig, Timing, TokenConfig},
    state::{AgentStep, ApiError},
};

pub type Error = Box<dyn std::error::Error + Send + Sync>;

pub(crate) struct Shared {
    state: Mutex<State>,
    clock: Clock,
    changed: watch::Sender<u64>,
    tokens: HashMap<String, Principal>,
    faults: Mutex<Faults>,
    timing: Timing,
}

#[derive(Clone, Copy, Default)]
struct Faults {
    down: bool,
    delay_ms: u64,
}

impl Shared {
    /// Locks the state, brings it up to the clock, and runs `f`. Anyone waiting hears of any change.
    fn with<R>(&self, f: impl FnOnce(&mut State, Time) -> R) -> R {
        let mut st = self.state.lock().unwrap();
        let now = self.clock.now();
        st.tick(now);
        let r = f(&mut st, now);
        if st.take_dirty() {
            self.changed.send_modify(|v| *v += 1);
        }
        r
    }

    /// Asks `f` each time something changes, until it answers or the fake's clock reaches
    /// `deadline` (`None`).
    async fn wait_until<R>(&self, deadline: Time, mut f: impl FnMut(&mut State, Time) -> Option<R>) -> Option<R> {
        let mut changed = self.changed.subscribe();
        loop {
            match self.with(|st, now| f(st, now).map(Some).or_else(|| (now >= deadline).then_some(None))) {
                Some(answer) => return answer,
                None => {
                    let sleep = self.clock.real_time_until(deadline);
                    tokio::select! {
                        r = changed.changed() => if r.is_err() { return None },
                        _ = sleep_for(sleep) => {}
                    }
                }
            }
        }
    }

    fn poke(&self) {
        self.changed.send_modify(|v| *v += 1);
    }
}

async fn sleep_for(d: Option<std::time::Duration>) {
    match d {
        Some(d) => tokio::time::sleep(d).await,
        None => std::future::pending().await,
    }
}

/// Makes each due thing happen when it's due, so a watcher hears of it without anyone asking.
async fn drive(shared: Arc<Shared>) {
    let mut changed = shared.changed.subscribe();
    loop {
        let next = shared.with(|st, _| st.next_due());
        let sleep = next.and_then(|at| shared.clock.real_time_until(at));
        tokio::select! {
            r = changed.changed() => if r.is_err() { return },
            _ = sleep_for(sleep) => {}
        }
    }
}

/// A running fake: its API on one port, its control surface on another.
pub struct Fake {
    api: SocketAddr,
    control_addr: SocketAddr,
    control: Control,
    tasks: Vec<JoinHandle<()>>,
}

impl Fake {
    /// Starts it on two free ports of 127.0.0.1.
    pub async fn start(config: Config) -> Result<Fake, Error> {
        let localhost = SocketAddr::from(([127, 0, 0, 1], 0));
        Self::start_on(config, localhost, localhost).await
    }

    pub async fn start_on(config: Config, api: SocketAddr, control: SocketAddr) -> Result<Fake, Error> {
        let shared = Arc::new(build(config)?);
        let api_listener = TcpListener::bind(api).await?;
        let control_listener = TcpListener::bind(control).await?;
        let (api, control_addr) = (api_listener.local_addr()?, control_listener.local_addr()?);
        let api_app = api::router(shared.clone());
        let control_app = control::router(shared.clone());
        let tasks = vec![
            tokio::spawn(drive(shared.clone())),
            tokio::spawn(async move {
                let _ = axum::serve(api_listener, api_app).await;
            }),
            tokio::spawn(async move {
                let _ = axum::serve(control_listener, control_app).await;
            }),
        ];
        Ok(Fake { api, control_addr, control: Control { shared }, tasks })
    }

    /// `http://127.0.0.1:PORT`: the API, as a client's base URL.
    pub fn api_url(&self) -> String {
        format!("http://{}", self.api)
    }

    /// `http://127.0.0.1:PORT`: the control surface, over HTTP.
    pub fn control_url(&self) -> String {
        format!("http://{}", self.control_addr)
    }

    pub fn control(&self) -> &Control {
        &self.control
    }
}

impl Drop for Fake {
    fn drop(&mut self) {
        for t in &self.tasks {
            t.abort();
        }
    }
}

fn build(config: Config) -> Result<Shared, Error> {
    if config.timing.event_retention_secs < yard_types::MIN_EVENT_RETENTION_SECS {
        return Err(format!("events must be kept at least {}s", yard_types::MIN_EVENT_RETENTION_SECS).into());
    }
    let mut templates = BTreeMap::new();
    for t in config.templates {
        if templates.insert(t.template.name.clone(), t).is_some() {
            return Err("two templates share a name".into());
        }
    }
    let templates = Arc::new(templates);
    let mut tenants = BTreeMap::new();
    for t in config.tenants {
        if let Some(missing) = t.templates.iter().find(|n| !templates.contains_key(*n)) {
            return Err(format!("tenant {} is allowed template {missing}, which isn't one", t.name).into());
        }
        let allowed: BTreeSet<_> = t.templates.into_iter().collect();
        tenants.insert(t.name.clone(), Tenant::new(templates.clone(), allowed, config.timing, config.agent));
    }
    let mut tokens = HashMap::new();
    for t in config.tokens {
        if !tenants.contains_key(&t.tenant) {
            return Err(format!("a token's tenant {} isn't one", t.tenant).into());
        }
        if t.token.is_empty() || tokens.insert(t.token, Principal { tenant: t.tenant, scopes: t.scopes.into_iter().collect() }).is_some() {
            return Err("tokens must be unique and not empty".into());
        }
    }
    let (changed, _) = watch::channel(0);
    Ok(Shared {
        state: Mutex::new(State { tenants, epoch: uuid::Uuid::new_v4().to_string() }),
        clock: config.clock,
        changed,
        tokens,
        faults: Mutex::new(Faults::default()),
        timing: config.timing,
    })
}

/// The fake's control surface, kept apart from the API: the clock, the agent, and faults. The
/// same is served over HTTP on the control port (see `control_url`).
#[derive(Clone)]
pub struct Control {
    shared: Arc<Shared>,
}

impl Control {
    pub fn now(&self) -> Time {
        self.shared.clock.now()
    }

    /// Moves the clock forward. Everything due by then happens, in order, at the time it was due.
    pub fn advance(&self, by: std::time::Duration) {
        self.shared.clock.advance(by);
        self.shared.with(|_, _| ());
        self.shared.poke();
    }

    /// While down, every API request answers 503 `unavailable`.
    pub fn set_api_down(&self, down: bool) {
        self.shared.faults.lock().unwrap().down = down;
    }

    /// Every API request waits this long (in real time) before it's answered.
    pub fn set_api_delay(&self, delay: std::time::Duration) {
        self.shared.faults.lock().unwrap().delay_ms = delay.as_millis() as u64;
    }

    /// As the controller restarting: events go, and every cursor answers 410.
    pub fn restart(&self) {
        self.shared.with(|st, _| st.restart());
        self.shared.poke();
    }

    fn tenant<R>(&self, tenant: &str, f: impl FnOnce(&mut Tenant, Time) -> Result<R, ApiError>) -> Result<R, ApiError> {
        self.shared.with(|st, now| match st.tenants.get_mut(tenant) {
            Some(t) => f(t, now),
            None => Err(ApiError::new(ErrorCode::NotFound, format!("no tenant {tenant}"))),
        })
    }

    /// The sandbox's next start fails: with its volume made, or before it.
    pub fn fail_next_start(&self, tenant: &str, sandbox: &SandboxName, volume: bool) -> Result<(), ApiError> {
        self.tenant(tenant, |t, _| t.fail_next_start(sandbox, volume))
    }

    /// Its pod dies: `starting` again, with its generation raised.
    pub fn kill_pod(&self, tenant: &str, sandbox: &SandboxName) -> Result<(), ApiError> {
        self.tenant(tenant, |t, now| t.kill_pod(sandbox, now))
    }

    /// Deleted outside the API (`reason: external`), as if its objects were removed.
    pub fn delete_outside(&self, tenant: &str, sandbox: &SandboxName) -> Result<(), ApiError> {
        self.tenant(tenant, |t, now| t.delete_outside(sandbox, now))
    }

    /// A client is active in it: its idle time starts again.
    pub fn touch(&self, tenant: &str, sandbox: &SandboxName) -> Result<(), ApiError> {
        self.tenant(tenant, |t, now| t.touch(sandbox, now))
    }

    /// The task's agent does `step`. Refused (409) when its pod isn't up, or the step can't
    /// follow (done needs the agent seen working first, in the same pod).
    pub fn agent(&self, tenant: &str, task: &TaskId, step: AgentStep) -> Result<Task, ApiError> {
        self.tenant(tenant, |t, now| t.agent_step(task, step, None, now))
    }

    /// The task's agent stops with an error, saying `message`: what a real one's deckhand passes on
    /// from inside the sandbox, so it's text a sandbox shapes.
    pub fn agent_error(&self, tenant: &str, task: &TaskId, message: &str) -> Result<Task, ApiError> {
        self.tenant(tenant, |t, now| t.agent_step(task, AgentStep::Error, Some(message.to_string()), now))
    }

    /// Whether a waiting agent is still there after its sandbox's pod is replaced (default: no).
    pub fn agent_survives_restart(&self, tenant: &str, task: &TaskId, survives: bool) -> Result<(), ApiError> {
        self.tenant(tenant, |t, _| t.agent_survives_restart(task, survives))
    }

    /// The lines the sandbox's logs route answers for `container` (while it has a pod).
    pub fn set_logs(&self, tenant: &str, sandbox: &SandboxName, container: LogContainer, lines: Vec<String>) -> Result<(), ApiError> {
        self.tenant(tenant, |t, _| {
            t.set_logs(sandbox, container, lines);
            Ok(())
        })
    }

    /// The decisions the sandbox's egress route answers.
    pub fn set_egress(&self, tenant: &str, sandbox: &SandboxName, decisions: Vec<EgressDecision>) -> Result<(), ApiError> {
        self.tenant(tenant, |t, _| {
            t.set_egress(sandbox, decisions);
            Ok(())
        })
    }

    /// The bundle the task's bundle route answers: its commits.
    pub fn agent_commits(&self, tenant: &str, task: &TaskId, bundle: Vec<u8>) -> Result<(), ApiError> {
        self.tenant(tenant, |t, _| t.agent_commits(task, bundle))
    }
}
