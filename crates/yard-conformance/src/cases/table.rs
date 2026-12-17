//! "What each action does in each phase": one case per cell of the design's action table.

use yard_types::{ErrorCode, Event, Phase, SandboxEventType, VolumeState};

use super::{R, case, passed, same, wrong_phase};
use crate::{
    Case, Ctx, Group,
    ctx::{At, describe},
    ensure, ensure_eq,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Action {
    PutSame,
    Pause,
    Resume,
    DeleteKeep,
    DeleteDelete,
    PatchFile,
    GatewayRex,
    GatewayDeckhand,
}

impl Action {
    const ALL: [Action; 8] =
        [Action::PutSame, Action::Pause, Action::Resume, Action::DeleteKeep, Action::DeleteDelete, Action::PatchFile, Action::GatewayRex, Action::GatewayDeckhand];

    fn id(self) -> &'static str {
        match self {
            Action::PutSame => "put-same-spec",
            Action::Pause => "pause",
            Action::Resume => "resume",
            Action::DeleteKeep => "delete-keep",
            Action::DeleteDelete => "delete-delete",
            Action::PatchFile => "patch-a-file",
            Action::GatewayRex => "gateway-rex",
            Action::GatewayDeckhand => "gateway-deckhand",
        }
    }

    fn row(self) -> &'static str {
        match self {
            Action::PutSame => "`PUT`, same spec",
            Action::Pause => "`pause`",
            Action::Resume => "`resume`",
            Action::DeleteKeep => "`DELETE keep`",
            Action::DeleteDelete => "`DELETE delete`",
            Action::PatchFile => "`PATCH`, a file",
            Action::GatewayRex => "The gateway, to Rex",
            Action::GatewayDeckhand => "The gateway, to deckhand",
        }
    }
}

const COLUMNS: [At; 7] = [At::Queued, At::Starting, At::Ready, At::Paused, At::Released, At::Failed, At::Deleted];

pub(crate) fn cases() -> Vec<Case> {
    let mut out = Vec::new();
    for action in Action::ALL {
        let mut columns = COLUMNS.to_vec();
        if matches!(action, Action::DeleteKeep | Action::DeleteDelete) {
            columns.insert(6, At::FailedNoVolume);
        }
        for at in columns {
            let id = format!("table.{}.{}", action.id(), at.id());
            let doc = format!("Sandboxes, the action table: {} × `{}`", action.row(), at.id());
            let c = case(id, Group::Core, doc, move |cx| cell(cx, action, at));
            out.push(if at == At::Queued { c.alone() } else { c });
        }
    }
    out
}

