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
    /// Kubernetes refusing this tenant's changes, and how long its own work waits between tries.
    refusals: Mutex<Refusals>,
}

/// The first wait after Kubernetes refuses a tenant's change, and the longest.
const REFUSED_FIRST: StdDuration = StdDuration::from_secs(5);
const REFUSED_MOST: StdDuration = StdDuration::from_secs(60);

/// A tenant whose changes Kubernetes refuses (its Role taken away, a webhook saying no): its own
/// work (timers, idle checks, the look at each sandbox) waits 5 s between tries, doubling to a
/// minute each time a try after a whole wait is refused again. One tenant's never slows another's,
/// and a client's request is never held back by it: it's tried at once and gets its error.
#[derive(Default)]
struct Refusals {
    since: Option<Instant>,
    /// When the wait last changed, and when the log last said so.
    stepped: Option<Instant>,
    told: Option<Instant>,
    wait: StdDuration,
    count: u64,
}

/// What a refusal or an acceptance has the log say, if anything.
#[derive(Debug, PartialEq)]
enum Say {
    Refused,
    StillRefused,
    Accepted { refused_for: StdDuration, count: u64 },
}

impl Refusals {
    /// One more refusal at `now`: the log says when it starts, at each longer wait, and at most
    /// once a minute after, never once a refusal.
    fn refused(&mut self, now: Instant) -> Option<Say> {
        self.count += 1;
        let Some(stepped) = self.stepped else {
            self.since = Some(now);
            self.stepped = Some(now);
            self.wait = REFUSED_FIRST;
            self.told = Some(now);
            return Some(Say::Refused);
        };
        // A refusal a whole wait after the last step is the next step. Refusals within a wait (each
        // sandbox's look, the timers, coming in turn) are one: they never hold the wait back.
        if now.duration_since(stepped) >= self.wait && self.wait < REFUSED_MOST {
            self.wait = (self.wait * 2).min(REFUSED_MOST);
            self.stepped = Some(now);
            self.told = Some(now);
            return Some(Say::StillRefused);
        }
        if self.told.is_none_or(|t| now.duration_since(t) >= REFUSED_MOST) {
            self.told = Some(now);
            return Some(Say::StillRefused);
        }
        None
    }

    /// A change Kubernetes took: the waits end.
    fn accepted(&mut self, now: Instant) -> Option<Say> {
        let since = self.since?;
        let count = self.count;
        *self = Refusals::default();
        Some(Say::Accepted { refused_for: now.duration_since(since), count })
    }

    fn wait(&self) -> StdDuration {
        if self.since.is_some() { self.wait } else { StdDuration::ZERO }
    }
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
            refusals: Mutex::new(Refusals::default()),
        }
    }

    /// Kubernetes refused one of this tenant's changes, or a look at one of its sandboxes: how long
    /// its own work waits before trying again.
    pub fn refused(&self, error: &str) -> StdDuration {
        let mut r = self.refusals.lock().expect("refusals");
        match r.refused(Instant::now()) {
            Some(Say::Refused) => log("tenant refused", json!({"tenant": self.namespace, "error": error, "next_try_in_secs": r.wait().as_secs()})),
            Some(_) => log("tenant still refused", json!({"tenant": self.namespace, "error": error, "refusals": r.count, "next_try_in_secs": r.wait().as_secs()})),
            None => {}
        }
        r.wait()
    }

    /// One of this tenant's changes went through.
    pub fn accepted(&self) {
        let said = self.refusals.lock().expect("refusals").accepted(Instant::now());
        if let Some(Say::Accepted { refused_for, count }) = said {
            log("tenant accepted again", json!({"tenant": self.namespace, "refused_for_secs": refused_for.as_secs(), "refusals": count}));
        }
    }

    /// How long this tenant's own work waits between tries: none unless Kubernetes is refusing it.
    pub fn refused_wait(&self) -> StdDuration {
        self.refusals.lock().expect("refusals").wait()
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
        let refused = result.is_err() && st.refused;
        let after = {
            let templates = self.templates.read().expect("templates");
            let allowed = t.allowed.read().expect("allowed");
            after(&st, &Rules { templates: &templates, allowed: &allowed, retention: self.cfg.event_retention })
        };
        drop(st);
        match &result {
            Ok(_) => t.accepted(),
            // The tenant's refusal is logged once, not each change.
            Err(e) if refused => {
                t.refused(&e.body.error.message);
            }
            Err(e) => log("a change wasn't written", json!({"tenant": t.namespace, "error": e.body.error.message})),
        }
        t.changed.send_modify(|n| *n += 1);
        // Refused: nothing's woken, or the timers, the tasks and the look at each sandbox would try
        // the same change again at once, and be refused again, thousands of times a second. They
        // come back to it after the tenant's wait (the timers' resync looks at every sandbox).
        if !refused {
            t.tick.notify_one();
            self.tasks_wake.notify_one();
            for name in touched {
                self.work.push(&t.namespace, &name);
            }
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

#[cfg(test)]
mod tests {
    use super::*;

    const S: StdDuration = StdDuration::from_secs(1);

    #[test]
    fn a_tenants_refusals_are_told_when_they_start_at_each_longer_wait_and_when_they_end() {
        let t0 = Instant::now();
        let mut r = Refusals::default();
        assert_eq!(r.wait(), StdDuration::ZERO, "nothing refused: no wait");
        assert_eq!(r.refused(t0), Some(Say::Refused));
        assert_eq!(r.wait(), 5 * S);
        // Refusals that come together (each sandbox, the timers) are one step, and told once.
        for _ in 0..1000 {
            assert_eq!(r.refused(t0 + S), None);
        }
        assert_eq!(r.wait(), 5 * S);
        // Each try after a whole wait that's refused again: a longer wait, told.
        let mut at = t0 + S;
        let mut waits = vec![];
        for _ in 0..6 {
            at += r.wait();
            let said = r.refused(at);
            waits.push((r.wait().as_secs(), said.is_some()));
        }
        assert_eq!(waits, [(10, true), (20, true), (40, true), (60, true), (60, true), (60, true)], "at the cap, told at most once a minute");
        assert_eq!(r.refused(at + 10 * S), None, "not again within the minute");
        let said = r.accepted(at + 20 * S);
        assert_eq!(said, Some(Say::Accepted { refused_for: at + 20 * S - t0, count: 1008 }));
        assert_eq!(r.wait(), StdDuration::ZERO);
        assert_eq!(r.accepted(at + 30 * S), None, "a change taken when nothing was refused says nothing");
    }

    /// On kind, two sandboxes' looks and the timers, each refused in turn a few seconds apart, held
    /// the wait at 20 s when a step needed a whole wait since the last refusal.
    #[test]
    fn refusals_coming_in_turn_still_reach_a_minute() {
        let t0 = Instant::now();
        let mut r = Refusals::default();
        let mut told = 0;
        for k in 0..60 {
            told += usize::from(r.refused(t0 + 3 * k * S).is_some());
        }
        assert_eq!(r.wait(), 60 * S, "5, 10, 20, 40 and 60 s in 3 minutes");
        assert!(told <= 7, "told {told} times");
    }
}
