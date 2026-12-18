//! What happens with time, per tenant: a start that runs past its template's `start_timeout`,
//! idle pausing, `release_after`, `ttl`, and how long deleted records, finished tasks and events
//! are kept.
//!
//! Idle: a sandbox with a task not yet delivered, `delivered` or `working` is held awake. Otherwise it's paused
//! once nothing has happened in it for its `idle.after`, or for `idle.waiting_after` while an
//! agent in it waits on a person (a task `waiting`, or any agent deckhand sees blocked).
//! deckhand is asked before a pause, with the template's `ignore_clients` and `probes`: busy, or
//! no answer, keeps it up.
//!
//! Every deadline is worked out from the times in the records (`phase_at`, `ready_at`,
//! `active_at`), so a restart keeps them. The loop sleeps until the next one, or until a commit
//! wakes it. Each tick also admits the queues and puts right what a commit stopped part way left
//! of tasks (see [`Tx::repair_tasks`]), in case a step that should have was never written, and
//! every 30 s asks the reconciler to look at every sandbox.

use std::{
    collections::HashSet,
    sync::{Arc, Mutex},
    time::{Duration as StdDuration, Instant},
};

use serde_json::json;
use yard_types::{DEFAULT_START_TIMEOUT, Phase, SandboxName, TaskId, TemplateIdle, Time, reasons};

use crate::{
    ctl::{Ctl, Tenant, log},
    deckhand,
    store::{Rules, TenantState, Tx, now, plus},
    tasks,
};

/// Something due.
#[derive(Debug, Clone)]
enum Due {
    StartTimeout { generation: u64 },
    Release,
    Ttl,
    Drop,
}

/// A ready sandbox whose idle time is up, as the decision to check it saw it.
#[derive(Debug, Clone)]
struct IdleCheck {
    name: SandboxName,
    uid: String,
    generation: u64,
    active: Option<Time>,
    idle: TemplateIdle,
}

pub async fn run(ctl: Arc<Ctl>, t: Arc<Tenant>) {
    let checking: Arc<Mutex<HashSet<SandboxName>>> = Arc::default();
    let mut resynced = Instant::now();
    loop {
        let (next, refused) = tick(&ctl, &t, &checking).await;
        if resynced.elapsed() > StdDuration::from_secs(30) {
            resynced = Instant::now();
            let names: Vec<SandboxName> = t.state.lock().await.records.keys().cloned().collect();
            for name in names {
                ctl.work.push(&t.namespace, &name);
            }
        }
        if let Some(wait) = refused_wait(&t, refused) {
            // A change Kubernetes refused (its Role taken away, a webhook) is tried again after
            // this tenant's wait, not at once: what's due stays due.
            tokio::time::sleep(wait).await;
            continue;
        }
        let wait = next.map(|at| StdDuration::from_secs_f64((at.0 - now().0).as_secs_f64().max(0.0))).unwrap_or(StdDuration::from_secs(30)).min(StdDuration::from_secs(30));
        tokio::select! {
            _ = tokio::time::sleep(wait.max(StdDuration::from_millis(20))) => {}
            _ = t.tick.notified() => {}
        }
    }
}

/// How long it may sit idle now: none while a task holds it, `waiting_after` while an agent waits.
fn idle_for(state: &TenantState, name: &SandboxName, idle: &TemplateIdle) -> Option<yard_types::Duration> {
    let (held, task_waiting) = state.task_hold(name);
    if held {
        return None;
    }
    let waiting = task_waiting || state.agents_waiting.contains(name);
    if waiting { idle.waiting_after } else { idle.after }.duration()
}

fn due_at(rules: &Rules, state: &TenantState, name: &SandboxName, r: &crate::crd::YardSandbox, active: Option<Time>) -> Option<(Time, Option<Due>)> {
    let st = &r.status;
    let idle = r.spec.idle.resolve(&rules.idle(&r.spec.template));
    match st.phase {
        Phase::Starting => {
            let timeout = rules.templates.get(&r.spec.template).map_or(DEFAULT_START_TIMEOUT, |t| t.start_timeout());
            Some((st.phase_at.plus(timeout), Some(Due::StartTimeout { generation: st.generation })))
        }
        Phase::Ready => idle_for(state, name, &idle).map(|d| (active.unwrap_or(st.phase_at).plus(d), None)),
        Phase::Paused => idle.release_after.duration().map(|d| (st.phase_at.plus(d), Some(Due::Release))),
        Phase::Released | Phase::Failed => r.spec.ttl.unwrap_or(yard_types::Limit::After(yard_types::DEFAULT_TTL)).duration().map(|d| (st.phase_at.plus(d), Some(Due::Ttl))),
        Phase::Deleted => Some((plus(st.phase_at, rules.retention), Some(Due::Drop))),
        Phase::Queued => None,
    }
}

