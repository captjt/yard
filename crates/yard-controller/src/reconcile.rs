//! Making Kubernetes match the records, one sandbox at a time, outside the tenant's lock: its
//! `Sandbox` (and so its pod), its volume and its Secret, from what its record says. What it sees
//! (a pod ready, a pod gone, a start that can't succeed, a volume deleted outside) goes back
//! through the lock as a decision.
//!
//! Level-triggered: it reads what's there each time and does the next thing, so a missed watch
//! event, a failed call or a restart costs a little time and nothing else. Each sandbox is looked
//! at whenever a decision touches it, a watch sees one of its objects move, and every 30 s.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration as StdDuration,
};

use k8s_openapi::api::core::v1::{PersistentVolumeClaim, Pod, Secret};
use kube::{
    Api,
    api::{DeleteParams, DynamicObject, PostParams, Preconditions},
};
use serde_json::json;
use yard_types::{Phase, SandboxName, VolumeState, reasons};

use crate::{
    crd::YardSandbox,
    ctl::{Ctl, PodSeen, Tenant, log},
    objects::{self, DECKHAND, SANDBOX_LABEL, agent_sandbox_resource, is_own, pvc_name, secret_name},
};

#[derive(Clone, Copy, PartialEq)]
enum Run {
    Running,
    /// Asked for again while running: once more after.
    Again,
}

type Key = (String, SandboxName);

/// The sandboxes to look at. Each is looked at by one task at a time; one asked for while it's
/// being looked at is looked at once more after.
#[derive(Clone)]
pub struct Queue {
    inner: Arc<QueueInner>,
}

struct QueueInner {
    running: Mutex<HashMap<Key, Run>>,
    ctl: std::sync::OnceLock<std::sync::Weak<Ctl>>,
}

impl Queue {
    pub fn new() -> Self {
        Queue { inner: Arc::new(QueueInner { running: Mutex::new(HashMap::new()), ctl: std::sync::OnceLock::new() }) }
    }

    pub fn start(&self, ctl: &Arc<Ctl>) {
        let _ = self.inner.ctl.set(Arc::downgrade(ctl));
    }

    pub fn push(&self, namespace: &str, name: &SandboxName) {
        let key = (namespace.to_string(), name.clone());
        {
            let mut running = self.inner.running.lock().expect("queue");
            match running.get(&key) {
                Some(_) => {
                    running.insert(key, Run::Again);
                    return;
                }
                None => running.insert(key.clone(), Run::Running),
            };
        }
        let Some(ctl) = self.inner.ctl.get().and_then(|w| w.upgrade()) else {
            self.inner.running.lock().expect("queue").remove(&key);
            return;
        };
        let inner = self.inner.clone();
        tokio::spawn(async move {
            loop {
                let again = match ctl.tenant(&key.0) {
                    Some(t) => match reconcile(&ctl, &t, &key.1).await {
                        Ok(later) => later,
                        Err(f) => {
                            // Refused: the tenant's wait, and its log line, not one a sandbox.
                            let rest = if f.refused {
                                t.refused(&f.text).max(StdDuration::from_secs(5))
                            } else {
                                log("reconcile", json!({"tenant": key.0, "sandbox": key.1, "error": f.text}));
                                StdDuration::from_secs(5)
                            };
                            // It rests holding its place: a push meanwhile (a decision, a watch)
                            // only asks for one more look after, never one at once.
                            tokio::time::sleep(rest).await;
                            inner.running.lock().expect("queue").insert(key.clone(), Run::Running);
                            continue;
                        }
                    },
                    None => None,
                };
                {
                    let mut running = inner.running.lock().expect("queue");
                    if running.get(&key) == Some(&Run::Again) {
                        running.insert(key.clone(), Run::Running);
                        continue;
                    }
                    running.remove(&key);
                }
                if let Some(after) = again {
                    let q = Queue { inner: inner.clone() };
                    let key = key.clone();
                    tokio::spawn(async move {
                        tokio::time::sleep(after).await;
                        q.push(&key.0, &key.1);
                    });
                }
                return;
            }
        });
    }
}

type R = Result<Option<StdDuration>, Failure>;

/// Why a look at a sandbox stopped short, and whether it was Kubernetes refusing the tenant.
pub struct Failure {
    text: String,
    refused: bool,
}

impl From<String> for Failure {
    fn from(text: String) -> Self {
        Failure { text, refused: false }
    }
}

