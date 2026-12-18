//! What happens with time, per tenant: a start that runs past its template's `start_timeout`,
//! idle pausing, `release_after`, `ttl`, and how long deleted records and events are kept.
//!
//! Every deadline is worked out from the times in the records (`phase_at`, `ready_at`,
//! `active_at`), so a restart keeps them. The loop sleeps until the next one, or until a commit
//! wakes it. Each tick also admits the queues, in case a step that should have was never written,
//! and every 30 s asks the reconciler to look at every sandbox.

use std::{
    collections::HashSet,
    sync::{Arc, Mutex},
    time::{Duration as StdDuration, Instant},
};

use serde::Deserialize;
use serde_json::json;
use yard_types::{DEFAULT_START_TIMEOUT, Phase, SandboxName, Time, reasons};

use crate::{
    ctl::{Ctl, Tenant, log},
    objects::DECKHAND_PORT,
    store::{Rules, Tx, now, plus},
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
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct IdleCheck {
    name: SandboxName,
    generation: u64,
    active: Option<Time>,
}

pub async fn run(ctl: Arc<Ctl>, t: Arc<Tenant>) {
    let checking: Arc<Mutex<HashSet<SandboxName>>> = Arc::default();
    let mut resynced = Instant::now();
    loop {
        let next = tick(&ctl, &t, &checking).await;
        if resynced.elapsed() > StdDuration::from_secs(30) {
            resynced = Instant::now();
            let names: Vec<SandboxName> = t.state.lock().await.records.keys().cloned().collect();
            for name in names {
                ctl.work.push(&t.namespace, &name);
            }
        }
        let wait = next.map(|at| StdDuration::from_secs_f64((at.0 - now().0).as_secs_f64().max(0.0))).unwrap_or(StdDuration::from_secs(30)).min(StdDuration::from_secs(30));
        tokio::select! {
            _ = tokio::time::sleep(wait.max(StdDuration::from_millis(20))) => {}
            _ = t.tick.notified() => {}
        }
    }
}

fn due_at(rules: &Rules, r: &crate::crd::YardSandbox, active: Option<Time>) -> Option<(Time, Option<Due>)> {
    let st = &r.status;
    let idle = r.spec.idle.resolve(&rules.idle(&r.spec.template));
    match st.phase {
        Phase::Starting => {
            let timeout = rules.templates.get(&r.spec.template).map_or(DEFAULT_START_TIMEOUT, |t| t.start_timeout());
            Some((st.phase_at.plus(timeout), Some(Due::StartTimeout { generation: st.generation })))
        }
        Phase::Ready => idle.after.duration().map(|d| (active.unwrap_or(st.phase_at).plus(d), None)),
        Phase::Paused => idle.release_after.duration().map(|d| (st.phase_at.plus(d), Some(Due::Release))),
        Phase::Released | Phase::Failed => r.spec.ttl.unwrap_or(yard_types::Limit::After(yard_types::DEFAULT_TTL)).duration().map(|d| (st.phase_at.plus(d), Some(Due::Ttl))),
        Phase::Deleted => Some((plus(st.phase_at, rules.retention), Some(Due::Drop))),
        Phase::Queued => None,
    }
}

/// Does what's due; when the next thing is.
async fn tick(ctl: &Arc<Ctl>, t: &Arc<Tenant>, checking: &Arc<Mutex<HashSet<SandboxName>>>) -> Option<Time> {
    let at = now();
    let (due, idle, admit, next) = {
        let mut st = t.state.lock().await;
        let mut next = st.prune(at, ctl.cfg.event_retention);
        let templates = ctl.templates.read().expect("templates");
        let allowed = t.allowed.read().expect("allowed");
        let rules = Rules { templates: &templates, allowed: &allowed, retention: ctl.cfg.event_retention };
        let (mut due, mut idle) = (vec![], vec![]);
        for (name, r) in &st.records {
            let active = st.active_at(name);
            let Some((when, what)) = due_at(&rules, r, active) else { continue };
            if when > at {
                next = Some(next.map_or(when, |n: Time| n.min(when)));
                continue;
            }
            match what {
                Some(d) => due.push((name.clone(), r.status.phase_at, d)),
                None => idle.push(IdleCheck { name: name.clone(), generation: r.status.generation, active }),
            }
        }
        let admit = {
            let mut tx = Tx::new(&st, &rules, at);
            tx.admit_all();
            !tx.steps.is_empty()
        };
        (due, idle, admit, next)
    };
    if !due.is_empty() || admit {
        let r = ctl
            .act(t, |tx| {
                tx.admit_all();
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
                Ok(())
            })
            .await;
        if let Err(e) = r {
            log("timers", json!({"tenant": t.namespace, "error": e.body.error.message}));
        }
    }
    for check in idle {
        if !checking.lock().expect("checking").insert(check.name.clone()) {
            continue;
        }
        let (ctl, t, checking) = (ctl.clone(), t.clone(), checking.clone());
        tokio::spawn(async move {
            let name = check.name.clone();
            idle_check(&ctl, &t, check).await;
            checking.lock().expect("checking").remove(&name);
            t.tick.notify_one();
        });
    }
    next
}

/// deckhand's `GET /v1/activity`.
#[derive(Debug, Deserialize)]
struct Activity {
    busy: bool,
    #[serde(default)]
    last_activity: Option<jiff::Timestamp>,
}

async fn deckhand(ctl: &Ctl, ip: &str) -> Result<Activity, String> {
    let url = format!("http://{ip}:{DECKHAND_PORT}/v1/activity");
    let r = ctl.http.get(&url).timeout(StdDuration::from_secs(5)).send().await.map_err(|e| e.to_string())?;
    if !r.status().is_success() {
        return Err(format!("deckhand answered {}", r.status()));
    }
    let bytes = r.bytes().await.map_err(|e| e.to_string())?;
    serde_json::from_slice(&bytes).map_err(|e| e.to_string())
}

/// Asks deckhand, outside the lock, then decides under it: only if nothing moved meanwhile (its
/// phase, its generation, and its last activity: a connection may have woken or touched it), and
/// only if it's been idle for its whole `idle.after`.
async fn idle_check(ctl: &Arc<Ctl>, t: &Arc<Tenant>, check: IdleCheck) {
    let name = &check.name;
    let seen = match t.pod(name).and_then(|p| p.ip) {
        Some(ip) => deckhand(ctl, &ip).await,
        None => Err("no address for its pod yet".into()),
    };
    if let Err(e) = &seen {
        // A deckhand that doesn't answer counts as busy, as a probe does.
        log("idle check", json!({"tenant": t.namespace, "sandbox": name, "error": e}));
    }
    let busy = seen.as_ref().map_or(true, |a| a.busy);
    let r = ctl
        .act(t, |tx| {
            let Some(r) = tx.get(name) else { return Ok(false) };
            if r.status.phase != Phase::Ready || r.status.generation != check.generation || tx.active_at(name) != check.active {
                return Ok(false);
            }
            let at = tx.now;
            if busy {
                tx.saw_activity(name, at);
                return Ok(true);
            }
            if let Some(last) = seen.as_ref().ok().and_then(|a| a.last_activity) {
                tx.saw_activity(name, Time(last));
            }
            let after = tx.idle(name).and_then(|i| i.after.duration());
            let since = tx.active_at(name).unwrap_or(at);
            if after.is_some_and(|d| since.plus(d) <= at) {
                tx.stop_pod(name, Phase::Paused, reasons::IDLE);
            }
            Ok(false)
        })
        .await;
    match r {
        // Busy: written now and then, so a restart doesn't forget it.
        Ok(true) => ctl.touch(t, name, now()).await,
        Ok(false) => {}
        Err(e) => log("idle check", json!({"tenant": t.namespace, "sandbox": name, "error": e.body.error.message})),
    }
}
