//! What the controller hears from Kubernetes. Watches are inputs only: each either updates what
//! the controller knows of the cluster (templates, tenants, tokens), or asks the reconciler to look
//! at a sandbox again. None writes a phase itself, except a `YardSandbox` deleted outside, which
//! is a decision like any other.
//!
//! Everything is listed once before the controller serves, so its first answer already knows
//! every sandbox.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::{Arc, RwLock},
};

use futures::{Stream, StreamExt as _};
use k8s_openapi::{
    api::{
        core::v1::{PersistentVolumeClaim, Pod, Secret},
        networking::v1::{NetworkPolicy, NetworkPolicyEgressRule, NetworkPolicyPeer, NetworkPolicyPort, NetworkPolicySpec},
    },
    apimachinery::pkg::{apis::meta::v1::LabelSelector, util::intstr::IntOrString},
};
use kube::{
    Api, ResourceExt as _,
    api::{DeleteParams, DynamicObject, ListParams, ObjectMeta, Patch, PatchParams},
    runtime::{WatchStreamExt as _, watcher},
};
use serde_json::json;
use yard_types::{Phase, SandboxName, TaskId, TemplateName, reasons};

use crate::{
    crd::{YardSandbox, YardTask, YardTemplate, YardTenant},
    ctl::{Config, Ctl, Tenant, log},
    objects::{ROLE_LABEL, SANDBOX_LABEL, TEMPLATE_LABEL, agent_sandbox_resource},
    reconcile::{Queue, saw_pod},
    timers, token,
};

const POLICY_LABEL: &str = "yard.dev/policy";

/// Kubernetes refused to show a tenant's records, or has no namespace for it: no other try will do
/// better until someone changes that.
fn out_of_reach(e: &kube::Error) -> bool {
    matches!(e, kube::Error::Api(s) if s.is_forbidden() || s.is_not_found())
}

/// How often a tenant whose records Kubernetes won't show is tried again.
const LEFT_OUT_RETRY: std::time::Duration = std::time::Duration::from_secs(60);

fn left_out(ns: &str, e: &kube::Error) {
    log(
        "tenant left out",
        json!({"tenant": ns, "error": e.to_string(), "meaning": "its records can't be read, so its tokens are refused (401) until it loads; it's tried again each minute, and loads once its Role is back"}),
    );
}

/// Lists everything once, and builds the controller from it.
pub async fn load(client: kube::Client, cfg: Config) -> anyhow::Result<Arc<Ctl>> {
    let lp = ListParams::default();
    let templates: BTreeMap<TemplateName, _> = Api::<YardTemplate>::all(client.clone())
        .list(&lp)
        .await?
        .into_iter()
        .filter_map(|t| {
            let name = t.name_any().parse().ok()?;
            if let Some(p) = t.spec.problem() {
                log("template left out", json!({"template": t.name_any(), "why": p}));
            }
            Some((name, t.spec))
        })
        .collect();
    let tokens: HashMap<String, token::Record> = Api::<Secret>::namespaced(client.clone(), &cfg.namespace)
        .list(&ListParams::default().labels(token::LABEL))
        .await?
        .iter()
        .filter_map(token::Record::from_secret)
        .map(|r| (r.id.clone(), r))
        .collect();
    let mut tenants = BTreeMap::new();
    for t in Api::<YardTenant>::all(client.clone()).list(&lp).await? {
        let ns = t.name_any();
        let lists = async {
            let records = Api::<YardSandbox>::namespaced(client.clone(), &ns).list(&lp).await?.items;
            let tasks = Api::<YardTask>::namespaced(client.clone(), &ns).list(&lp).await?.items;
            Ok::<_, kube::Error>((records, tasks))
        };
        let (records, tasks) = match lists.await {
            Ok(l) => l,
            // One Yard may no longer reach (its Role gone with the chart's values, its namespace
            // gone) is left out: the controller still starts for the others, and the tenants
            // watch tries it again each minute.
            Err(e) if out_of_reach(&e) => {
                left_out(&ns, &e);
                continue;
            }
            Err(e) => return Err(e.into()),
        };
        log("tenant", json!({"tenant": ns, "templates": t.spec.templates, "sandboxes": records.len(), "tasks": tasks.len()}));
        tenants.insert(ns.clone(), Arc::new(Tenant::new(&ns, t.spec.templates.into_iter().collect(), records, tasks)));
    }
    log("loaded", json!({"templates": templates.len(), "tenants": tenants.len(), "tokens": tokens.len()}));
    let ctl = Arc::new(Ctl {
        client,
        cfg,
        epoch: uuid::Uuid::new_v4().simple().to_string()[..12].to_string(),
        templates: RwLock::new(templates),
        tenants: RwLock::new(tenants),
        tokens: RwLock::new(tokens),
        work: Queue::new(),
        http: reqwest::Client::new(),
        tasks_wake: tokio::sync::Notify::new(),
    });
    ctl.work.start(&ctl);
    Ok(ctl)
}

