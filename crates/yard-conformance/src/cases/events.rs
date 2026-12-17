//! "A watch, not callbacks": events, cursors and the long poll.

use yard_types::{ErrorCode, Event, EventPage, Phase, SandboxEventType, VolumeState};

use super::{R, case};
use crate::{
    Case, Ctx, Group,
    ctx::{At, describe},
    ensure, ensure_eq,
};

const DOC: &str = "Yard API v0, a watch; Sandboxes, events";

fn c<F: Fn(Ctx) -> Fut + Send + Sync + 'static, Fut: std::future::Future<Output = R> + Send + 'static>(id: &str, rule: &str, f: F) -> Case {
    case(id, Group::Core, format!("{DOC}: {rule}"), f)
}

pub(crate) fn cases() -> Vec<Case> {
    vec![
        c("events.list-then-watch", "a list's cursor misses nothing that happens after the list", list_then_watch),
        c("events.lifecycle", "queued/starting, ready, paused, resumed (with the phase it went to), released, deleted, each with generation and volume", lifecycle),
        c("events.failed", "a sandbox that can't start sends failed, with its reason", failed),
        c("events.order", "events come oldest first, their seq rising, each with its time", order),
        c("events.no-cursor", "a poll with no cursor starts from now", no_cursor),
        c("events.empty-poll", "a poll that finds nothing answers the cursor it was given", empty_poll).alone(),
        c("events.label-filter", "label filters on events repeat, and all must match", label_filter),
        c("events.filter-moves-cursor", "a filtered poll's cursor moves past the events it passed over, so a narrow watcher doesn't fall behind", filter_moves_cursor),
        c("events.bad-cursor", "a cursor that isn't Yard's is 400; so is a wait that isn't whole seconds", bad_cursor),
        c("events.tenant-wall", "every event is the tenant's own", tenant_wall),
        c("events.task-events", "task events are in the same stream, tagged object: task, typed by the task's phase", task_events),
    ]
}

fn kinds(events: &[Event], name: &str) -> Vec<SandboxEventType> {
    events
        .iter()
        .filter_map(|e| match e {
            Event::Sandbox(s) if s.sandbox == name => Some(s.kind),
            _ => None,
        })
        .collect()
}

async fn list_then_watch(cx: Ctx) -> R {
    let cursor = cx.cursor().await?;
    let m = cx.create(&cx.fx().basic.clone()).await?;
    let events = cx.events_until(&cursor, "starting", |es| !kinds(es, m.name()).is_empty()).await?;
    ensure_eq!(kinds(&events, m.name())[0], SandboxEventType::Starting, "the first event after the create");
    Ok(())
}

async fn lifecycle(cx: Ctx) -> R {
    use SandboxEventType::*;
    let cursor = cx.cursor().await?;
    let m = cx.create(&cx.fx().basic.clone()).await?;
    let name = m.name().to_string();
    cx.wait_phase(&name, Phase::Ready).await?;
    cx.pause(&name).await?.expect(200)?;
    cx.resume(&name).await?.expect(200)?;
    cx.wait_phase(&name, Phase::Ready).await?;
    cx.delete(&name, "keep").await?.expect(200)?;
    cx.delete(&name, "delete").await?.expect(200)?;
    let events = cx.events_until(&cursor, "the whole life", |es| kinds(es, &name).contains(&Deleted)).await?;
    ensure_eq!(kinds(&events, &name), vec![Starting, Ready, Paused, Resumed, Ready, Released, Deleted], "the events, in order");
    let s: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            Event::Sandbox(s) => Some(s),
            _ => None,
        })
        .collect();
    ensure_eq!((s[0].generation, s[0].volume), (1, VolumeState::Kept), "starting: the first pod, on its volume");
    ensure_eq!((s[3].phase, s[3].generation), (Phase::Starting, 2), "resumed carries the phase it went to, on a new pod");
    ensure_eq!((s[5].phase, s[5].volume), (Phase::Released, VolumeState::Kept), "released keeps the volume");
    ensure_eq!((s[6].phase, s[6].volume), (Phase::Deleted, VolumeState::Deleted), "deleted, with its volume");
    ensure!(s.iter().all(|e| e.uid == m.sandbox.uid), "every event names the sandbox's uid");
    Ok(())
}

async fn failed(cx: Ctx) -> R {
    let cursor = cx.cursor().await?;
    let m = cx.in_phase(At::Failed).await?;
    let events = cx.events_until(&cursor, "failed", |es| kinds(es, m.name()).contains(&SandboxEventType::Failed)).await?;
    let reason = events.iter().find_map(|e| match e {
        Event::Sandbox(s) if s.kind == SandboxEventType::Failed => s.reason.clone(),
        _ => None,
    });
    ensure!(reason.is_some(), "a failed event has a reason");
    ensure!(m.sandbox.reason.is_some(), "a failed sandbox has a reason");
    Ok(())
}

async fn order(cx: Ctx) -> R {
    let cursor = cx.cursor().await?;
    for _ in 0..3 {
        cx.create(&cx.fx().basic.clone()).await?;
    }
    let events = cx.events_until(&cursor, "three starts", |es| es.len() >= 3).await?;
    let seqs: Vec<u64> = events.iter().map(Event::seq).collect();
    ensure!(seqs.windows(2).all(|w| w[0] < w[1]), "seq rises: {seqs:?}");
    let ats: Vec<_> = events
        .iter()
        .map(|e| match e {
            Event::Sandbox(s) => s.at,
            Event::Task(t) => t.at,
        })
        .collect();
    ensure!(ats.windows(2).all(|w| w[0] <= w[1]), "times don't go back");
    Ok(())
}

