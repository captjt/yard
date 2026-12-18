//! The controller's shared state: its settings, the cluster's templates, the tenants and the
//! tokens, and each tenant's memory behind its one lock.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration as StdDuration, Instant},
};

use kube::{
    Api,
    api::{DeleteParams, Patch, PatchParams, PostParams},
};
use serde_json::{Value, json};
use yard_server::ApiError;
use yard_types::{Sandbox, SandboxName, TemplateName, Time};

use crate::{
    crd::{YardSandbox, YardTask, YardTemplateSpec},
    objects::PodConfig,
    store::{Record, Rules, Step, TenantState, Tx, WriteError, Writer, commit, now},
    token,
};

/// One JSON line on stderr. Never a token, a file's contents, or anything a client sent as a
/// file.
pub fn log(msg: &str, fields: Value) {
    let mut v = json!({ "time": jiff::Timestamp::now().to_string(), "msg": msg });
    if let (Some(o), Some(f)) = (v.as_object_mut(), fields.as_object()) {
        o.extend(f.clone());
    }
    eprintln!("{v}");
}

/// A Kubernetes error, said without its message: for anything to do with a Secret, whose
/// message could quote what it holds.
pub fn kube_said(e: &kube::Error) -> String {
    match e {
        kube::Error::Api(s) => format!("{} {}", s.code, s.reason),
        _ => "no answer".into(),
    }
}

#[derive(Debug, Clone)]
pub struct Config {
    /// Yard's own namespace: tokens, the Lease, yard-egress.
    pub namespace: String,
    pub listen: std::net::SocketAddr,
    pub event_retention: StdDuration,
    /// How long a finished task's record is kept: 7 days, shorter only for tests.
    pub task_retention: StdDuration,
    pub wake_timeout: StdDuration,
    pub pods: PodConfig,
    /// Who holds the Lease: the pod's name.
    pub holder: String,
}

/// What a sandbox's pod is doing, as the pod watch last saw it.
#[derive(Debug, Clone, Default)]
pub struct PodSeen {
    pub pod_uid: String,
    pub ip: Option<String>,
    /// Its containers' restarts, when it became ready: more is a restart.
    pub restarts_at_ready: Option<i32>,
}

pub struct Tenant {
    pub namespace: String,
    pub allowed: RwLock<BTreeSet<TemplateName>>,
    /// The lock: decisions and the `YardSandbox` writes, nothing slow.
    pub state: tokio::sync::Mutex<TenantState>,
    /// Moves after every commit: long polls and held connections wait on it.
    pub changed: tokio::sync::watch::Sender<u64>,
    /// Wakes the tenant's timers.
    pub tick: tokio::sync::Notify,
    /// One request at a time per name for what reads and writes a sandbox's Secret.
    names: Mutex<HashMap<SandboxName, Arc<tokio::sync::Mutex<()>>>>,
    pub pods: Mutex<HashMap<SandboxName, PodSeen>>,
    /// Bundles on their way in or out, by sandbox, and when each began.
    transfers: Mutex<HashMap<SandboxName, BTreeMap<u64, Instant>>>,
    next_transfer: AtomicU64,
    /// Tasks an API cancel is on, by uid (how many at once): it marks them itself.
    cancels: Mutex<HashMap<String, usize>>,
}

/// The longest a bundle on its way holds its sandbox up, and the longest deckhand has to take
/// one in: a client that stops reading or sending doesn't keep a sandbox up for good.
pub const TRANSFER_LIMIT: StdDuration = StdDuration::from_secs(15 * 60);

/// A bundle on its way in or out of a sandbox: while it lasts (up to [`TRANSFER_LIMIT`]) the
/// sandbox is busy, as it is while a task is at work.
pub struct Transfer {
    t: Arc<Tenant>,
    name: SandboxName,
    id: u64,
}

/// An API cancel on its way: while it lasts, deckhand's word that the task was canceled is the
/// cancel's own, not a cancel in the sandbox.
pub struct Canceling {
    t: Arc<Tenant>,
    uid: String,
}

impl Drop for Canceling {
    fn drop(&mut self) {
        let mut all = self.t.cancels.lock().expect("cancels");
        if let Some(n) = all.get_mut(&self.uid) {
            *n -= 1;
            if *n == 0 {
                all.remove(&self.uid);
            }
        }
    }
}

impl Drop for Transfer {
    fn drop(&mut self) {
        let mut all = self.t.transfers.lock().expect("transfers");
        if let Some(m) = all.get_mut(&self.name) {
            m.remove(&self.id);
            if m.is_empty() {
                all.remove(&self.name);
            }
        }
    }
}

pub struct Ctl {
    pub client: kube::Client,
    pub cfg: Config,
    /// New at each start: a cursor from before answers 410.
    pub epoch: String,
    pub templates: RwLock<BTreeMap<TemplateName, YardTemplateSpec>>,
    pub tenants: RwLock<BTreeMap<String, Arc<Tenant>>>,
    pub tokens: RwLock<HashMap<String, token::Record>>,
    pub work: crate::reconcile::Queue,
    pub http: reqwest::Client,
    /// Wakes the task work: every commit might give a task something to do.
    pub tasks_wake: tokio::sync::Notify,
}