/// A watch that keeps going: errors are logged, and it starts again.
fn events<K>(api: Api<K>, cfg: watcher::Config) -> impl Stream<Item = watcher::Event<K>> + Send
where
    K: kube::Resource + Clone + serde::de::DeserializeOwned + std::fmt::Debug + Send + 'static,
{
    watcher(api, cfg).default_backoff().filter_map(|e| async move {
        match e {
            Ok(e) => Some(e),
            Err(err) => {
                log("watch", json!({"error": err.to_string()}));
                None
            }
        }
    })
}

/// Starts every watch, each tenant's timers, and a first look at every sandbox.
pub fn start(ctl: &Arc<Ctl>) {
    let tenants: Vec<Arc<Tenant>> = ctl.tenants.read().expect("tenants").values().cloned().collect();
    for t in tenants {
        start_tenant(ctl, t);
    }
    tokio::spawn(templates(ctl.clone()));
    tokio::spawn(tenants_watch(ctl.clone()));
    tokio::spawn(tokens(ctl.clone()));
    tokio::spawn(crate::tasks::run(ctl.clone()));
}

fn start_tenant(ctl: &Arc<Ctl>, t: Arc<Tenant>) {
    tokio::spawn(timers::run(ctl.clone(), t.clone()));
    tokio::spawn(records(ctl.clone(), t.clone()));
    tokio::spawn(task_records(ctl.clone(), t.clone()));
    tokio::spawn(pods(ctl.clone(), t.clone()));
    tokio::spawn(objects(ctl.clone(), t.clone()));
    let (ctl, t) = (ctl.clone(), t.clone());
    tokio::spawn(async move {
        policies(&ctl, &t).await;
        let names: Vec<SandboxName> = t.state.lock().await.records.keys().cloned().collect();
        for name in names {
            ctl.work.push(&t.namespace, &name);
        }
    });
}

async fn templates(ctl: Arc<Ctl>) {
    let mut seen = BTreeSet::new();
    let stream = events(Api::<YardTemplate>::all(ctl.client.clone()), watcher::Config::default());
    tokio::pin!(stream);
    while let Some(e) = stream.next().await {
        let changed = match e {
            watcher::Event::Init => {
                seen.clear();
                false
            }
            watcher::Event::InitApply(t) | watcher::Event::Apply(t) => {
                let Ok(name) = t.name_any().parse::<TemplateName>() else { continue };
                seen.insert(name.clone());
                if let Some(p) = t.spec.problem() {
                    log("template left out", json!({"template": name, "why": p}));
                }
                ctl.templates.write().expect("templates").insert(name, t.spec.clone()) != Some(t.spec)
            }
            watcher::Event::InitDone => {
                let mut templates = ctl.templates.write().expect("templates");
                let before = templates.len();
                templates.retain(|n, _| seen.contains(n));
                templates.len() != before
            }
            watcher::Event::Delete(t) => {
                let Ok(name) = t.name_any().parse::<TemplateName>() else { continue };
                ctl.templates.write().expect("templates").remove(&name).is_some()
            }
        };
        if changed {
            let tenants: Vec<Arc<Tenant>> = ctl.tenants.read().expect("tenants").values().cloned().collect();
            for t in tenants {
                policies(&ctl, &t).await;
                t.tick.notify_one();
            }
        }
    }
}