/// Does what's due; when the next thing is.
/// What's due, done; when the next thing is due, and whether Kubernetes refused the change.
async fn tick(ctl: &Arc<Ctl>, t: &Arc<Tenant>, checking: &Arc<Mutex<HashSet<SandboxName>>>) -> (Option<Time>, bool) {
    let at = now();
    let (due, idle, admit, next, drop) = {
        let mut st = t.state.lock().await;
        let mut next = st.prune(at, ctl.cfg.event_retention);
        let templates = ctl.templates.read().expect("templates");
        let allowed = t.allowed.read().expect("allowed");
        let rules = Rules { templates: &templates, allowed: &allowed, retention: ctl.cfg.event_retention };
        let (mut due, mut idle) = (vec![], vec![]);
        for (name, r) in &st.records {
            let active = st.active_at(name);
            let Some((when, what)) = due_at(&rules, &st, name, r, active) else { continue };
            if when > at {
                next = Some(next.map_or(when, |n: Time| n.min(when)));
                continue;
            }
            match what {
                Some(d) => due.push((name.clone(), r.status.phase_at, d)),
                None => idle.push(IdleCheck {
                    name: name.clone(),
                    uid: r.status.uid.clone(),
                    generation: r.status.generation,
                    active,
                    idle: r.spec.idle.resolve(&rules.idle(&r.spec.template)),
                }),
            }
        }
        let keep = ctl.cfg.task_retention.max(ctl.cfg.event_retention);
        let (drop, task_next) = tasks::retention(&st, at, keep);
        if let Some(n) = task_next {
            next = Some(next.map_or(n, |m: Time| m.min(n)));
        }
        let admit = {
            let mut tx = Tx::new(&st, &rules, at);
            tx.admit_all();
            tx.repair_tasks();
            !tx.steps.is_empty()
        };
        (due, idle, admit, next, drop)
    };
    let mut refused = false;
    if !due.is_empty() || admit || !drop.is_empty() {
        let r = ctl
            .act(t, |tx| {
                tx.admit_all();
                for (id, what) in tx.repair_tasks() {
                    log("repaired", json!({"tenant": t.namespace, "task": id, "why": what}));
                }
                for (name, phase_at, d) in &due {
                    // Only if it's as it was when this was worked out.
                    let Some(r) = tx.get(name) else { continue };
                    if r.status.phase_at != *phase_at {
                        continue;
                    }
                    match (d, r.status.phase) {
                        (Due::StartTimeout { generation }, Phase::Starting) if r.status.generation == *generation => {
                            let timeout = tx.start_timeout(name);
                            tx.fail_start(name, reasons::START_TIMEOUT, &format!("it wasn't ready within its template's start_timeout of {timeout}"));
                        }
                        (Due::Release, Phase::Paused) => tx.stop_pod(name, Phase::Released, reasons::RELEASE_AFTER),
                        (Due::Ttl, Phase::Released | Phase::Failed) => tx.delete(name, reasons::TTL),
                        (Due::Drop, Phase::Deleted) => tx.drop_record(name),
                        _ => {}
                    }
                }
                for (id, uid) in &drop {
                    drop_task(tx, id, uid);
                }
                Ok(())
            })
            .await;
        if let Err(e) = r {
            // A refusal is the tenant's line ("tenant refused"), not one a tick.
            if t.refused_wait().is_zero() {
                log("timers", json!({"tenant": t.namespace, "error": e.body.error.message}));
            }
            refused = true;
        }
    }
    for check in idle {
        if !checking.lock().expect("checking").insert(check.name.clone()) {
            continue;
        }
        let (ctl, t, checking) = (ctl.clone(), t.clone(), checking.clone());
        tokio::spawn(async move {
            let name = check.name.clone();
            if idle_check(&ctl, &t, check).await {
                tokio::time::sleep(t.refused_wait()).await;
            }
            checking.lock().expect("checking").remove(&name);
            t.tick.notify_one();
        });
    }
    (next, refused)
}