/// The writer of `YardSandbox` and `YardTask` records: Kubernetes.
pub struct KubeWriter {
    pub client: kube::Client,
}

fn write_error(e: kube::Error) -> WriteError {
    match &e {
        kube::Error::Api(s) if s.is_already_exists() => WriteError::AlreadyExists,
        kube::Error::Api(s) if s.is_conflict() => WriteError::Conflict,
        _ => WriteError::Other(e.to_string()),
    }
}

impl Writer for KubeWriter {
    async fn create<R: Record>(&self, record: &R) -> Result<R, WriteError> {
        let api: Api<R> = Api::namespaced(self.client.clone(), record.meta().namespace.as_deref().unwrap_or_default());
        api.create(&PostParams::default(), record).await.map_err(write_error)
    }

    async fn replace<R: Record>(&self, record: &R) -> Result<R, WriteError> {
        let api: Api<R> = Api::namespaced(self.client.clone(), record.meta().namespace.as_deref().unwrap_or_default());
        api.replace(record.meta().name.as_deref().unwrap_or_default(), &PostParams::default(), record).await.map_err(write_error)
    }

    async fn get<R: Record>(&self, namespace: &str, name: &str) -> Result<Option<R>, WriteError> {
        let api: Api<R> = Api::namespaced(self.client.clone(), namespace);
        api.get_opt(name).await.map_err(write_error)
    }

    async fn remove<R: Record>(&self, record: &R) -> Result<(), WriteError> {
        let api: Api<R> = Api::namespaced(self.client.clone(), record.meta().namespace.as_deref().unwrap_or_default());
        let name = record.meta().name.as_deref().unwrap_or_default();
        let gone = |r: Result<(), kube::Error>| match r {
            Err(kube::Error::Api(s)) if s.is_not_found() => Ok(()),
            r => r.map_err(write_error),
        };
        gone(api.patch(name, &PatchParams::default(), &Patch::Merge(json!({"metadata": {"finalizers": null}}))).await.map(|_| ()))?;
        gone(api.delete(name, &DeleteParams::background()).await.map(|_| ()))
    }
}

impl Tenant {
    pub fn new(namespace: &str, allowed: BTreeSet<TemplateName>, records: Vec<YardSandbox>, tasks: Vec<YardTask>) -> Self {
        Tenant {
            namespace: namespace.into(),
            allowed: RwLock::new(allowed),
            state: tokio::sync::Mutex::new(TenantState::new(namespace, records, tasks)),
            changed: tokio::sync::watch::Sender::new(0),
            tick: tokio::sync::Notify::new(),
            names: Mutex::new(HashMap::new()),
            pods: Mutex::new(HashMap::new()),
            transfers: Mutex::new(HashMap::new()),
            next_transfer: AtomicU64::new(0),
            cancels: Mutex::new(HashMap::new()),
        }
    }

    /// Notes an API cancel of the task by that uid, until it's marked (or given up).
    pub fn canceling(self: &Arc<Self>, uid: &str) -> Canceling {
        *self.cancels.lock().expect("cancels").entry(uid.to_string()).or_default() += 1;
        Canceling { t: self.clone(), uid: uid.into() }
    }

    pub fn is_canceling(&self, uid: &str) -> bool {
        self.cancels.lock().expect("cancels").contains_key(uid)
    }

    pub fn transfer(self: &Arc<Self>, name: &SandboxName) -> Transfer {
        let id = self.next_transfer.fetch_add(1, Ordering::Relaxed);
        self.transfers.lock().expect("transfers").entry(name.clone()).or_default().insert(id, Instant::now());
        Transfer { t: self.clone(), name: name.clone(), id }
    }

    /// Whether a bundle is on its way in or out, begun within [`TRANSFER_LIMIT`].
    pub fn transferring(&self, name: &SandboxName) -> bool {
        self.transfers.lock().expect("transfers").get(name).is_some_and(|m| m.values().any(|at| at.elapsed() < TRANSFER_LIMIT))
    }

    /// The lock on one name, for a request that reads or writes its Secret.
    pub async fn lock_name(&self, name: &SandboxName) -> tokio::sync::OwnedMutexGuard<()> {
        let m = self.names.lock().expect("names").entry(name.clone()).or_default().clone();
        m.lock_owned().await
    }

    /// Whether a request holds the name's lock: the reconciler then leaves its Secret alone.
    pub fn name_busy(&self, name: &SandboxName) -> bool {
        self.names.lock().expect("names").get(name).is_some_and(|m| m.try_lock().is_err())
    }

    pub fn pod(&self, name: &SandboxName) -> Option<PodSeen> {
        self.pods.lock().expect("pods").get(name).cloned()
    }
}