async fn tenants_watch(ctl: Arc<Ctl>) {
    let stream = events(Api::<YardTenant>::all(ctl.client.clone()), watcher::Config::default());
    tokio::pin!(stream);
    // Tenants that couldn't be loaded, and their templates: tried again each minute.
    let mut waiting: BTreeMap<String, BTreeSet<TemplateName>> = BTreeMap::new();
    let mut retry = tokio::time::interval(LEFT_OUT_RETRY);
    retry.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        let e = tokio::select! {
            e = stream.next() => match e {
                Some(e) => e,
                None => return,
            },
            _ = retry.tick() => {
                for (ns, allowed) in std::mem::take(&mut waiting) {
                    if ctl.tenant(&ns).is_none() && !start_new(&ctl, &ns, allowed.clone()).await {
                        waiting.insert(ns, allowed);
                    }
                }
                continue;
            }
        };
        let (ns, allowed) = match e {
            watcher::Event::InitApply(t) | watcher::Event::Apply(t) => (t.name_any(), t.spec.templates.into_iter().collect::<BTreeSet<_>>()),
            // A tenant taken away keeps its records, and may start nothing.
            watcher::Event::Delete(t) => (t.name_any(), BTreeSet::new()),
            _ => continue,
        };
        waiting.remove(&ns);
        let existing = ctl.tenant(&ns);
        match existing {
            Some(t) => {
                let changed = *t.allowed.read().expect("allowed") != allowed;
                if changed {
                    log("tenant", json!({"tenant": ns, "templates": allowed}));
                    *t.allowed.write().expect("allowed") = allowed;
                    policies(&ctl, &t).await;
                    t.tick.notify_one();
                }
            }
            None if !allowed.is_empty() && !start_new(&ctl, &ns, allowed.clone()).await => {
                waiting.insert(ns, allowed);
            }
            None => {}
        }
    }
}

/// Loads a tenant that isn't loaded, and starts it. False if Kubernetes wouldn't show its records.
async fn start_new(ctl: &Arc<Ctl>, ns: &str, allowed: BTreeSet<TemplateName>) -> bool {
    let lists = async {
        let records = Api::<YardSandbox>::namespaced(ctl.client.clone(), ns).list(&ListParams::default()).await?.items;
        let tasks = Api::<YardTask>::namespaced(ctl.client.clone(), ns).list(&ListParams::default()).await?.items;
        Ok::<_, kube::Error>((records, tasks))
    };
    let (records, tasks) = match lists.await {
        Ok(l) => l,
        Err(e) => {
            left_out(ns, &e);
            return false;
        }
    };
    log("tenant", json!({"tenant": ns, "templates": allowed, "sandboxes": records.len(), "tasks": tasks.len()}));
    let t = Arc::new(Tenant::new(ns, allowed, records, tasks));
    ctl.tenants.write().expect("tenants").insert(ns.to_string(), t.clone());
    start_tenant(ctl, t);
    true
}

async fn tokens(ctl: Arc<Ctl>) {
    let mut seen = BTreeSet::new();
    let api = Api::<Secret>::namespaced(ctl.client.clone(), &ctl.cfg.namespace);
    let stream = events(api, watcher::Config::default().labels(token::LABEL));
    tokio::pin!(stream);
    while let Some(e) = stream.next().await {
        match e {
            watcher::Event::Init => seen.clear(),
            watcher::Event::InitApply(s) | watcher::Event::Apply(s) => {
                if let Some(r) = token::Record::from_secret(&s) {
                    seen.insert(r.id.clone());
                    ctl.tokens.write().expect("tokens").insert(r.id.clone(), r);
                }
            }
            watcher::Event::InitDone => ctl.tokens.write().expect("tokens").retain(|id, _| seen.contains(id)),
            // Deleting a token's Secret revokes it.
            watcher::Event::Delete(s) => {
                if let Some(id) = s.name_any().strip_prefix("yard-token-") {
                    ctl.tokens.write().expect("tokens").remove(id);
                }
            }
        }
    }
}

fn sandbox_of(meta: &ObjectMeta) -> Option<SandboxName> {
    meta.labels.as_ref()?.get(SANDBOX_LABEL)?.parse().ok()
}

/// The tenant's records: one deleted outside (`kubectl delete`) is deleted, reason `external`;
/// the finalizer keeps the object until its retention is over.
async fn records(ctl: Arc<Ctl>, t: Arc<Tenant>) {
    let stream = events(Api::<YardSandbox>::namespaced(ctl.client.clone(), &t.namespace), watcher::Config::default());
    tokio::pin!(stream);
    while let Some(e) = stream.next().await {
        let (obj, gone) = match e {
            watcher::Event::InitApply(o) | watcher::Event::Apply(o) => (o, false),
            watcher::Event::Delete(o) => (o, true),
            _ => continue,
        };
        let Ok(name) = obj.name_any().parse::<SandboxName>() else { continue };
        let uid = obj.status.uid.clone();
        if gone {
            vanished(&ctl, &t, &name, &uid).await;
        } else if obj.metadata.deletion_timestamp.is_some() {
            let r = ctl
                .act(&t, |tx| {
                    if tx.get(&name).is_some_and(|r| r.status.uid == uid && r.status.phase != Phase::Deleted) {
                        log("deleted outside", json!({"tenant": t.namespace, "sandbox": name}));
                        tx.delete(&name, reasons::EXTERNAL);
                    }
                    Ok(())
                })
                .await;
            if let Err(e) = r {
                log("deleted outside", json!({"tenant": t.namespace, "sandbox": name, "error": e.body.error.message}));
            }
        }
        ctl.work.push(&t.namespace, &name);
    }
}

