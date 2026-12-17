//! The cases, by the part of the design they check.

mod admission;
mod auth;
mod events;
mod faults;
mod sandboxes;
mod table;
mod tasks;
mod timing;

use std::{future::Future, sync::Arc};

use yard_types::{ErrorCode, Phase, Sandbox};

use crate::{Case, Ctx, Group, Resp, ensure, ensure_eq};

pub(crate) type R = Result<(), String>;

pub(crate) fn all() -> Vec<Case> {
    [table::cases(), sandboxes::cases(), admission::cases(), events::cases(), auth::cases(), tasks::cases(), timing::cases(), faults::cases()].concat()
}

pub(crate) fn case<F, Fut>(id: impl Into<String>, group: Group, doc: impl Into<String>, f: F) -> Case
where
    F: Fn(Ctx) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = R> + Send + 'static,
{
    Case { id: id.into(), group, also: vec![], doc: doc.into(), alone: false, slow: false, hooks: vec![], run: Arc::new(move |cx| Box::pin(f(cx))) }
}

impl Case {
    /// Runs alone, after the rest: it fills `small`, moves the clock, injects a fault or reads the
    /// whole stream.
    pub(crate) fn alone(mut self) -> Self {
        self.alone = true;
        self
    }

    pub(crate) fn also(mut self, g: Group) -> Self {
        self.also.push(g);
        self
    }

    /// Waits out event retention or the wake timeout.
    pub(crate) fn slow(mut self) -> Self {
        self.slow = true;
        self
    }

    pub(crate) fn hook(mut self, h: crate::Hook) -> Self {
        self.hooks.push(h);
        self
    }
}

/// A duration as the API writes one, in whole seconds.
pub(crate) fn secs(d: std::time::Duration) -> String {
    format!("{}s", d.as_secs().max(1))
}

/// The answer is 200 and the sandbox is as it was: "Same" in the action table.
pub(crate) fn same(r: Resp, before: &Sandbox) -> Result<Sandbox, String> {
    let s = r.expect(200)?.sandbox()?;
    ensure_eq!(s.uid, before.uid, "the same sandbox");
    ensure_eq!(s.phase, before.phase, "its phase");
    ensure_eq!(s.generation, before.generation, "its generation");
    ensure_eq!(s.revision, before.revision, "its revision");
    Ok(s)
}

/// 409 `wrong_phase`, carrying the sandbox in `phase`.
pub(crate) fn wrong_phase(r: &Resp, phase: Phase) -> R {
    let e = r.expect_error(409, ErrorCode::WrongPhase)?;
    let s = e.sandbox.ok_or("a 409 about a sandbox carries the sandbox")?;
    ensure_eq!(s.phase, phase, "the sandbox the 409 carries");
    Ok(())
}

/// The gateway passed it on: what came back is the sandbox's, not one of Yard's errors.
pub(crate) fn passed(r: &Resp) -> R {
    ensure!(!r.is_yard_error(), "{}: the gateway answered for itself ({}) instead of passing it on: {}", r.what, r.status, String::from_utf8_lossy(&r.bytes));
    Ok(())
}
