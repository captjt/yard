//! "Admission is Yard's": `max`, the queue, and what holds a place. Each fills the fixture
//! template with `max: 1`, so each runs alone.

use serde_json::json;
use yard_types::{Event, Phase, SandboxEventType, TaskPhase, VolumeState};

use super::{R, case};
use crate::{Case, Ctx, Group, Hook, ensure, ensure_eq};

const DOC: &str = "Sandboxes, admission";

fn c<F: Fn(Ctx) -> Fut + Send + Sync + 'static, Fut: std::future::Future<Output = R> + Send + 'static>(id: &str, rule: &str, f: F) -> Case {
    case(id, Group::Core, format!("{DOC}: {rule}"), f).alone()
}

pub(crate) fn cases() -> Vec<Case> {
    vec![
        c("admission.queued-with-position", "past max, a sandbox is queued with its position, first in first out", queued_with_position),
        c("admission.place-freed", "when a place frees, the queue's head starts (a starting event, reason admitted) and the rest move up", place_freed),
        c("admission.paused-holds-place", "a paused sandbox counts against max: it keeps its place", paused_holds_place),
        c("admission.resume-paused-never-queued", "a resume from paused is never queued, even with a queue", resume_paused_never_queued),
        c("admission.resume-released-queues", "a resume from released goes through admission, and can be queued", resume_released_queues),
        c(
            "admission.queued-keeps-its-volume",
            "queued after a resume from released (or failed, its volume kept), a sandbox still has its volume: DELETE keep releases it with the volume kept, and a later resume finds what was on it",
            queued_keeps_its_volume,
        ),
        c("admission.released-frees-place", "a released sandbox gives up its place", released_frees_place),
        c("admission.queued-delete", "a queued sandbox deleted leaves the queue, and those behind move up", queued_delete),
        c("admission.per-template", "one queue per tenant and template: a full template never holds up another", per_template),
        c("admission.per-tenant", "max is counted per tenant: another tenant's sandboxes don't take this one's places", per_tenant),
    ]
}

async fn queued_with_position(cx: Ctx) -> R {
    let small = cx.fx().small.clone();
    let first = cx.create(&small).await?;
    ensure_eq!(first.sandbox.phase, Phase::Starting, "the first takes the place");
    let second = cx.create(&small).await?;
    let third = cx.create(&small).await?;
    ensure_eq!((second.sandbox.phase, second.sandbox.position), (Phase::Queued, Some(1)), "the second");
    ensure_eq!((third.sandbox.phase, third.sandbox.position), (Phase::Queued, Some(2)), "the third");
    ensure_eq!(cx.get(first.name()).await?.position, None, "only a queued sandbox has a position");
    Ok(())
}

async fn place_freed(cx: Ctx) -> R {
    let small = cx.fx().small.clone();
    let first = cx.create(&small).await?;
    let second = cx.create(&small).await?;
    let third = cx.create(&small).await?;
    let cursor = cx.cursor().await?;
    cx.delete(first.name(), "delete").await?.expect(200)?;
    let s = cx.get(second.name()).await?;
    ensure!(matches!(s.phase, Phase::Starting | Phase::Ready), "the head of the queue starts: {}", s.phase);
    ensure_eq!(cx.get(third.name()).await?.position, Some(1), "the rest move up");
    let events = cx
        .events_until(&cursor, "the second's starting event", |es| {
            es.iter().any(|e| matches!(e, Event::Sandbox(x) if x.sandbox == second.name() && x.kind == SandboxEventType::Starting))
        })
        .await?;
    let reason = events.iter().find_map(|e| match e {
        Event::Sandbox(x) if x.sandbox == second.name() && x.kind == SandboxEventType::Starting => x.reason.clone(),
        _ => None,
    });
    ensure_eq!(reason.as_deref(), Some("admitted"), "its starting event's reason");
    Ok(())
}

async fn paused_holds_place(cx: Ctx) -> R {
    let small = cx.fx().small.clone();
    let first = cx.create(&small).await?;
    cx.wait_phase(first.name(), Phase::Ready).await?;
    cx.pause(first.name()).await?.expect(200)?;
    let second = cx.create(&small).await?;
    ensure_eq!(second.sandbox.phase, Phase::Queued, "the paused one keeps its place");
    Ok(())
}

async fn resume_paused_never_queued(cx: Ctx) -> R {
    let small = cx.fx().small.clone();
    let first = cx.create(&small).await?;
    cx.wait_phase(first.name(), Phase::Ready).await?;
    cx.pause(first.name()).await?.expect(200)?;
    let second = cx.create(&small).await?;
    ensure_eq!(second.sandbox.phase, Phase::Queued, "queued behind the paused one");
    let s = cx.resume(first.name()).await?.expect(200)?.sandbox()?;
    ensure_eq!(s.phase, Phase::Starting, "a resume from paused doesn't wait in line");
    Ok(())
}