/// The tenant's tasks: one deleted outside (`kubectl delete`) is the operator's to remove. While
/// it's unfinished it's canceled, reason `external`; its record goes once nothing is owed its
/// agent (an interrupt deckhand couldn't be told yet). One gone altogether (its finalizer taken
/// off by hand) is gone from memory too.
async fn task_records(ctl: Arc<Ctl>, t: Arc<Tenant>) {
    let stream = events(Api::<YardTask>::namespaced(ctl.client.clone(), &t.namespace), watcher::Config::default());
    tokio::pin!(stream);
    while let Some(e) = stream.next().await {
        let (obj, gone) = match e {
            watcher::Event::InitApply(o) | watcher::Event::Apply(o) => (o, false),
            watcher::Event::Delete(o) => (o, true),
            _ => continue,
        };
        let Ok(id) = obj.name_any().parse::<TaskId>() else { continue };
        let uid = obj.status.uid.clone();
        if gone {
            let mut st = t.state.lock().await;
            if st.tasks.get(&id).is_some_and(|r| r.status.uid == uid) {
                log("task record gone outside", json!({"tenant": t.namespace, "task": id}));
                st.tasks.remove(&id);
            }
        } else if obj.metadata.deletion_timestamp.is_some() {
            // Memory learns it's being deleted: what lets the record go looks there.
            if let Some(r) = t.state.lock().await.tasks.get_mut(&id).filter(|r| r.status.uid == uid && r.metadata.deletion_timestamp.is_none()) {
                log("task deleted outside", json!({"tenant": t.namespace, "task": id, "phase": r.status.phase}));
                r.metadata.deletion_timestamp = obj.metadata.deletion_timestamp.clone();
            }
            let r = ctl.act(&t, |tx| tx.task_deleted_outside(&id, &uid)).await;
            if let Err(e) = r {
                log("task deleted outside", json!({"tenant": t.namespace, "task": id, "error": e.body.error.message}));
            }
        }
    }
}

/// A record gone from Kubernetes altogether (its finalizer taken off by hand): memory says it's
/// deleted, as far as anyone can tell, and drops it after retention.
async fn vanished(ctl: &Arc<Ctl>, t: &Arc<Tenant>, name: &SandboxName, uid: &str) {
    {
        let mut st = t.state.lock().await;
        if !st.records.get(name).is_some_and(|r| r.status.uid == uid) {
            return;
        }
        log("record gone outside", json!({"tenant": t.namespace, "sandbox": name}));
        st.gone_outside(name, crate::store::now());
    }
    // Its tasks go with it, as they do with any deleted sandbox.
    if let Err(e) = ctl
        .act(t, |tx| {
            tx.fail_tasks(name, yard_types::task_reasons::SANDBOX_DELETED);
            Ok(())
        })
        .await
    {
        log("record gone outside", json!({"tenant": t.namespace, "sandbox": name, "error": e.body.error.message}));
    }
    t.changed.send_modify(|n| *n += 1);
    t.tick.notify_one();
    ctl.work.push(&t.namespace, name);
}

async fn pods(ctl: Arc<Ctl>, t: Arc<Tenant>) {
    let stream = events(Api::<Pod>::namespaced(ctl.client.clone(), &t.namespace), watcher::Config::default().labels(&format!("{ROLE_LABEL}=sandbox")));
    tokio::pin!(stream);
    while let Some(e) = stream.next().await {
        let (pod, gone) = match e {
            watcher::Event::InitApply(p) | watcher::Event::Apply(p) => (p, false),
            watcher::Event::Delete(p) => (p, true),
            _ => continue,
        };
        let Some(name) = sandbox_of(&pod.metadata) else { continue };
        saw_pod(&t, &name, (!gone).then_some(&pod));
        ctl.work.push(&t.namespace, &name);
    }
}

/// Its `Sandbox` objects and volumes: any change is a reason to look again.
async fn objects(ctl: Arc<Ctl>, t: Arc<Tenant>) {
    let sandboxes = events(Api::<DynamicObject>::namespaced_with(ctl.client.clone(), &t.namespace, &agent_sandbox_resource()), watcher::Config::default().labels(SANDBOX_LABEL))
        .filter_map(|e| async move { touched(e).map(|o| o.metadata) });
    let volumes = events(Api::<PersistentVolumeClaim>::namespaced(ctl.client.clone(), &t.namespace), watcher::Config::default().labels(SANDBOX_LABEL))
        .filter_map(|e| async move { touched(e).map(|o| o.metadata) });
    let stream = futures::stream::select(sandboxes, volumes);
    tokio::pin!(stream);
    while let Some(meta) = stream.next().await {
        if let Some(name) = sandbox_of(&meta) {
            ctl.work.push(&t.namespace, &name);
        }
    }
}