fn refused(err: &kube::Error) -> bool {
    matches!(err, kube::Error::Api(s) if s.is_forbidden())
}

const SOON: Option<StdDuration> = Some(StdDuration::from_millis(500));

fn e(what: &str, err: kube::Error) -> Failure {
    Failure { refused: refused(&err), text: format!("{what}: {err}") }
}

/// Deletes it, ignoring one that's gone already; only the object with this Kubernetes uid, so a
/// newer one made meanwhile is left alone.
async fn delete<K>(api: &Api<K>, name: &str, k8s_uid: Option<&str>) -> Result<(), Failure>
where
    K: kube::Resource + Clone + serde::de::DeserializeOwned + std::fmt::Debug,
{
    let dp = DeleteParams { preconditions: k8s_uid.map(|u| Preconditions { uid: Some(u.into()), resource_version: None }), ..DeleteParams::background() };
    match api.delete(name, &dp).await {
        Ok(_) => Ok(()),
        Err(kube::Error::Api(s)) if s.is_not_found() || s.is_conflict() => Ok(()),
        Err(err) => Err(Failure { refused: refused(&err), text: format!("deleting {name}: {}", crate::ctl::kube_said(&err)) }),
    }
}

/// Deletes a sandbox's Secret as it was read: a request that wrote it meanwhile (a takeover
/// replaces it in place, keeping its uid) changed its resourceVersion, so it's left alone.
async fn delete_secret(api: &Api<Secret>, name: &SandboxName, read: &Secret) -> Result<(), Failure> {
    let preconditions = Preconditions { uid: read.metadata.uid.clone(), resource_version: read.metadata.resource_version.clone() };
    match api.delete(&secret_name(name), &DeleteParams { preconditions: Some(preconditions), ..DeleteParams::background() }).await {
        Ok(_) => Ok(()),
        Err(kube::Error::Api(s)) if s.is_not_found() || s.is_conflict() => Ok(()),
        Err(err) => Err(Failure { refused: refused(&err), text: format!("deleting its Secret: {}", crate::ctl::kube_said(&err)) }),
    }
}

/// Why a pod can't start, when waiting won't fix it: Kubernetes' own words.
pub fn hopeless(pod: &Pod) -> Option<String> {
    const FATAL: [&str; 8] = [
        "ErrImagePull",
        "ImagePullBackOff",
        "ErrImageNeverPull",
        "InvalidImageName",
        "CreateContainerConfigError",
        "CreateContainerError",
        "RunContainerError",
        "CrashLoopBackOff",
    ];
    let status = pod.status.as_ref()?;
    if status.phase.as_deref() == Some("Failed") {
        return Some(format!("its pod failed: {}", status.message.clone().unwrap_or_default()));
    }
    for c in status.container_statuses.iter().flatten().chain(status.init_container_statuses.iter().flatten()) {
        if let Some(w) = c.state.as_ref().and_then(|s| s.waiting.as_ref())
            && let Some(reason) = w.reason.as_deref().filter(|r| FATAL.contains(r))
        {
            return Some(format!("container {}: {reason}: {}", c.name, w.message.clone().unwrap_or_default()).trim_end_matches(": ").to_string());
        }
    }
    None
}

/// Restarts of the template's containers: deckhand is Yard's, and its restart changes nothing a
/// client has.
fn restarts(pod: &Pod) -> i32 {
    pod.status.as_ref().map(|s| s.container_statuses.iter().flatten().filter(|c| c.name != DECKHAND).map(|c| c.restart_count).sum()).unwrap_or(0)
}

pub fn is_ready(pod: &Pod) -> bool {
    pod.metadata.deletion_timestamp.is_none()
        && pod.status.as_ref().and_then(|s| s.conditions.as_ref()).is_some_and(|cs| cs.iter().any(|c| c.type_ == "Ready" && c.status == "True"))
}

/// Notes what the pod watch saw, for the gateway's address and the restart check.
pub fn saw_pod(t: &Tenant, name: &SandboxName, pod: Option<&Pod>) {
    let mut pods = t.pods.lock().expect("pods");
    match pod {
        Some(p) if p.metadata.deletion_timestamp.is_none() => {
            let uid = p.metadata.uid.clone().unwrap_or_default();
            let ip = p.status.as_ref().and_then(|s| s.pod_ip.clone());
            let e = pods.entry(name.clone()).or_default();
            if e.pod_uid != uid {
                *e = PodSeen { pod_uid: uid, ip, restarts_at_ready: None };
            } else {
                e.ip = ip;
            }
            if is_ready(p) && e.restarts_at_ready.is_none() {
                e.restarts_at_ready = Some(restarts(p));
            }
        }
        _ => {
            pods.remove(name);
        }
    }
}