async fn cell(cx: Ctx, action: Action, at: At) -> R {
    if action == Action::GatewayRex && at == At::Starting {
        return rex_while_starting(cx).await;
    }
    let m = cx.in_phase(at).await?;
    let (before, name) = (m.sandbox.clone(), m.name().to_string());
    match action {
        Action::PutSame => {
            let r = cx.put(&name, m.spec.clone()).await?;
            if at == At::Deleted {
                let s = r.expect(201)?.sandbox()?;
                ensure!(s.uid != before.uid, "a PUT to a deleted name makes a new sandbox, with a new uid");
                ensure!(matches!(s.phase, Phase::Starting | Phase::Queued), "the new one is starting or queued, not {}", s.phase);
                ensure!(s.generation <= 1 && s.volume != VolumeState::Deleted, "the new one has a new, empty volume: generation {}, volume {:?}", s.generation, s.volume);
            } else {
                same(r, &before)?;
            }
        }
        Action::Pause => {
            let r = cx.pause(&name).await?;
            match at {
                At::Queued | At::Deleted => wrong_phase(&r, at.phase())?,
                At::Starting | At::Ready => {
                    let s = r.expect(200)?.sandbox()?;
                    ensure_eq!(s.phase, Phase::Paused, "paused");
                    ensure_eq!(s.volume, VolumeState::Kept, "its volume");
                    ensure_eq!(s.generation, before.generation, "its generation");
                    ensure_eq!(s.revision, before.revision, "a pause never moves the revision");
                }
                _ => drop(same(r, &before)?),
            }
        }
        Action::Resume => {
            let r = cx.resume(&name).await?;
            match at {
                At::Queued | At::Starting | At::Ready => drop(same(r, &before)?),
                At::Paused => {
                    let s = r.expect(200)?.sandbox()?;
                    ensure_eq!(s.phase, Phase::Starting, "a resume from paused is never queued");
                    ensure_eq!(s.generation, before.generation + 1, "a new pod raises the generation");
                    cx.wait_phase(&name, Phase::Ready).await?;
                }
                At::Released | At::Failed => {
                    let s = r.expect(200)?.sandbox()?;
                    ensure!(matches!(s.phase, Phase::Starting | Phase::Queued), "resumed to starting or queued, not {}", s.phase);
                    if s.phase == Phase::Starting {
                        ensure_eq!(s.generation, before.generation + 1, "a new pod raises the generation");
                    }
                }
                At::Deleted => wrong_phase(&r, Phase::Deleted)?,
                At::FailedNoVolume => unreachable!(),
            }
        }
        Action::DeleteKeep => {
            let s = cx.delete(&name, "keep").await?.expect(200)?.sandbox()?;
            let (phase, volume) = match at {
                At::Queued => (Phase::Deleted, VolumeState::None),
                At::Starting | At::Ready | At::Paused | At::Released | At::Failed => (Phase::Released, VolumeState::Kept),
                At::FailedNoVolume => (Phase::Deleted, VolumeState::None),
                At::Deleted => (Phase::Deleted, before.volume),
            };
            ensure_eq!((s.phase, s.volume), (phase, volume), "phase and volume after DELETE keep");
            if matches!(at, At::Released | At::Deleted) {
                ensure_eq!(s.phase_at, before.phase_at, "Same: nothing moved");
            }
        }
        Action::DeleteDelete => {
            let s = cx.delete(&name, "delete").await?.expect(200)?.sandbox()?;
            let volume = match at {
                At::Queued | At::FailedNoVolume => VolumeState::None,
                At::Deleted => before.volume,
                _ => VolumeState::Deleted,
            };
            ensure_eq!((s.phase, s.volume), (Phase::Deleted, volume), "phase and volume after DELETE delete");
            if at == At::Deleted {
                ensure_eq!(s.phase_at, before.phase_at, "Same: nothing moved");
            }
        }
        Action::PatchFile => {
            let patch = cx.patch(&name, Some(before.revision.as_str()), serde_json::json!({"annotations": {"note": "hi"}})).await?;
            let file = cx.put_file(&name, &cx.fx().file.clone(), b"secret-1", None).await?;
            if at == At::Deleted {
                wrong_phase(&patch, Phase::Deleted)?;
                wrong_phase(&file, Phase::Deleted)?;
            } else {
                let a = patch.expect(200)?.sandbox()?;
                ensure_eq!(a.annotations.get("note").map(String::as_str), Some("hi"), "the annotation");
                ensure!(a.revision != before.revision, "an annotation change moves the revision");
                let f = file.expect(200)?.sandbox()?;
                ensure!(f.files.iter().any(|x| x.key == cx.fx().file.as_str()), "the file is listed");
                ensure!(f.revision != a.revision, "a file change moves the revision");
                ensure_eq!(f.phase, before.phase, "neither changes the phase");
            }
        }
        Action::GatewayRex => {
            let cursor = cx.cursor().await?;
            let r = cx.gateway(&cx.api(), &name, true).await?;
            match at {
                At::Queued | At::Released | At::Failed => wrong_phase(&r, at.phase())?,
                At::Ready => passed(&r)?,
                At::Paused => {
                    passed(&r)?;
                    let s = cx.get(&name).await?;
                    ensure_eq!(s.phase, Phase::Ready, "a connection wakes a paused sandbox and is held until it's ready");
                    ensure_eq!(s.generation, before.generation + 1, "on a new pod");
                    let events = cx.events_until(&cursor, "resumed, then ready", |es| has(es, SandboxEventType::Resumed) && has(es, SandboxEventType::Ready)).await?;
                    ensure!(position(&events, SandboxEventType::Resumed) < position(&events, SandboxEventType::Ready), "resumed comes before ready: {}", describe(&events));
                }
                At::Deleted => drop(r.expect_error(404, ErrorCode::NotFound)?),
                At::Starting | At::FailedNoVolume => unreachable!(),
            }
        }
        Action::GatewayDeckhand => {
            let r = cx.gateway(&cx.api(), &name, false).await?;
            match at {
                At::Ready => passed(&r)?,
                At::Deleted => drop(r.expect_error(404, ErrorCode::NotFound)?),
                _ => {
                    wrong_phase(&r, at.phase())?;
                    ensure_eq!(cx.get(&name).await?.phase, at.phase(), "deckhand's routes never wake or change a sandbox");
                }
            }
        }
    }
    Ok(())
}

/// "The gateway, to Rex" × `starting`: held until it's ready, then passed on.
async fn rex_while_starting(cx: Ctx) -> R {
    let m = cx.create(&cx.fx().basic.clone()).await?;
    ensure_eq!(m.sandbox.phase, Phase::Starting, "a new sandbox with a place");
    let r = cx.gateway(&cx.api(), m.name(), true).await?;
    passed(&r)?;
    ensure_eq!(cx.get(m.name()).await?.phase, Phase::Ready, "it was held until ready");
    Ok(())
}

fn has(events: &[Event], kind: SandboxEventType) -> bool {
    events.iter().any(|e| matches!(e, Event::Sandbox(s) if s.kind == kind))
}

fn position(events: &[Event], kind: SandboxEventType) -> usize {
    events.iter().position(|e| matches!(e, Event::Sandbox(s) if s.kind == kind)).unwrap_or(usize::MAX)
}