fn touched<K>(e: watcher::Event<K>) -> Option<K> {
    match e {
        watcher::Event::InitApply(o) | watcher::Event::Apply(o) | watcher::Event::Delete(o) => Some(o),
        _ => None,
    }
}

/// The network policies for a template's `egress.services`: one per template the tenant is
/// allowed, with one rule per service, selecting that template's pods. A sandbox of another
/// template, whatever labels its client gave it, isn't selected: a client's labels never reach a
/// pod.
pub async fn policies(ctl: &Arc<Ctl>, t: &Arc<Tenant>) {
    let api: Api<NetworkPolicy> = Api::namespaced(ctl.client.clone(), &t.namespace);
    let allowed = t.allowed.read().expect("allowed").clone();
    let wanted: BTreeMap<String, NetworkPolicy> = {
        let templates = ctl.templates.read().expect("templates");
        allowed
            .iter()
            .filter_map(|n| templates.get(n).filter(|s| !s.egress.services.is_empty()).map(|s| (n, s)))
            .map(|(n, s)| (format!("yard-services-{n}"), service_policy(n, s)))
            .collect()
    };
    for (name, policy) in &wanted {
        let r = api.patch(name, &PatchParams::apply("yard-controller").force(), &Patch::Apply(policy)).await;
        if let Err(e) = r {
            log("network policy", json!({"tenant": t.namespace, "policy": name, "error": e.to_string()}));
        }
    }
    match api.list(&ListParams::default().labels(POLICY_LABEL)).await {
        Ok(l) => {
            for p in l {
                let name = p.name_any();
                if !wanted.contains_key(&name) {
                    let _ = api.delete(&name, &DeleteParams::default()).await;
                }
            }
        }
        Err(e) => log("network policy", json!({"tenant": t.namespace, "error": e.to_string()})),
    }
}

fn service_policy(name: &TemplateName, t: &crate::crd::YardTemplateSpec) -> NetworkPolicy {
    let rules = t
        .egress
        .services
        .iter()
        .map(|s| NetworkPolicyEgressRule {
            to: Some(vec![NetworkPolicyPeer {
                namespace_selector: Some(LabelSelector {
                    match_labels: Some(BTreeMap::from([("kubernetes.io/metadata.name".to_string(), s.namespace.clone())])),
                    match_expressions: None,
                }),
                pod_selector: Some(LabelSelector { match_labels: Some(s.selector.clone()), match_expressions: None }),
                ip_block: None,
            }]),
            ports: Some(vec![NetworkPolicyPort { protocol: Some("TCP".into()), port: Some(IntOrString::Int(s.port as i32)), end_port: None }]),
        })
        .collect();
    NetworkPolicy {
        metadata: ObjectMeta {
            name: Some(format!("yard-services-{name}")),
            labels: Some(BTreeMap::from([(POLICY_LABEL.to_string(), "services".to_string())])),
            ..ObjectMeta::default()
        },
        spec: Some(NetworkPolicySpec {
            pod_selector: Some(LabelSelector {
                match_labels: Some(BTreeMap::from([(ROLE_LABEL.to_string(), "sandbox".to_string()), (TEMPLATE_LABEL.to_string(), name.to_string())])),
                match_expressions: None,
            }),
            policy_types: Some(vec!["Egress".into()]),
            egress: Some(rules),
            ingress: None,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn api(code: u16, reason: &str) -> kube::Error {
        kube::Error::Api(kube::core::Status::failure("x", reason).with_code(code).boxed())
    }

    #[test]
    fn a_tenant_out_of_reach_is_left_out_and_anything_else_stops_the_start() {
        assert!(out_of_reach(&api(403, "Forbidden")), "its Role gone");
        assert!(out_of_reach(&api(404, "NotFound")), "its namespace gone");
        assert!(!out_of_reach(&api(500, "InternalError")), "Kubernetes in trouble: a restart tries again");
        assert!(!out_of_reach(&api(429, "TooManyRequests")));
        assert!(!out_of_reach(&kube::Error::LinesCodecMaxLineLengthExceeded), "not an answer from Kubernetes");
    }
}