/// A finished task whose retention is over: its record goes.
fn drop_task(tx: &mut Tx, id: &TaskId, uid: &str) {
    if tx.task_get(id).is_some_and(|t| t.status.uid == uid && t.status.phase.is_finished()) {
        tx.drop_task(id);
    }
}

/// Asks deckhand, outside the lock, then decides under it: only if nothing moved meanwhile (its
/// phase, its generation, and its last activity: a connection may have woken or touched it), and
/// only if it's been idle for its whole idle time. Whether Kubernetes refused the change.
async fn idle_check(ctl: &Arc<Ctl>, t: &Arc<Tenant>, check: IdleCheck) -> bool {
    let name = &check.name;
    let seen = match t.pod(name).and_then(|p| p.ip) {
        Some(ip) => deckhand::activity(ctl, &deckhand::At { ip, sandbox: check.uid.clone() }, &check.idle).await,
        None => Err("no address for its pod yet".into()),
    };
    if let Err(e) = &seen {
        // A deckhand that doesn't answer counts as busy, as a probe does.
        log("idle check", json!({"tenant": t.namespace, "sandbox": name, "error": e}));
    }
    let busy = seen.as_ref().map_or(true, |a| a.busy);
    // A bundle on its way holds a pause off, but isn't activity: reading one is a read, and
    // nothing that polls keeps a sandbox up.
    let transferring = t.transferring(name);
    if let Ok(a) = &seen {
        let mut st = t.state.lock().await;
        if a.waiting {
            st.agents_waiting.insert(name.clone());
        } else {
            st.agents_waiting.remove(name);
        }
    }
    let waiting = seen.as_ref().is_ok_and(|a| a.waiting);
    let r = ctl
        .act(t, |tx| {
            let Some(r) = tx.get(name) else { return Ok(false) };
            if r.status.phase != Phase::Ready || r.status.generation != check.generation || tx.active_at(name) != check.active {
                return Ok(false);
            }
            let at = tx.now;
            let (held, task_waiting) = tx.state().task_hold(name);
            if busy || held {
                tx.saw_activity(name, at);
                return Ok(true);
            }
            // deckhand's word, so never later than now: a time to come would keep it up for good.
            if let Some(last) = seen.as_ref().ok().and_then(|a| a.last_activity) {
                tx.saw_activity(name, Time(last.min(at.0)));
            }
            let idle = tx.idle(name);
            let after = idle.and_then(|i| if waiting || task_waiting { i.waiting_after } else { i.after }.duration());
            let since = tx.active_at(name).unwrap_or(at);
            if after.is_some_and(|d| since.plus(d) <= at) && !transferring {
                tx.stop_pod(name, Phase::Paused, reasons::IDLE);
            }
            Ok(false)
        })
        .await;
    match r {
        // Busy: written now and then, so a restart doesn't forget it.
        Ok(true) => ctl.touch(t, name, now()).await,
        Ok(false) => {}
        Err(e) => {
            if t.refused_wait().is_zero() {
                log("idle check", json!({"tenant": t.namespace, "sandbox": name, "error": e.body.error.message}));
            }
            return true;
        }
    }
    false
}

/// After a tick: how long the timers wait before the next, if Kubernetes refused its change (the
/// tenant's own wait, never another's); none if it didn't.
fn refused_wait(t: &Tenant, refused: bool) -> Option<StdDuration> {
    refused.then(|| t.refused_wait().max(StdDuration::from_secs(1)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tenant(ns: &str) -> Tenant {
        Tenant::new(ns, Default::default(), vec![], vec![])
    }

    #[test]
    fn one_tenants_refusals_never_slow_anothers_timers() {
        let (a, b) = (tenant("a"), tenant("b"));
        for _ in 0..5 {
            a.refused("forbidden");
        }
        assert_eq!(refused_wait(&a, true), Some(StdDuration::from_secs(5)), "refusals together are one step");
        assert_eq!(refused_wait(&b, false), None, "b's timers run when due");
        assert_eq!(b.refused_wait(), StdDuration::ZERO);
        a.accepted();
        assert_eq!(a.refused_wait(), StdDuration::ZERO);
    }
}