impl Ctl {
    pub fn tenant(&self, namespace: &str) -> Option<Arc<Tenant>> {
        self.tenants.read().expect("tenants").get(namespace).cloned()
    }

    pub fn writer(&self) -> KubeWriter {
        KubeWriter { client: self.client.clone() }
    }

    /// Reads a tenant's memory under its lock, with the rules a view needs.
    pub async fn read<T>(&self, t: &Tenant, f: impl FnOnce(&TenantState, &Rules) -> T) -> T {
        let st = t.state.lock().await;
        let templates = self.templates.read().expect("templates");
        let allowed = t.allowed.read().expect("allowed");
        f(&st, &Rules { templates: &templates, allowed: &allowed, retention: self.cfg.event_retention })
    }

    /// Decides under the tenant's lock, commits, and lets everything waiting on the tenant know.
    pub async fn act<T>(&self, t: &Tenant, f: impl FnOnce(&mut Tx) -> Result<T, ApiError>) -> Result<T, ApiError> {
        self.act_then(t, f, |_, _| ()).await.map(|(out, ())| out)
    }

    /// As [`Ctl::act`], and reads the memory after the commit, under the same lock.
    pub async fn act_then<T, U>(&self, t: &Tenant, f: impl FnOnce(&mut Tx) -> Result<T, ApiError>, after: impl FnOnce(&TenantState, &Rules) -> U) -> Result<(T, U), ApiError> {
        let mut st = t.state.lock().await;
        let at = now();
        let (out, steps, activity) = {
            let templates = self.templates.read().expect("templates");
            let allowed = t.allowed.read().expect("allowed");
            let rules = Rules { templates: &templates, allowed: &allowed, retention: self.cfg.event_retention };
            let mut tx = Tx::new(&st, &rules, at);
            let out = f(&mut tx)?;
            (out, tx.steps, tx.activity)
        };
        for (name, seen) in activity {
            let e = st.active.entry(name).or_insert(seen);
            *e = (*e).max(seen);
        }
        if steps.is_empty() {
            let after = {
                let templates = self.templates.read().expect("templates");
                let allowed = t.allowed.read().expect("allowed");
                after(&st, &Rules { templates: &templates, allowed: &allowed, retention: self.cfg.event_retention })
            };
            return Ok((out, after));
        }
        let mut touched: BTreeSet<SandboxName> = BTreeSet::new();
        for s in &steps {
            match s {
                Step::Sandbox { name, record, event } => {
                    touched.insert(name.clone());
                    if let (Some(r), Some(_)) = (record, event) {
                        log("sandbox", json!({"tenant": t.namespace, "sandbox": name, "phase": r.status.phase, "reason": r.status.reason, "generation": r.status.generation}));
                    }
                }
                // Never the prompt: it isn't a secret, but it's the client's, and not for logs.
                Step::Task { id, record: Some(r), event: true } => {
                    log("task", json!({"tenant": t.namespace, "task": id, "sandbox": r.spec.sandbox, "phase": r.status.phase, "reason": r.status.reason}));
                }
                Step::Task { .. } => {}
            }
        }
        let result = commit(&mut st, &self.writer(), at, steps).await;
        let after = {
            let templates = self.templates.read().expect("templates");
            let allowed = t.allowed.read().expect("allowed");
            after(&st, &Rules { templates: &templates, allowed: &allowed, retention: self.cfg.event_retention })
        };
        drop(st);
        if let Err(e) = &result {
            log("a change wasn't written", json!({"tenant": t.namespace, "error": e.body.error.message}));
        }
        t.changed.send_modify(|n| *n += 1);
        t.tick.notify_one();
        self.tasks_wake.notify_one();
        for name in touched {
            self.work.push(&t.namespace, &name);
        }
        result.map(|_| (out, after))
    }

    /// Decides, commits, and answers the sandbox as it is then.
    pub async fn act_view(&self, t: &Tenant, name: &SandboxName, f: impl FnOnce(&mut Tx) -> Result<(), ApiError>) -> Result<Sandbox, ApiError> {
        let ((), view) = self.act_then(t, f, |st, rules| st.sandbox(rules, name)).await?;
        view
    }

    /// Activity: a connection to its Rex, or deckhand saying it's busy. Written to the record at
    /// most once a minute, so a restart keeps it to within that.
    pub async fn touch(&self, t: &Tenant, name: &SandboxName, at: Time) {
        let write = {
            let mut st = t.state.lock().await;
            let Some(r) = st.records.get(name) else { return };
            let written = r.status.active_at;
            let seen = st.active.entry(name.clone()).or_insert(at);
            *seen = (*seen).max(at);
            let seen = *seen;
            written.is_none_or(|w| w.secs_until(seen) >= 60)
        };
        if write {
            let _ = self
                .act(t, |tx| {
                    if tx.get(name).is_some_and(|r| r.status.phase == yard_types::Phase::Ready && r.status.active_at.is_none_or(|w| w < at)) {
                        tx.note(name, |s| s.active_at = Some(at));
                    }
                    Ok(())
                })
                .await;
        }
    }
}
