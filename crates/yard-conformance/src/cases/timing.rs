//! What happens with time: idle pausing, `release_after`, `ttl`, how long records and events are
//! kept, and the gateway's hold. Each moves the target's clock (or waits it out), so each runs
//! alone. Each looks `margin` either side of a deadline. Durations come from the fixtures, or are
//! a few margins long, so a real target waits minutes rather than days; the ones that must wait
//! out event retention or the wake timeout are `slow`.

use std::time::Duration;

use serde_json::json;
use yard_types::{ErrorCode, Phase, TaskPhase, VolumeState};

use super::{R, case, passed, secs};
use crate::{Case, Ctx, Group, ctx::At, ensure, ensure_eq};

fn c<F: Fn(Ctx) -> Fut + Send + Sync + 'static, Fut: std::future::Future<Output = R> + Send + 'static>(id: &str, doc: &str, f: F) -> Case {
    case(id, Group::Timing, doc, f).alone()
}

pub(crate) fn cases() -> Vec<Case> {
    vec![
        c("timing.idle-pauses", "Idle: a ready sandbox idle for idle.after is paused (reason idle)", idle_pauses),
        c("timing.idle-override", "Sandboxes, PUT: a spec's idle overrides its template's", idle_override),
        c("timing.idle-never", "Idle: idle.after never, and it's never paused for idling", idle_never),
        c("timing.rex-is-activity", "The gateway: a connection to Rex is activity, and starts the idle time again", rex_is_activity),
        c("timing.deckhand-is-not-activity", "The gateway: deckhand's routes keep nothing up", deckhand_is_not_activity),
        c("timing.release-after", "Phases: paused is released after idle.release_after (reason release_after)", release_after),
        c("timing.release-frees-place", "Admission: a forgotten paused sandbox can't hold a tenant's place for good", release_frees_place),
        c("timing.ttl-released", "Phases: released is deleted after ttl (reason ttl), with its volume", ttl_released),
        c("timing.ttl-failed", "Phases: failed is deleted after ttl", ttl_failed),
        c("timing.ttl-never", "Sandboxes, PUT: ttl never keeps a released sandbox", ttl_never),
        c("timing.start-timeout", "Phases: a start that isn't ready within its template's start_timeout is failed (reason start_timeout)", start_timeout).slow(),
        c("timing.deleted-record-kept", "Phases: a deleted sandbox's record is kept as long as events are, then it's gone", deleted_record_kept).slow(),
        c("timing.events-kept", "A watch: events are kept at least 10 minutes", events_kept).slow(),
        c("timing.cursor-expired", "A watch: a cursor past retention is 410 cursor_expired; a fresh list goes on", cursor_expired).slow(),
        c("timing.wake-timeout", "The gateway: a sandbox that doesn't become ready in time is 504 wake_timeout", wake_timeout).slow(),
        c("timing.task-holds-awake", "Tasks: a delivered or working task holds its sandbox awake", task_holds_awake).also(Group::Agent),
        c("timing.waiting-after", "Idle: while an agent waits on a person, idle.waiting_after applies", waiting_after).also(Group::Agent),
    ]
}

fn margin(cx: &Ctx) -> Duration {
    cx.target().margin
}

/// A short idle time of the case's own: four margins.
fn short(cx: &Ctx) -> Duration {
    margin(cx) * 4
}

async fn ready_with(cx: &Ctx, extra: serde_json::Value) -> Result<crate::ctx::Made, String> {
    ready_from(cx, &cx.fx().basic.clone(), extra).await
}

async fn ready_from(cx: &Ctx, template: &str, extra: serde_json::Value) -> Result<crate::ctx::Made, String> {
    let mut spec = cx.spec(template);
    for (k, v) in extra.as_object().unwrap() {
        spec[k] = v.clone();
    }
    let m = cx.create_with(spec).await?;
    cx.wait_phase(m.name(), Phase::Ready).await?;
    Ok(m)
}