async fn resume_released_queues(cx: Ctx) -> R {
    let small = cx.fx().small.clone();
    let first = cx.create(&small).await?;
    cx.wait_phase(first.name(), Phase::Ready).await?;
    cx.delete(first.name(), "keep").await?.expect(200)?;
    let second = cx.create(&small).await?;
    ensure_eq!(second.sandbox.phase, Phase::Starting, "the released one gave up its place");
    let s = cx.resume(first.name()).await?.expect(200)?.sandbox()?;
    ensure_eq!((s.phase, s.position), (Phase::Queued, Some(1)), "a resume from released goes through admission");
    Ok(())
}

async fn queued_keeps_its_volume(cx: Ctx) -> R {
    let small = cx.fx().small.clone();
    let first = cx.create(&small).await?;
    cx.wait_phase(first.name(), Phase::Ready).await?;
    // Something on its volume: a repository, under ~/work.
    cx.put_repo(first.name(), "repo").await?.expect(200)?;
    cx.delete(first.name(), "keep").await?.expect(200)?;
    let second = cx.create(&small).await?;
    ensure_eq!(second.sandbox.phase, Phase::Starting, "the released one gave up its place");
    let s = cx.resume(first.name()).await?.expect(200)?.sandbox()?;
    ensure_eq!(s.phase, Phase::Queued, "resumed while its template is full: queued");
    ensure_eq!(s.volume, VolumeState::Kept, "queued, it still has its volume");
    let s = cx.delete(first.name(), "keep").await?.expect(200)?.sandbox()?;
    ensure_eq!((s.phase, s.volume, s.position), (Phase::Released, VolumeState::Kept, None), "DELETE keep while queued: released again, its volume kept");
    cx.delete(second.name(), "delete").await?.expect(200)?;
    cx.resume(first.name()).await?.expect(200)?;
    let s = cx.wait_phase(first.name(), Phase::Ready).await?;
    ensure_eq!(s.volume, VolumeState::Kept, "ready again on its volume");
    // What was on the volume is still there: a task on the repository gets its worktree from it.
    // The bundle's branch is named: the suite's bundle has no HEAD, so the repository has no
    // default.
    let mut spec = cx.task_spec(first.name());
    spec["repo"] = "repo".into();
    spec["ref"] = "main".into();
    let id = cx.name();
    cx.put_task(&id, spec).await?.expect(201)?;
    cx.wait_task(&id, TaskPhase::Delivered).await?;
    // The other way in, where the target can fail a start: failed with its volume kept.
    if cx.target().hooks.as_deref().is_some_and(|h| h.supports(Hook::FailNextStart)) {
        cx.hooks().fail_next_start(&cx.target().tenant, first.name(), true).await?;
        cx.delete(first.name(), "keep").await?.expect(200)?;
        cx.resume(first.name()).await?.expect(200)?;
        let s = cx.wait_phase(first.name(), Phase::Failed).await?;
        ensure_eq!(s.volume, VolumeState::Kept, "failed after its volume was made: kept");
        let third = cx.create(&small).await?;
        ensure_eq!(third.sandbox.phase, Phase::Starting, "the failed one has no place");
        let s = cx.resume(first.name()).await?.expect(200)?.sandbox()?;
        ensure_eq!((s.phase, s.volume), (Phase::Queued, VolumeState::Kept), "a resume from failed goes through admission, with its volume");
        let s = cx.delete(first.name(), "keep").await?.expect(200)?.sandbox()?;
        ensure_eq!((s.phase, s.volume, s.position), (Phase::Released, VolumeState::Kept, None), "DELETE keep while queued from failed: released, its volume kept");
    }
    Ok(())
}

async fn released_frees_place(cx: Ctx) -> R {
    let small = cx.fx().small.clone();
    let first = cx.create(&small).await?;
    let second = cx.create(&small).await?;
    cx.delete(first.name(), "keep").await?.expect(200)?;
    ensure!(cx.get(second.name()).await?.phase != Phase::Queued, "the place the released one gave up went to the queue");
    Ok(())
}

async fn queued_delete(cx: Ctx) -> R {
    let small = cx.fx().small.clone();
    cx.create(&small).await?;
    let second = cx.create(&small).await?;
    let third = cx.create(&small).await?;
    cx.delete(second.name(), "keep").await?.expect(200)?;
    ensure_eq!(cx.get(third.name()).await?.position, Some(1), "it moved up");
    Ok(())
}

async fn per_template(cx: Ctx) -> R {
    let small = cx.fx().small.clone();
    cx.create(&small).await?;
    let queued = cx.create(&small).await?;
    ensure_eq!(queued.sandbox.phase, Phase::Queued, "the template is full");
    let other = cx.create(&cx.fx().basic.clone()).await?;
    ensure_eq!(other.sandbox.phase, Phase::Starting, "another template still starts");
    Ok(())
}

async fn per_tenant(cx: Ctx) -> R {
    let small = cx.fx().small.clone();
    let theirs = cx.name();
    cx.put_as(&cx.other(), &theirs, json!({"template": small, "labels": cx.labels()})).await?.expect(201)?;
    let mine = cx.create(&small).await?;
    ensure_eq!(mine.sandbox.phase, Phase::Starting, "the other tenant's sandbox doesn't hold this tenant's place");
    Ok(())
}
