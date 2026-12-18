//! API v0 over HTTP: `yard-server` parses every request and checks its token's scope; this is
//! the fake's [`Backend`], which hands each one to the state. The gateway, repos and bundle
//! routes and the event poll wait on the fake's clock.

use std::{sync::Arc, time::Duration};

use axum::{
    Json, Router,
    body::Bytes,
    extract::{Request, State},
    middleware::{self, Next},
    response::{IntoResponse, Response},
};
use serde_json::json;
use yard_server::{ApiError, Backend, BundleIn, BundleOut, CursorPos, Principal, Upstream, cursor_expired, err};
use yard_types::{
    EgressList, ErrorCode, EventPage, FileKey, LabelSelector, LogContainer, LogLines, RepoName, RepoReceipt, Revision, Sandbox, SandboxList, SandboxName, SandboxPatch,
    SandboxSpec, Task, TaskId, TaskList, TaskSpec, Template, TemplateName, VolumeChoice,
};

use crate::{Shared, clock::plus, state::Poll};

type Result<T> = std::result::Result<T, ApiError>;

pub fn router(shared: Arc<Shared>) -> Router {
    yard_server::router(shared.clone()).layer(middleware::from_fn_with_state(shared, faults))
}

/// The fault knobs: down answers 503 to everything, and a delay holds every request first.
async fn faults(State(sh): State<Arc<Shared>>, req: Request, next: Next) -> Response {
    let f = *sh.faults.lock().unwrap();
    if f.delay_ms > 0 {
        tokio::time::sleep(Duration::from_millis(f.delay_ms)).await;
    }
    if f.down {
        return err(ErrorCode::Unavailable, "Yard can't answer now").into_response();
    }
    next.run(req).await
}

impl Shared {
    /// Wakes a paused sandbox, and holds until it's ready: the gateway's Rex route, and the
    /// repos and bundle routes. `deleted` is what a deleted one answers.
    async fn wake_and_hold(&self, tenant: &str, name: &SandboxName, deleted: ErrorCode, doing: &str) -> Result<()> {
        let (ready, uid, deadline) = self.with(|st, now| {
            let t = st.tenant(tenant);
            let ready = t.wake(name, now, deleted, doing)?;
            Ok::<_, ApiError>((ready, t.uid(name).unwrap_or_default(), plus(now, Duration::from_secs(self.timing.wake_timeout_secs))))
        })?;
        if ready {
            return Ok(());
        }
        match self.wait_until(deadline, |st, _| st.tenant(tenant).held(name, &uid, deleted, doing)).await {
            Some(answer) => answer,
            None => Err(err(ErrorCode::WakeTimeout, format!("sandbox {name} didn't become ready in time"))),
        }
    }
}

impl Backend for Shared {
    async fn authenticate(&self, token: &str) -> Option<Principal> {
        self.tokens.get(token).cloned()
    }

    async fn templates(&self, who: &Principal) -> Result<Vec<Template>> {
        Ok(self.with(|st, _| st.tenant(&who.tenant).templates()))
    }

    async fn template(&self, who: &Principal, name: &TemplateName) -> Result<Template> {
        self.with(|st, _| st.tenant(&who.tenant).template_named(name))
    }

    async fn put_sandbox(&self, who: &Principal, name: &SandboxName, spec: SandboxSpec) -> Result<(bool, Sandbox)> {
        self.with(|st, now| st.tenant(&who.tenant).put_sandbox(name, spec, now))
    }

    async fn sandbox(&self, who: &Principal, name: &SandboxName) -> Result<Sandbox> {
        self.with(|st, _| st.tenant(&who.tenant).sandbox(name))
    }

    async fn sandboxes(&self, who: &Principal, selectors: &[LabelSelector]) -> Result<SandboxList> {
        Ok(self.with(|st, _| {
            let epoch = st.epoch.clone();
            let t = st.tenant(&who.tenant);
            SandboxList { sandboxes: t.list(selectors), cursor: CursorPos::new(&epoch, t.last_seq()).encode() }
        }))
    }

    async fn patch_sandbox(&self, who: &Principal, name: &SandboxName, if_match: Option<Revision>, patch: SandboxPatch) -> Result<Sandbox> {
        self.with(|st, now| st.tenant(&who.tenant).patch(name, if_match, patch, now))
    }

    async fn delete_sandbox(&self, who: &Principal, name: &SandboxName, volume: VolumeChoice) -> Result<Sandbox> {
        self.with(|st, now| st.tenant(&who.tenant).delete_sandbox(name, volume, now))
    }

    async fn pause(&self, who: &Principal, name: &SandboxName) -> Result<Sandbox> {
        self.with(|st, now| st.tenant(&who.tenant).pause(name, now))
    }

    async fn resume(&self, who: &Principal, name: &SandboxName) -> Result<Sandbox> {
        self.with(|st, now| st.tenant(&who.tenant).resume(name, now))
    }

    async fn put_file(&self, who: &Principal, name: &SandboxName, key: &FileKey, if_match: Option<Revision>, bytes: Bytes) -> Result<Sandbox> {
        self.with(|st, now| st.tenant(&who.tenant).put_file(name, key, if_match, bytes.to_vec(), now))
    }