async fn idle_pauses(cx: Ctx) -> R {
    let m = ready_with(&cx, json!({})).await?;
    let after = m.sandbox.idle.after.duration().ok_or("basic's idle.after isn't never")?.std();
    ensure!(after > margin(&cx) * 2, "basic's idle.after is more than two margins");
    cx.advance(after - margin(&cx)).await?;
    ensure_eq!(cx.get(m.name()).await?.phase, Phase::Ready, "not idle long enough yet");
    cx.advance(margin(&cx) * 2).await?;
    let s = cx.get(m.name()).await?;
    ensure_eq!((s.phase, s.reason.as_deref()), (Phase::Paused, Some("idle")), "paused for idling");
    Ok(())
}

async fn idle_override(cx: Ctx) -> R {
    let after = short(&cx);
    let m = ready_with(&cx, json!({"idle": {"after": secs(after)}})).await?;
    ensure_eq!(m.sandbox.idle.after.duration().map(|d| d.secs()), Some(after.as_secs()), "the spec's idle.after");
    cx.advance(after + margin(&cx)).await?;
    ensure_eq!(cx.get(m.name()).await?.phase, Phase::Paused, "paused after its own idle.after");
    Ok(())
}

async fn idle_never(cx: Ctx) -> R {
    let m = ready_with(&cx, json!({"idle": {"after": "never"}})).await?;
    let template = cx.api().get(&format!("/v1/templates/{}", cx.fx().basic)).await?.expect(200)?.json()?;
    let after: yard_types::Limit = serde_json::from_value(template["idle"]["after"].clone()).map_err(|e| e.to_string())?;
    let after = after.duration().ok_or("basic's idle.after isn't never")?.std();
    cx.advance(after * 2 + margin(&cx)).await?;
    ensure_eq!(cx.get(m.name()).await?.phase, Phase::Ready, "never paused for idling");
    Ok(())
}

async fn rex_is_activity(cx: Ctx) -> R {
    let after = short(&cx);
    let m = ready_with(&cx, json!({"idle": {"after": secs(after)}})).await?;
    cx.advance(after - margin(&cx)).await?;
    passed(&cx.gateway(&cx.api(), m.name(), true).await?)?;
    cx.advance(after - margin(&cx)).await?;
    ensure_eq!(cx.get(m.name()).await?.phase, Phase::Ready, "the connection started its idle time again");
    cx.advance(margin(&cx) * 2).await?;
    ensure_eq!(cx.get(m.name()).await?.phase, Phase::Paused, "idle again");
    Ok(())
}

async fn deckhand_is_not_activity(cx: Ctx) -> R {
    let after = short(&cx);
    let m = ready_with(&cx, json!({"idle": {"after": secs(after)}})).await?;
    cx.advance(after - margin(&cx)).await?;
    passed(&cx.gateway(&cx.api(), m.name(), false).await?)?;
    cx.advance(margin(&cx) * 2).await?;
    ensure_eq!(cx.get(m.name()).await?.phase, Phase::Paused, "polling deckhand kept nothing up");
    Ok(())
}

async fn release_after(cx: Ctx) -> R {
    let m = cx.in_phase(At::Paused).await?;
    let d = m.sandbox.idle.release_after.duration().ok_or("basic's release_after isn't never")?.std();
    ensure!(d > margin(&cx) * 2, "basic's release_after is more than two margins");
    cx.advance(d - margin(&cx)).await?;
    ensure_eq!(cx.get(m.name()).await?.phase, Phase::Paused, "not yet");
    cx.advance(margin(&cx) * 2).await?;
    let s = cx.get(m.name()).await?;
    ensure_eq!((s.phase, s.reason.as_deref(), s.volume), (Phase::Released, Some("release_after"), VolumeState::Kept), "released");
    ensure!(s.deletes_at.is_some(), "a released sandbox shows when it'll be deleted");
    Ok(())
}