pub async fn reconcile(ctl: &Arc<Ctl>, t: &Arc<Tenant>, name: &SandboxName) -> R {
    let ns = t.namespace.as_str();
    let record: Option<YardSandbox> = t.state.lock().await.records.get(name).cloned();
    let sandboxes: Api<DynamicObject> = Api::namespaced_with(ctl.client.clone(), ns, &agent_sandbox_resource());
    let pvcs: Api<PersistentVolumeClaim> = Api::namespaced(ctl.client.clone(), ns);
    let secrets: Api<Secret> = Api::namespaced(ctl.client.clone(), ns);
    let pods: Api<Pod> = Api::namespaced(ctl.client.clone(), ns);
    let sbx = sandboxes.get_opt(name.as_str()).await.map_err(|err| e("reading its Sandbox", err))?;
    let pvc = pvcs.get_opt(&pvc_name(name)).await.map_err(|err| e("reading its volume", err))?;

    let Some(record) = record else {
        // No record: nothing of the name is left, unless a request is making it now.
        if t.name_busy(name) {
            return Ok(SOON);
        }
        if let Some(s) = &sbx {
            delete(&sandboxes, name.as_str(), s.metadata.uid.as_deref()).await?;
        }
        if let Some(p) = pvc.as_ref().filter(|p| p.metadata.labels.as_ref().is_some_and(|l| l.contains_key(SANDBOX_LABEL))) {
            delete(&pvcs, &pvc_name(name), p.metadata.uid.as_deref()).await?;
        }
        if let Some(s) = secrets.get_opt(&secret_name(name)).await.map_err(|err| format!("reading its Secret: {}", crate::ctl::kube_said(&err)))? {
            delete_secret(&secrets, name, &s).await?;
        }
        return Ok(None);
    };
    let st = &record.status;
    let uid = st.uid.as_str();
    let old_sbx = sbx.as_ref().filter(|s| !is_own(&s.metadata, uid));
    let old_pvc = pvc.as_ref().filter(|p| !is_own(&p.metadata, uid));
    let own_pvc = pvc.as_ref().filter(|p| is_own(&p.metadata, uid));
    let deleting = |m: &k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta| m.deletion_timestamp.is_some();

    match st.phase {
        Phase::Queued => {
            if let Some(s) = &sbx {
                delete(&sandboxes, name.as_str(), s.metadata.uid.as_deref()).await?;
            }
            if let Some(p) = old_pvc {
                delete(&pvcs, &pvc_name(name), p.metadata.uid.as_deref()).await?;
            }
            Ok(None)
        }
        Phase::Starting | Phase::Ready => {
            // An earlier sandbox of the name goes first, volume and all.
            if let Some(s) = old_sbx {
                delete(&sandboxes, name.as_str(), s.metadata.uid.as_deref()).await?;
                return Ok(SOON);
            }
            if let Some(p) = old_pvc {
                delete(&pvcs, &pvc_name(name), p.metadata.uid.as_deref()).await?;
                return Ok(SOON);
            }
            // A volume it had, deleted outside: the sandbox is deleted.
            if st.volume_bound && own_pvc.is_none_or(|p| deleting(&p.metadata)) {
                return volume_lost(ctl, t, name, &record).await;
            }
            // The template is read only to make what's missing: a running sandbox whose template
            // has gone carries on, and its next start fails.
            let template = ctl.templates.read().expect("templates").get(&record.spec.template).cloned();
            macro_rules! template_or_stop {
                () => {
                    match &template {
                        Some(found) => found,
                        None if st.phase == Phase::Ready => return restart(ctl, t, name, st.generation).await,
                        None => return fail(ctl, t, name, st.generation, &format!("template {} isn't on this cluster any more", record.spec.template)).await,
                    }
                };
            }
            match own_pvc {
                None => {
                    let template = template_or_stop!();
                    match pvcs.create(&PostParams::default(), &objects::pvc(name, ns, uid, template)).await {
                        Ok(_) => {}
                        Err(kube::Error::Api(s)) if s.is_already_exists() => {}
                        Err(err) => return Err(e("making its volume", err)),
                    }
                    return Ok(SOON);
                }
                Some(p) if !st.volume_bound && p.status.as_ref().and_then(|s| s.phase.as_deref()) == Some("Bound") => {
                    let generation = st.generation;
                    ctl.act(t, |tx| {
                        if tx.get(name).is_some_and(|r| r.status.uid == uid && r.status.generation == generation) {
                            tx.note(name, |s| s.volume_bound = true);
                        }
                        Ok(())
                    })
                    .await
                    .map_err(|err| err.body.error.message)?;
                }
                Some(_) => {}
            }
            match &sbx {
                // A pause's pod is still stopping: a resume waits for it.
                Some(s) if deleting(&s.metadata) => return Ok(SOON),
                Some(_) => {}
                None if st.phase == Phase::Ready => {
                    // Its Sandbox was deleted outside: a restart.
                    log("sandbox object gone", json!({"tenant": ns, "sandbox": name}));
                    return restart(ctl, t, name, st.generation).await;
                }
                None => {
                    let template = template_or_stop!();
                    let obj = match objects::sandbox(&ctl.cfg.pods, &record, template) {
                        Ok(o) => o,
                        Err(why) => return fail(ctl, t, name, st.generation, &why).await,
                    };
                    match sandboxes.create(&PostParams::default(), &obj).await {
                        Ok(_) => {}
                        Err(kube::Error::Api(s)) if s.is_already_exists() => {}
                        Err(err) => return Err(e("making its Sandbox", err)),
                    }
                    return Ok(SOON);
                }
            }
            let pod = pods.get_opt(name.as_str()).await.map_err(|err| e("reading its pod", err))?.filter(|p| is_own(&p.metadata, uid));
            saw_pod(t, name, pod.as_ref());
            match st.phase {
                Phase::Starting => {
                    let Some(pod) = pod.filter(|p| !deleting(&p.metadata)) else { return Ok(Some(StdDuration::from_secs(5))) };
                    if is_ready(&pod) {
                        let (generation, pod_uid) = (st.generation, pod.metadata.uid.clone().unwrap_or_default());
                        // Restarts from here on are a restart of this start.
                        if let Some(seen) = t.pods.lock().expect("pods").get_mut(name) {
                            seen.restarts_at_ready = Some(restarts(&pod));
                        }
                        // `ready` waits for the tasks that were waiting in the earlier pod to be
                        // settled, so a task still `waiting` then has its agent back at its
                        // question. None waiting: no wait at all.
                        let carried = ctl.read(t, |st, _| st.carried(name, generation)).await;
                        let settled = match pod.status.as_ref().and_then(|s| s.pod_ip.clone()) {
                            Some(ip) if !carried.is_empty() => {
                                let started = std::time::Instant::now();
                                let at = crate::deckhand::At { ip, sandbox: st.uid.clone() };
                                let settled = crate::tasks::settle(ctl, &at, &carried).await;
                                log(
                                    "tasks settled",
                                    json!({"tenant": ns, "sandbox": name, "waiting": carried.len(), "still_waiting": settled.waiting.len(), "ms": started.elapsed().as_millis() as u64}),
                                );
                                settled
                            }
                            _ => Default::default(),
                        };
                        ctl.act(t, |tx| {
                            if tx.become_ready(name, generation, &pod_uid) {
                                tx.settle_tasks(name, &settled);
                            }
                            Ok(())
                        })
                        .await
                        .map_err(|err| err.body.error.message)?;
                        return Ok(None);
                    }
                    if let Some(why) = hopeless(&pod) {
                        return fail(ctl, t, name, st.generation, &why).await;
                    }
                    Ok(Some(StdDuration::from_secs(5)))
                }
                _ => {
                    let seen = t.pod(name);
                    let replaced = match &pod {
                        None => true,
                        Some(p) => {
                            deleting(&p.metadata)
                                || p.metadata.uid.as_deref() != st.pod_uid.as_deref()
                                || matches!(p.status.as_ref().and_then(|s| s.phase.as_deref()), Some("Failed" | "Succeeded"))
                                || seen.and_then(|s| s.restarts_at_ready).is_some_and(|before| restarts(p) > before)
                        }
                    };
                    if replaced {
                        log("pod gone or restarted", json!({"tenant": ns, "sandbox": name}));
                        return restart(ctl, t, name, st.generation).await;
                    }
                    Ok(None)
                }
            }
        }
        Phase::Paused | Phase::Released | Phase::Failed => {
            if let Some(s) = sbx.as_ref().filter(|s| !deleting(&s.metadata)) {
                delete(&sandboxes, name.as_str(), s.metadata.uid.as_deref()).await?;
            }
            if let Some(p) = old_pvc.filter(|p| !deleting(&p.metadata)) {
                delete(&pvcs, &pvc_name(name), p.metadata.uid.as_deref()).await?;
            }
            match st.volume {
                // Only a volume it had can be lost: one paused before its volume was made has
                // it made at its next start.
                VolumeState::Kept if st.volume_bound && own_pvc.is_none_or(|p| deleting(&p.metadata)) => volume_lost(ctl, t, name, &record).await,
                VolumeState::Kept => Ok(None),
                _ => {
                    if let Some(p) = own_pvc.filter(|p| !deleting(&p.metadata)) {
                        delete(&pvcs, &pvc_name(name), p.metadata.uid.as_deref()).await?;
                    }
                    Ok(None)
                }
            }
        }
        Phase::Deleted => {
            if let Some(s) = &sbx {
                delete(&sandboxes, name.as_str(), s.metadata.uid.as_deref()).await?;
            }
            if let Some(p) = pvc.as_ref().filter(|p| !deleting(&p.metadata)) {
                delete(&pvcs, &pvc_name(name), p.metadata.uid.as_deref()).await?;
            }
            if !t.name_busy(name)
                && let Some(s) = secrets.get_opt(&secret_name(name)).await.map_err(|err| format!("reading its Secret: {}", crate::ctl::kube_said(&err)))?
                && is_own(&s.metadata, uid)
            {
                delete_secret(&secrets, name, &s).await?;
            }
            Ok(None)
        }
    }
}