    async fn events(&self, who: &Principal, from: Option<CursorPos>, wait: Duration, selectors: &[LabelSelector]) -> Result<EventPage> {
        let tenant = who.tenant.clone();
        let (epoch, mut after, deadline) = self.with(|st, now| {
            let deadline = plus(now, wait);
            match &from {
                None => Ok((st.epoch.clone(), st.tenant(&tenant).last_seq(), deadline)),
                Some(c) => {
                    if c.epoch != st.epoch {
                        return Err(cursor_expired());
                    }
                    if c.seq > st.tenant(&tenant).last_seq() {
                        return Err(err(ErrorCode::InvalidRequest, "that cursor isn't one of Yard's"));
                    }
                    Ok((c.epoch.clone(), c.seq, deadline))
                }
            }
        })?;
        let found = self
            .wait_until(deadline, |st, _| {
                if st.epoch != epoch {
                    return Some(Err(cursor_expired()));
                }
                match st.tenant(&tenant).poll(after, selectors) {
                    Poll::Expired => Some(Err(cursor_expired())),
                    Poll::Events(events, through) if !events.is_empty() => Some(Ok(EventPage { events, cursor: CursorPos::new(&epoch, through).encode() })),
                    Poll::Events(_, through) => {
                        after = through;
                        None
                    }
                }
            })
            .await;
        match found {
            Some(page) => page,
            None => Ok(EventPage { events: vec![], cursor: CursorPos::new(&epoch, after).encode() }),
        }
    }

    async fn gateway(&self, who: &Principal, name: SandboxName, to: Upstream, req: Request) -> Response {
        let (method, path) = (req.method().as_str().to_string(), req.uri().to_string());
        let authorization_seen = req.headers().contains_key(axum::http::header::AUTHORIZATION);
        let tenant = &who.tenant;
        let r = match to {
            Upstream::Rex => {
                async {
                    self.wake_and_hold(tenant, &name, ErrorCode::NotFound, "connect to").await?;
                    self.with(|st, now| {
                        let t = st.tenant(tenant);
                        t.touch(&name, now)?;
                        t.sandbox(&name).map(|s| s.generation)
                    })
                }
                .await
            }
            // deckhand's routes never wake a sandbox or wait for one, so nothing that polls a
            // screen keeps it up: 409 unless it's ready.
            Upstream::Deckhand => self.with(|st, _| {
                let t = st.tenant(tenant);
                let uid = t.uid(&name).unwrap_or_default();
                match t.held(&name, &uid, ErrorCode::NotFound, "reach deckhand in") {
                    Some(Ok(())) => t.sandbox(&name).map(|s| s.generation),
                    Some(Err(e)) => Err(e),
                    None => Err(t.sandbox(&name).map_or_else(|e| e, |s| err(ErrorCode::WrongPhase, format!("sandbox {name} is starting")).with_sandbox(s))),
                }
            }),
        };
        let passed_to = if to == Upstream::Rex { "rex" } else { "deckhand" };
        match r {
            Ok(generation) => Json(json!({
                "passed_to": passed_to, "sandbox": name, "generation": generation, "method": method, "path": path, "authorization_seen": authorization_seen,
            }))
            .into_response(),
            Err(e) => e.into_response(),
        }
    }

    async fn put_repo(&self, who: &Principal, name: &SandboxName, repo: &RepoName, bundle: BundleIn) -> Result<RepoReceipt> {
        self.with(|st, _| st.tenant(&who.tenant).sandbox(name))?;
        self.wake_and_hold(&who.tenant, name, ErrorCode::WrongPhase, "put a repository in").await?;
        // A repository written is activity, as a write through deckhand is; reading a bundle isn't.
        self.with(|st, now| st.tenant(&who.tenant).touch(name, now))?;
        let heads = bundle.heads.clone();
        let size = bundle.collect().await?.len() as u64;
        self.with(|st, _| st.tenant(&who.tenant).put_repo(name, repo, heads, size))
    }

    async fn put_task(&self, who: &Principal, id: &TaskId, spec: TaskSpec) -> Result<(bool, Task)> {
        self.with(|st, now| st.tenant(&who.tenant).put_task(id, spec, now))
    }

    async fn task(&self, who: &Principal, id: &TaskId) -> Result<Task> {
        self.with(|st, _| st.tenant(&who.tenant).task(id))
    }

    async fn tasks(&self, who: &Principal, selectors: &[LabelSelector], sandbox: Option<&SandboxName>) -> Result<TaskList> {
        Ok(self.with(|st, _| {
            let epoch = st.epoch.clone();
            let t = st.tenant(&who.tenant);
            TaskList { tasks: t.list_tasks(selectors, sandbox), cursor: CursorPos::new(&epoch, t.last_seq()).encode() }
        }))
    }

    async fn cancel_task(&self, who: &Principal, id: &TaskId) -> Result<Task> {
        self.with(|st, now| st.tenant(&who.tenant).cancel_task(id, now))
    }

    async fn logs(&self, who: &Principal, name: &SandboxName, container: LogContainer, tail: u32) -> Result<LogLines> {
        self.with(|st, _| st.tenant(&who.tenant).logs(name, container, tail))
    }

    async fn egress(&self, who: &Principal, name: &SandboxName, tail: u32) -> Result<EgressList> {
        self.with(|st, _| st.tenant(&who.tenant).egress(name, tail))
    }

    async fn bundle(&self, who: &Principal, id: &TaskId) -> Result<Option<BundleOut>> {
        let (sandbox, _) = self.with(|st, _| st.tenant(&who.tenant).bundle_target(id))?;
        self.wake_and_hold(&who.tenant, &sandbox, ErrorCode::WrongPhase, "read a bundle from").await?;
        self.with(|st, _| st.tenant(&who.tenant).bundle(id))
            .map(|b| {
                let n = b.len() as u64;
                BundleOut::sized(axum::body::Body::from(b), n)
            })
            .transpose()
    }
}