async fn release_frees_place(cx: Ctx) -> R {
    let small = cx.fx().small.clone();
    let first = cx.create(&small).await?;
    cx.wait_phase(first.name(), Phase::Ready).await?;
    let p = cx.pause(first.name()).await?.expect(200)?.sandbox()?;
    let second = cx.create(&small).await?;
    ensure_eq!(second.sandbox.phase, Phase::Queued, "the paused one holds the place");
    cx.advance(p.idle.release_after.duration().ok_or("release_after")?.std() + margin(&cx)).await?;
    ensure_eq!(cx.get(first.name()).await?.phase, Phase::Released, "released after release_after");
    ensure!(cx.get(second.name()).await?.phase != Phase::Queued, "its place went to the queue");
    Ok(())
}

async fn ttl_released(cx: Ctx) -> R {
    let ttl = short(&cx);
    let m = ready_with(&cx, json!({"ttl": secs(ttl)})).await?;
    cx.delete(m.name(), "keep").await?.expect(200)?;
    cx.advance(ttl - margin(&cx)).await?;
    ensure_eq!(cx.get(m.name()).await?.phase, Phase::Released, "not yet");
    cx.advance(margin(&cx) * 2).await?;
    let s = cx.get(m.name()).await?;
    ensure_eq!((s.phase, s.reason.as_deref(), s.volume), (Phase::Deleted, Some("ttl"), VolumeState::Deleted), "deleted, with its volume");
    Ok(())
}

async fn ttl_failed(cx: Ctx) -> R {
    let ttl = short(&cx);
    let mut spec = cx.spec(&cx.fx().broken.clone());
    spec["ttl"] = secs(ttl).into();
    let m = cx.create_with(spec).await?;
    cx.wait_phase(m.name(), Phase::Failed).await?;
    cx.advance(ttl + margin(&cx)).await?;
    ensure_eq!(cx.get(m.name()).await?.phase, Phase::Deleted, "a failed sandbox is deleted after ttl");
    Ok(())
}

async fn ttl_never(cx: Ctx) -> R {
    let ttl = short(&cx);
    let kept = ready_with(&cx, json!({"ttl": "never"})).await?;
    let gone = ready_with(&cx, json!({"ttl": secs(ttl)})).await?;
    cx.delete(kept.name(), "keep").await?.expect(200)?;
    cx.delete(gone.name(), "keep").await?.expect(200)?;
    cx.advance(ttl + margin(&cx)).await?;
    ensure_eq!(cx.get(gone.name()).await?.phase, Phase::Deleted, "the one with a ttl went");
    let s = cx.get(kept.name()).await?;
    ensure_eq!((s.phase, s.deletes_at), (Phase::Released, None), "the one with ttl never is kept");
    Ok(())
}

async fn start_timeout(cx: Ctx) -> R {
    let m = cx.in_phase(At::Starting).await?;
    let t = cx.api().get(&format!("/v1/templates/{}", cx.fx().stuck)).await?.expect(200)?.json()?;
    let timeout: yard_types::Duration = serde_json::from_value(t["start_timeout"].clone()).map_err(|e| format!("the template's start_timeout: {e}"))?;
    cx.advance(timeout.std() - margin(&cx)).await?;
    ensure_eq!(cx.get(m.name()).await?.phase, Phase::Starting, "not yet");
    cx.advance(margin(&cx) * 2).await?;
    let s = cx.get(m.name()).await?;
    ensure_eq!((s.phase, s.reason.as_deref()), (Phase::Failed, Some("start_timeout")), "failed when its start_timeout passed");
    Ok(())
}

async fn deleted_record_kept(cx: Ctx) -> R {
    let m = cx.in_phase(At::Deleted).await?;
    let keep = cx.target().event_retention;
    cx.advance(keep - margin(&cx)).await?;
    ensure_eq!(cx.get(m.name()).await?.phase, Phase::Deleted, "the record is kept while events are");
    cx.advance(keep).await?;
    cx.api().get(&format!("/v1/sandboxes/{}", m.name())).await?.expect_error(404, ErrorCode::NotFound)?;
    Ok(())
}