async fn restart(ctl: &Arc<Ctl>, t: &Arc<Tenant>, name: &SandboxName, generation: u64) -> R {
    ctl.act(t, |tx| {
        if tx.get(name).is_some_and(|r| r.status.generation == generation && r.status.phase.has_pod()) {
            tx.restart(name);
        }
        Ok(())
    })
    .await
    .map_err(|err| err.body.error.message)?;
    Ok(SOON)
}

async fn fail(ctl: &Arc<Ctl>, t: &Arc<Tenant>, name: &SandboxName, generation: u64, why: &str) -> R {
    ctl.act(t, |tx| {
        if tx.get(name).is_some_and(|r| r.status.generation == generation && r.status.phase == Phase::Starting) {
            tx.fail_start(name, reasons::START_FAILED, why);
        }
        Ok(())
    })
    .await
    .map_err(|err| err.body.error.message)?;
    Ok(SOON)
}

async fn volume_lost(ctl: &Arc<Ctl>, t: &Arc<Tenant>, name: &SandboxName, record: &YardSandbox) -> R {
    log("volume deleted outside", json!({"tenant": t.namespace, "sandbox": name}));
    let uid = record.status.uid.clone();
    ctl.act(t, |tx| {
        if tx.get(name).is_some_and(|r| r.status.uid == uid && r.status.phase != Phase::Deleted) {
            tx.delete(name, reasons::EXTERNAL);
        }
        Ok(())
    })
    .await
    .map_err(|err| err.body.error.message)?;
    Ok(SOON)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pod(v: serde_json::Value) -> Pod {
        serde_json::from_value(v).unwrap()
    }

    #[test]
    fn a_start_is_hopeless_only_for_what_waiting_wont_fix() {
        let waiting = |reason: &str| {
            pod(json!({"status": {"phase": "Pending", "containerStatuses": [{
                "name": "rex", "image": "x", "imageID": "", "ready": false, "restartCount": 0,
                "state": {"waiting": {"reason": reason, "message": "Kubernetes' words"}},
            }]}}))
        };
        assert_eq!(hopeless(&waiting("ErrImagePull")).as_deref(), Some("container rex: ErrImagePull: Kubernetes' words"));
        assert!(hopeless(&waiting("CrashLoopBackOff")).is_some());
        assert!(hopeless(&waiting("ContainerCreating")).is_none());
        assert!(hopeless(&waiting("PodInitializing")).is_none());
        assert!(hopeless(&pod(json!({"status": {"phase": "Pending"}}))).is_none());
    }

    #[test]
    fn only_the_templates_containers_restarts_count() {
        let p = pod(json!({"status": {"containerStatuses": [
            {"name": "rex", "image": "x", "imageID": "", "ready": true, "restartCount": 1},
            {"name": "deckhand", "image": "x", "imageID": "", "ready": true, "restartCount": 5},
        ]}}));
        assert_eq!(restarts(&p), 1);
    }
}