async fn no_cursor(cx: Ctx) -> R {
    cx.create(&cx.fx().basic.clone()).await?;
    let r = cx.api().get(&format!("/v1/events?wait=0&{}", cx.label_query())).await?.expect(200)?;
    let page: EventPage = serde_json::from_slice(&r.bytes).map_err(|e| e.to_string())?;
    ensure!(page.events.is_empty(), "nothing from before the poll: {}", describe(&page.events));
    Ok(())
}

async fn empty_poll(cx: Ctx) -> R {
    let cursor = cx.cursor().await?;
    let r = cx.api().get(&format!("/v1/events?cursor={cursor}&wait=1")).await?.expect(200)?;
    let page: EventPage = serde_json::from_slice(&r.bytes).map_err(|e| e.to_string())?;
    ensure!(page.events.is_empty(), "nothing happened: {}", describe(&page.events));
    ensure_eq!(page.cursor.as_str(), cursor.as_str(), "an empty poll answers the cursor it was given");
    Ok(())
}

async fn label_filter(cx: Ctx) -> R {
    let mut spec = cx.spec(&cx.fx().basic.clone());
    spec["labels"]["team"] = "blue".into();
    let cursor = cx.cursor().await?;
    let blue = cx.create_with(spec).await?;
    let plain = cx.create(&cx.fx().basic.clone()).await?;
    let mut seen = Vec::new();
    let mut c = cursor;
    for _ in 0..5 {
        let r = cx.api().get(&format!("/v1/events?cursor={c}&wait=1&{}&label=team%3Dblue", cx.label_query())).await?.expect(200)?;
        let page: EventPage = serde_json::from_slice(&r.bytes).map_err(|e| e.to_string())?;
        seen.extend(page.events);
        c = page.cursor.to_string();
    }
    ensure!(!kinds(&seen, blue.name()).is_empty(), "the labelled sandbox's events: {}", describe(&seen));
    ensure!(kinds(&seen, plain.name()).is_empty(), "no other sandbox's: {}", describe(&seen));
    Ok(())
}

async fn filter_moves_cursor(cx: Ctx) -> R {
    let start = cx.cursor().await?;
    // A sandbox that never gets ready sends one event, then nothing.
    let m = cx.create(&cx.fx().stuck.clone()).await?;
    let seen = cx.events_until(&start, "the sandbox's first event", |es| es.iter().any(|e| e.sandbox() == m.name())).await?;
    let first = seen.iter().find(|e| e.sandbox() == m.name()).map(Event::seq).ok_or("its first event")?;
    let r = cx.api().get(&format!("/v1/events?cursor={start}&wait=0&{}&label=team%3Dblue", cx.label_query())).await?.expect(200)?;
    let page: EventPage = serde_json::from_slice(&r.bytes).map_err(|e| e.to_string())?;
    ensure!(page.events.is_empty(), "nothing here is labelled team=blue: {}", describe(&page.events));
    let after = cx.poll(page.cursor.as_ref(), 0).await?;
    ensure!(after.events.iter().all(|e| e.seq() > first), "from its cursor, nothing it passed over comes again: {}", describe(&after.events));
    Ok(())
}

async fn bad_cursor(cx: Ctx) -> R {
    cx.api().get("/v1/events?cursor=not-a-cursor&wait=0").await?.expect_error(400, ErrorCode::InvalidRequest)?;
    cx.api().get("/v1/events?wait=2s").await?.expect_error(400, ErrorCode::InvalidRequest)?;
    cx.api().get("/v1/events?wait=0&colour=blue").await?.expect_error(400, ErrorCode::InvalidRequest)?;
    Ok(())
}

async fn tenant_wall(cx: Ctx) -> R {
    let theirs = cx.other().get("/v1/sandboxes").await?.expect(200)?.json()?;
    let cursor = theirs["cursor"].as_str().ok_or("a cursor")?.to_string();
    let m = cx.create(&cx.fx().basic.clone()).await?;
    cx.wait_phase(m.name(), Phase::Ready).await?;
    let r = cx.other().get(&format!("/v1/events?cursor={cursor}&wait=1&{}", cx.label_query())).await?.expect(200)?;
    let page: EventPage = serde_json::from_slice(&r.bytes).map_err(|e| e.to_string())?;
    ensure!(page.events.is_empty(), "another tenant sees none of this tenant's events: {}", describe(&page.events));
    Ok(())
}

async fn task_events(cx: Ctx) -> R {
    let cursor = cx.cursor().await?;
    let (_, id) = cx.delivered_task().await?;
    let events = cx
        .events_until(&cursor, "the task's delivered event", |es| {
            es.iter().any(|e| matches!(e, Event::Task(t) if t.task == id.as_str() && t.kind == yard_types::TaskPhase::Delivered))
        })
        .await?;
    let raw = serde_json::to_value(events.iter().find(|e| matches!(e, Event::Task(_))).unwrap()).unwrap();
    ensure_eq!(raw["object"], "task", "a task event is tagged");
    Ok(())
}