async fn events_kept(cx: Ctx) -> R {
    let cursor = cx.cursor().await?;
    let m = cx.create(&cx.fx().basic.clone()).await?;
    cx.wait_phase(m.name(), Phase::Ready).await?;
    cx.advance(Duration::from_secs(yard_types::MIN_EVENT_RETENTION_SECS) - margin(&cx)).await?;
    let page = cx.poll(&cursor, 0).await?;
    ensure!(page.events.len() >= 2, "events nearly 10 minutes old are still there: {}", crate::ctx::describe(&page.events));
    Ok(())
}

async fn cursor_expired(cx: Ctx) -> R {
    let cursor = cx.cursor().await?;
    cx.create(&cx.fx().basic.clone()).await?;
    cx.advance(cx.target().event_retention + margin(&cx)).await?;
    let r = cx.api().get(&format!("/v1/events?cursor={cursor}&wait=0")).await?;
    r.expect_error(410, ErrorCode::CursorExpired)?;
    let fresh = cx.cursor().await?;
    cx.poll(&fresh, 0).await?;
    Ok(())
}

async fn wake_timeout(cx: Ctx) -> R {
    let m = cx.in_phase(At::Starting).await?;
    cx.pause(m.name()).await?.expect(200)?;
    let (api, name, rex) = (cx.api(), m.name().to_string(), cx.target().rex_path.clone());
    let held = tokio::spawn(async move { api.get(&format!("/s/{name}/api/{rex}")).await });
    tokio::time::sleep(Duration::from_millis(300)).await;
    ensure!(!held.is_finished(), "the connection is held while it starts");
    cx.advance(cx.target().wake_timeout + margin(&cx)).await?;
    let r = held.await.map_err(|e| e.to_string())??;
    r.expect_error(504, ErrorCode::WakeTimeout)?;
    Ok(())
}

async fn task_holds_awake(cx: Ctx) -> R {
    let (m, id) = cx.delivered_task().await?;
    let after = m.sandbox.idle.after.duration().ok_or("idle.after")?.std();
    cx.advance(after + margin(&cx)).await?;
    ensure_eq!(cx.get(m.name()).await?.phase, Phase::Ready, "a delivered task holds it awake");
    cx.agent(&id, "working").await?;
    cx.advance(after + margin(&cx)).await?;
    ensure_eq!(cx.get(m.name()).await?.phase, Phase::Ready, "a working task holds it awake");
    cx.agent(&id, "idle").await?;
    ensure_eq!(cx.task(&id).await?.phase, TaskPhase::Done, "done");
    cx.advance(after + margin(&cx)).await?;
    ensure_eq!(cx.get(m.name()).await?.phase, Phase::Paused, "idle once the task is done");
    Ok(())
}

async fn waiting_after(cx: Ctx) -> R {
    let (m, id) = cx.delivered_task().await?;
    cx.agent(&id, "working").await?;
    cx.agent(&id, "waiting").await?;
    let (after, waiting) = (m.sandbox.idle.after.duration().ok_or("idle.after")?.std(), m.sandbox.idle.waiting_after.duration().ok_or("waiting_after")?.std());
    ensure!(waiting > after + margin(&cx) * 2, "the fixture waits longer for a person than for nothing");
    cx.advance(after + margin(&cx)).await?;
    ensure_eq!(cx.get(m.name()).await?.phase, Phase::Ready, "waiting_after, not after, while it waits");
    // To waiting_after and a margin since it began waiting: paused, and not yet released.
    cx.advance(waiting - after).await?;
    ensure_eq!(cx.get(m.name()).await?.phase, Phase::Paused, "paused after waiting_after");
    let t = cx.task(&id).await?;
    ensure_eq!((t.phase, t.sandbox_phase), (TaskPhase::Waiting, Some(Phase::Paused)), "the task still waits, and shows its sandbox's phase");
    Ok(())
}
