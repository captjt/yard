//! What a client sees when things go wrong: the API down, a start that fails, a pod that dies,
//! a sandbox deleted outside the API, a restart. Each injects a fault, so each runs alone.

use yard_types::{ErrorCode, Event, Phase, SandboxEventType, TaskPhase, VolumeState};

use super::{R, case, wrong_phase};
use crate::{Case, Ctx, Group, Hook, ctx::At, ensure, ensure_eq};

fn c<F: Fn(Ctx) -> Fut + Send + Sync + 'static, Fut: std::future::Future<Output = R> + Send + 'static>(id: &str, doc: &str, f: F) -> Case {
    case(id, Group::Faults, doc, f).alone()
}

pub(crate) fn cases() -> Vec<Case> {
    vec![
        c("faults.api-down", "Errors: Yard that can't answer says 503 unavailable", api_down).hook(Hook::ApiDown),
        c("faults.start-fails", "Phases: one that can't start goes failed with a reason and keeps its volume; a resume tries again", start_fails).hook(Hook::FailNextStart),
        c("faults.first-start-fails", "Phases: one that fails before it had a volume has none, and DELETE keep deletes it", first_start_fails).hook(Hook::FailNextStart),
        c("faults.pod-dies", "Phases: a ready sandbox whose pod dies is starting again, its generation raised, on the same volume", pod_dies).hook(Hook::KillPod),
        c("faults.pod-dies-task", "Tasks: a working task whose pod dies fails (interrupted)", pod_dies_task).also(Group::Agent).hook(Hook::KillPod),
        c("faults.deleted-outside", "Events: a sandbox deleted outside the API is deleted (reason external), and a watcher hears it", deleted_outside).hook(Hook::DeleteOutside),
        c("faults.restart", "A watch: a cursor from before a restart is 410; sandboxes are kept", restart).hook(Hook::Restart),
        c("faults.failed-while-held", "The gateway: a sandbox that fails while a connection is held answers 409", failed_while_held).hook(Hook::FailNextStart),
    ]
}

fn tenant(cx: &Ctx) -> String {
    cx.target().tenant.clone()
}

async fn api_down(cx: Ctx) -> R {
    cx.api_down(true).await?;
    cx.api().get("/v1/templates").await?.expect_error(503, ErrorCode::Unavailable)?;
    cx.api_down(false).await?;
    cx.api().get("/v1/templates").await?.expect(200)?;
    Ok(())
}

async fn start_fails(cx: Ctx) -> R {
    let m = cx.in_phase(At::Paused).await?;
    cx.hooks().fail_next_start(&tenant(&cx), m.name(), true).await?;
    cx.resume(m.name()).await?.expect(200)?;
    let s = cx.wait_phase(m.name(), Phase::Failed).await?;
    ensure!(s.reason.is_some(), "failed, with a reason");
    ensure_eq!(s.volume, VolumeState::Kept, "it keeps its volume");
    let r = cx.resume(m.name()).await?.expect(200)?.sandbox()?;
    ensure_eq!(r.phase, Phase::Starting, "a resume tries again");
    cx.wait_phase(m.name(), Phase::Ready).await?;
    Ok(())
}

async fn first_start_fails(cx: Ctx) -> R {
    let small = cx.fx().small.clone();
    let filler = cx.create(&small).await?;
    let m = cx.create(&small).await?;
    cx.hooks().fail_next_start(&tenant(&cx), m.name(), false).await?;
    cx.delete(filler.name(), "delete").await?.expect(200)?;
    let s = cx.wait_phase(m.name(), Phase::Failed).await?;
    ensure_eq!(s.volume, VolumeState::None, "it never had a volume");
    let d = cx.delete(m.name(), "keep").await?.expect(200)?.sandbox()?;
    ensure_eq!(d.phase, Phase::Deleted, "with no volume to keep, DELETE keep deletes it");
    Ok(())
}

async fn pod_dies(cx: Ctx) -> R {
    let m = cx.in_phase(At::Ready).await?;
    let cursor = cx.cursor().await?;
    cx.hooks().kill_pod(&tenant(&cx), m.name()).await?;
    // A real target hears of the pod's death a moment later.
    let s = cx.wait_for(m.name(), "a new generation", |s| s.generation > m.sandbox.generation).await?;
    ensure_eq!((s.generation, s.volume), (m.sandbox.generation + 1, VolumeState::Kept), "on a new pod and the same volume");
    cx.wait_phase(m.name(), Phase::Ready).await?;
    let events = cx.events_until(&cursor, "starting, then ready", |es| es.iter().any(|e| matches!(e, Event::Sandbox(x) if x.kind == SandboxEventType::Ready))).await?;
    let first = match &events[0] {
        Event::Sandbox(x) => (x.kind, x.generation),
        Event::Task(_) => return Err("a task event".into()),
    };
    ensure_eq!(first, (SandboxEventType::Starting, m.sandbox.generation + 1), "a starting event with the new generation");
    Ok(())
}

async fn pod_dies_task(cx: Ctx) -> R {
    let (m, id) = cx.delivered_task().await?;
    cx.agent(&id, "working").await?;
    cx.hooks().kill_pod(&tenant(&cx), m.name()).await?;
    let t = cx.task(&id).await?;
    ensure_eq!((t.phase, t.reason.as_deref()), (TaskPhase::Failed, Some("interrupted")), "the task");
    Ok(())
}

async fn deleted_outside(cx: Ctx) -> R {
    let m = cx.in_phase(At::Ready).await?;
    let cursor = cx.cursor().await?;
    cx.hooks().delete_outside(&tenant(&cx), m.name()).await?;
    let events = cx.events_until(&cursor, "deleted", |es| es.iter().any(|e| matches!(e, Event::Sandbox(x) if x.kind == SandboxEventType::Deleted))).await?;
    let reason = events.iter().find_map(|e| match e {
        Event::Sandbox(x) if x.kind == SandboxEventType::Deleted => x.reason.clone(),
        _ => None,
    });
    ensure_eq!(reason.as_deref(), Some("external"), "its reason");
    ensure_eq!(cx.get(m.name()).await?.phase, Phase::Deleted, "deleted");
    Ok(())
}

async fn restart(cx: Ctx) -> R {
    let m = cx.in_phase(At::Ready).await?;
    let cursor = cx.cursor().await?;
    cx.hooks().restart().await?;
    cx.api().get(&format!("/v1/events?cursor={cursor}&wait=0")).await?.expect_error(410, ErrorCode::CursorExpired)?;
    ensure_eq!(cx.get(m.name()).await?.uid, m.sandbox.uid, "sandboxes outlive a restart");
    let fresh = cx.cursor().await?;
    cx.poll(&fresh, 0).await?;
    Ok(())
}

async fn failed_while_held(cx: Ctx) -> R {
    let m = cx.in_phase(At::Paused).await?;
    cx.hooks().fail_next_start(&tenant(&cx), m.name(), true).await?;
    let r = cx.gateway(&cx.api(), m.name(), true).await?;
    wrong_phase(&r, Phase::Failed)?;
    Ok(())
}
