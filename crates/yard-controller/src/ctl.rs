//! The controller's shared state: its settings, the cluster's templates, the tenants and the
//! tokens, and each tenant's memory behind its one lock.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::{Arc, Mutex, RwLock},
    time::Duration as StdDuration,
};

use kube::{
    Api,
    api::{DeleteParams, Patch, PatchParams, PostParams},
};
use serde_json::{Value, json};
use yard_server::ApiError;
use yard_types::{Sandbox, SandboxName, TemplateName, Time};

use crate::{
    crd::{YardSandbox, YardTemplateSpec},
    objects::PodConfig,
    store::{Rules, TenantState, Tx, WriteError, Writer, commit, now},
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
}

/// The `YardSandbox` writer: Kubernetes.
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
    async fn create(&self, record: &YardSandbox) -> Result<YardSandbox, WriteError> {
        let api: Api<YardSandbox> = Api::namespaced(self.client.clone(), record.metadata.namespace.as_deref().unwrap_or_default());
        api.create(&PostParams::default(), record).await.map_err(write_error)
    }

    async fn replace(&self, record: &YardSandbox) -> Result<YardSandbox, WriteError> {
        let api: Api<YardSandbox> = Api::namespaced(self.client.clone(), record.metadata.namespace.as_deref().unwrap_or_default());
        api.replace(record.metadata.name.as_deref().unwrap_or_default(), &PostParams::default(), record).await.map_err(write_error)
    }

    async fn get(&self, namespace: &str, name: &str) -> Result<Option<YardSandbox>, WriteError> {
        let api: Api<YardSandbox> = Api::namespaced(self.client.clone(), namespace);
        api.get_opt(name).await.map_err(write_error)
    }

    async fn remove(&self, record: &YardSandbox) -> Result<(), WriteError> {
        let api: Api<YardSandbox> = Api::namespaced(self.client.clone(), record.metadata.namespace.as_deref().unwrap_or_default());
        let name = record.metadata.name.as_deref().unwrap_or_default();
        let gone = |r: Result<(), kube::Error>| match r {
            Err(kube::Error::Api(s)) if s.is_not_found() => Ok(()),
            r => r.map_err(write_error),
        };
        gone(api.patch(name, &PatchParams::default(), &Patch::Merge(json!({"metadata": {"finalizers": null}}))).await.map(|_| ()))?;
        gone(api.delete(name, &DeleteParams::background()).await.map(|_| ()))
    }
}

impl Tenant {
    pub fn new(namespace: &str, allowed: BTreeSet<TemplateName>, records: Vec<YardSandbox>) -> Self {
        Tenant {
            namespace: namespace.into(),
            allowed: RwLock::new(allowed),
            state: tokio::sync::Mutex::new(TenantState::new(namespace, records)),
            changed: tokio::sync::watch::Sender::new(0),
            tick: tokio::sync::Notify::new(),
            names: Mutex::new(HashMap::new()),
            pods: Mutex::new(HashMap::new()),
        }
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
        let touched: BTreeSet<SandboxName> = steps.iter().map(|s| s.name.clone()).collect();
        for s in steps.iter().filter(|s| s.event.is_some()) {
            if let Some(r) = &s.record {
                log("sandbox", json!({"tenant": t.namespace, "sandbox": s.name, "phase": r.status.phase, "reason": r.status.reason, "generation": r.status.generation}));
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
