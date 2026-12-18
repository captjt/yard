//! API v0 on the controller: `yard-server` parses and checks every request (tokens, scopes,
//! names, bodies and their limits), and this answers them from the tenant's memory, its Secrets
//! and its pods.

use std::{
    collections::BTreeMap,
    net::SocketAddr,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use axum::{body::Body, extract::Request, response::IntoResponse, response::Response};
use bytes::Bytes;
use http_body_util::BodyExt as _;
use k8s_openapi::api::core::v1::{Pod, Secret};
use kube::{Api, api::PostParams};
use serde_json::json;
use yard_server::{ApiError, Backend, BundleIn, BundleOut, CursorPos, Principal, Upstream, cursor_expired, err};
use yard_types::{
    EgressList, ErrorCode, EventPage, FileKey, FileStatus, LabelSelector, LogContainer, LogLines, Phase, RepoName, RepoReceipt, Revision, Sandbox, SandboxList, SandboxName,
    SandboxPatch, SandboxSpec, Task, TaskId, TaskList, TaskSpec, Template, TemplateName, VolumeChoice, api::GIT_BUNDLE, validate_files_size,
};

use crate::{
    crd::YardSandboxSpec,
    ctl::{Ctl, TRANSFER_LIMIT, Tenant, kube_said, log},
    deckhand, gateway,
    objects::{DECKHAND_PORT, Files, REX_PORT, secret_name},
    store::{Poll, Tx, new_revision, new_uid, now},
    tasks, token,
};

type Result<T> = std::result::Result<T, ApiError>;

fn files_unavailable(e: &kube::Error) -> ApiError {
    err(ErrorCode::Unavailable, format!("Kubernetes didn't take the sandbox's files: {}", kube_said(e)))
}

enum FilesWrite {
    Moved,
    Failed(ApiError),
}

/// How many times a request reads a sandbox's Secret again when it moved under it.
const FILE_TRIES: usize = 3;

impl Ctl {
    fn tenant_of(&self, who: &Principal) -> Result<Arc<Tenant>> {
        self.tenant(&who.tenant).ok_or_else(|| err(ErrorCode::Unauthenticated, "this token's tenant isn't on this cluster"))
    }

    fn secrets(&self, t: &Tenant) -> Api<Secret> {
        Api::namespaced(self.client.clone(), &t.namespace)
    }

    async fn files(&self, t: &Tenant, name: &SandboxName) -> Result<Option<Secret>> {
        self.secrets(t).get_opt(&secret_name(name)).await.map_err(|e| files_unavailable(&e))
    }

    /// Writes a sandbox's Secret over `existing`, as it was read: replaces it at its
    /// resourceVersion, or makes it when there was none. `Moved` when it changed meanwhile (made,
    /// replaced or deleted by someone else): read it again.
    async fn write_files(&self, t: &Tenant, name: &SandboxName, uid: &str, files: &Files, existing: Option<&Secret>) -> std::result::Result<(), FilesWrite> {
        let api = self.secrets(t);
        let rv = existing.and_then(|s| s.metadata.resource_version.clone());
        let r = match rv {
            Some(rv) => api.replace(&secret_name(name), &PostParams::default(), &files.to_secret(name, &t.namespace, uid, Some(rv))).await.map(|_| ()),
            None => api.create(&PostParams::default(), &files.to_secret(name, &t.namespace, uid, None)).await.map(|_| ()),
        };
        match r {
            Ok(()) => Ok(()),
            Err(kube::Error::Api(s)) if s.is_conflict() || s.is_not_found() || s.is_already_exists() => Err(FilesWrite::Moved),
            Err(e) => Err(FilesWrite::Failed(files_unavailable(&e))),
        }
    }

    /// The pod's address, from the pod watch or else from Kubernetes.
    async fn pod_addr(&self, t: &Tenant, name: &SandboxName, port: u16) -> Result<SocketAddr> {
        let ip = match t.pod(name).and_then(|p| p.ip) {
            Some(ip) => ip,
            None => {
                let pod = Api::<Pod>::namespaced(self.client.clone(), &t.namespace)
                    .get_opt(name.as_str())
                    .await
                    .map_err(|e| err(ErrorCode::Unavailable, format!("finding its pod: {}", kube_said(&e))))?;
                pod.and_then(|p| p.status?.pod_ip).ok_or_else(|| err(ErrorCode::Unavailable, format!("sandbox {name}'s pod has no address yet")))?
            }
        };
        let ip = ip.parse().map_err(|_| err(ErrorCode::Internal, "its pod's address isn't an IP address"))?;
        Ok(SocketAddr::new(ip, port))
    }

    /// For the gateway's Rex route, and the repos and bundle routes: wakes it if it's paused, and
    /// holds the request until it's ready, it can't be, or `wake_timeout` passes. Its uid.
    async fn wake_and_hold(&self, t: &Tenant, name: &SandboxName, doing: &str, deleted: ErrorCode) -> Result<String> {
        let mut changed = t.changed.subscribe();
        let (ready, uid) = self.act_then(t, |tx| tx.wake(name, doing, deleted), |st, _| st.records.get(name).map(|r| r.status.uid.clone())).await?;
        let uid = uid.ok_or_else(|| err(ErrorCode::NotFound, format!("no sandbox {name}")))?;
        if ready {
            return Ok(uid);
        }
        let deadline = tokio::time::Instant::now() + self.cfg.wake_timeout;
        loop {
            changed.borrow_and_update();
            let answer = self
                .read(t, |st, rules| match st.records.get(name).filter(|r| r.status.uid == uid) {
                    Some(r) if r.status.phase == Phase::Ready => Some(Ok(uid.clone())),
                    Some(r) if r.status.phase == Phase::Starting => None,
                    None if deleted == ErrorCode::NotFound => Some(Err(err(ErrorCode::NotFound, format!("no sandbox {name}")))),
                    None => Some(Err(err(ErrorCode::WrongPhase, format!("sandbox {name} was deleted")))),
                    Some(r) if r.status.phase == Phase::Deleted && deleted == ErrorCode::NotFound => Some(Err(err(ErrorCode::NotFound, format!("no sandbox {name}")))),
                    Some(r) => Some(Err(err(ErrorCode::WrongPhase, format!("can't {doing} sandbox {name}: it's {}", r.status.phase)).with_sandbox(st.view(rules, r)))),
                })
                .await;
            if let Some(a) = answer {
                return a;
            }
            if tokio::time::timeout_at(deadline, changed.changed()).await.is_err() {
                return Err(err(ErrorCode::WakeTimeout, format!("sandbox {name} didn't become ready in time")));
            }
        }
    }

    async fn pass(&self, who: &Principal, name: SandboxName, to: Upstream, mut req: Request) -> Result<Response> {
        let t = self.tenant_of(who)?;
        let port = match to {
            Upstream::Rex => {
                self.wake_and_hold(&t, &name, "connect to", ErrorCode::NotFound).await?;
                // A connection to Rex is activity, and starts the idle time again.
                self.touch(&t, &name, now()).await;
                req.headers_mut().remove(deckhand::SANDBOX_HEADER);
                REX_PORT
            }
            Upstream::Deckhand => {
                // deckhand's routes never wake one, so nothing that polls a screen keeps it up.
                let uid = self
                    .read(&t, |st, rules| match st.records.get(&name) {
                        None => Err(err(ErrorCode::NotFound, format!("no sandbox {name}"))),
                        Some(r) if r.status.phase == Phase::Deleted => Err(err(ErrorCode::NotFound, format!("no sandbox {name}"))),
                        Some(r) if r.status.phase == Phase::Ready => Ok(r.status.uid.clone()),
                        Some(r) if r.status.phase == Phase::Starting => Err(err(ErrorCode::WrongPhase, format!("sandbox {name} is starting")).with_sandbox(st.view(rules, r))),
                        Some(r) => Err(err(ErrorCode::WrongPhase, format!("can't reach deckhand in sandbox {name}: it's {}", r.status.phase)).with_sandbox(st.view(rules, r))),
                    })
                    .await?;
                // Which sandbox it's for, as Yard says and never as the client does.
                let uid = http::HeaderValue::from_str(&uid).map_err(|e| err(ErrorCode::Internal, e.to_string()))?;
                req.headers_mut().insert(deckhand::SANDBOX_HEADER, uid);
                DECKHAND_PORT
            }
        };
        let addr = self.pod_addr(&t, &name, port).await?;
        gateway::proxy(addr, name.as_str(), req).await
    }
}

/// The most of deckhand's answer to a repository read: it says how the fetch went, no more.
const REPO_ANSWER_LIMIT: usize = 64 * 1024;
/// How long git may take to make a task's bundle, before its first byte.
const BUNDLE_START_LIMIT: Duration = Duration::from_secs(120);

/// A body that counts what passes through it.
fn counted(body: Body, seen: Arc<AtomicU64>) -> Body {
    Body::new(body.map_frame(move |f| {
        if let Some(d) = f.data_ref() {
            seen.fetch_add(d.len() as u64, Ordering::Relaxed);
        }
        f
    }))
}

/// deckhand's answer, read within a cap.
async fn small_answer(r: Response) -> Result<(http::StatusCode, Vec<u8>)> {
    let status = r.status();
    let mut body = r.into_body();
    let mut out = Vec::new();
    while let Some(frame) = body.frame().await {
        let frame = frame.map_err(|e| err(ErrorCode::Unavailable, format!("deckhand's answer broke off: {e}")))?;
        if let Ok(d) = frame.into_data() {
            if out.len() + d.len() > REPO_ANSWER_LIMIT {
                return Err(err(ErrorCode::Unavailable, "deckhand's answer was too long"));
            }
            out.extend_from_slice(&d);
        }
    }
    Ok((status, out))
}

/// deckhand's own word for why, cut to a line: for a message, never more.
fn said(bytes: &[u8]) -> String {
    let v: serde_json::Value = serde_json::from_slice(bytes).unwrap_or_default();
    let s: String = v["error"].as_str().unwrap_or("no reason given").chars().take(SAID_LIMIT).map(|c| if c.is_control() { ' ' } else { c }).collect();
    s
}

/// How much of what deckhand said goes in an answer. Its words come from the sandbox's side (git's
/// about a bundle), so they're cut short, and every control character is a space: nothing a
/// sandbox has git say can carry escape sequences to a client's terminal.
const SAID_LIMIT: usize = 300;

impl Ctl {
    /// The cancel: deckhand is told first, outside the lock, when the sandbox has a pod; then the
    /// task is marked, whatever deckhand said. Meanwhile the task work doesn't take deckhand's
    /// `canceled` for a cancel in the sandbox.
    async fn cancel(&self, t: &Arc<Tenant>, id: &TaskId) -> Result<Task> {
        let (uid, ip) = self
            .read(t, |st, _| {
                let r = st.tasks.get(id).ok_or_else(|| tasks::not_found(id))?;
                let up = tasks::sandbox_of(st, r).is_some_and(|s| s.status.phase == Phase::Ready);
                Ok::<_, ApiError>((!r.status.phase.is_finished()).then(|| (r.status.uid.clone(), up.then(|| (r.spec.sandbox.clone(), r.status.sandbox_uid.clone())))))
            })
            .await?
            .unzip();
        let Some(uid) = uid else { return self.read(t, |st, _| st.task(id)).await };
        let _canceling = t.canceling(&uid);
        let reached = match ip.flatten().map(|(name, sandbox)| t.pod(&name).and_then(|p| p.ip).map(|ip| deckhand::At { ip, sandbox })) {
            None => None,
            Some(None) => Some(false),
            // A client waits 20 s at most: past that, the interrupt is left to the task work.
            Some(Some(at)) => match deckhand::cancel(self, &at, &uid, Duration::from_secs(20)).await {
                Ok(_) => Some(true),
                Err(e) => {
                    log("canceling", json!({"tenant": t.namespace, "task": id, "error": e}));
                    Some(false)
                }
            },
        };
        let ((), view) = self.act_then(t, |tx| tx.cancel_task(id, &uid, reached, yard_types::task_reasons::REQUESTED), |st, _| st.task(id)).await?;
        view
    }
}

fn record_spec(spec: &SandboxSpec) -> YardSandboxSpec {
    YardSandboxSpec { template: spec.template.clone(), labels: spec.labels.clone(), annotations: spec.annotations.clone(), env: spec.env.clone(), idle: spec.idle, ttl: spec.ttl }
}

/// Everything a `PUT` compares but the files: the spec as sent, without its annotations.
fn same_but_files(a: &YardSandboxSpec, b: &YardSandboxSpec) -> bool {
    a.template == b.template && a.labels == b.labels && a.env == b.env && a.idle == b.idle && a.ttl == b.ttl
}

impl Backend for Ctl {
    async fn authenticate(&self, token: &str) -> Option<Principal> {
        let (id, secret) = token::parse(token)?;
        let record = self.tokens.read().expect("tokens").get(id).cloned()?;
        if !record.accepts(secret) {
            return None;
        }
        self.tenant(&record.tenant)?;
        Some(Principal { tenant: record.tenant, scopes: record.scopes })
    }

    async fn templates(&self, who: &Principal) -> Result<Vec<Template>> {
        let t = self.tenant_of(who)?;
        let allowed = t.allowed.read().expect("allowed").clone();
        let templates = self.templates.read().expect("templates");
        Ok(allowed.iter().filter_map(|n| templates.get(n).filter(|s| s.problem().is_none()).map(|s| s.view(n))).collect())
    }

    async fn template(&self, who: &Principal, name: &TemplateName) -> Result<Template> {
        let t = self.tenant_of(who)?;
        let allowed = t.allowed.read().expect("allowed").contains(name);
        let templates = self.templates.read().expect("templates");
        templates.get(name).filter(|s| allowed && s.problem().is_none()).map(|s| s.view(name)).ok_or_else(|| err(ErrorCode::NotFound, format!("no template {name}")))
    }

    async fn put_sandbox(&self, who: &Principal, name: &SandboxName, spec: SandboxSpec) -> Result<(bool, Sandbox)> {
        let t = self.tenant_of(who)?;
        let _one_at_a_time = t.lock_name(name).await;
        let want = record_spec(&spec);
        let found = self
            .read(&t, |st, rules| {
                Tx::new(st, rules, now()).check_put(name, &spec)?;
                Ok::<_, ApiError>(st.records.get(name).filter(|r| r.status.phase != Phase::Deleted).map(|r| (st.view(rules, r), r.spec.clone())))
            })
            .await?;
        if let Some((view, have)) = found {
            // The same spec, with each file as it is now.
            let same = same_but_files(&have, &want) && {
                let files = self.files(&t, name).await?.map(|s| Files::from_secret(&s)).unwrap_or_default();
                files.contents == spec.files.iter().map(|(k, v)| (k.clone(), v.0.clone())).collect::<BTreeMap<_, _>>()
            };
            return if same { Ok((false, view)) } else { Err(err(ErrorCode::SpecMismatch, format!("sandbox {name} is there with a different spec")).with_sandbox(view)) };
        }
        let uid = new_uid();
        let files =
            Files { contents: spec.files.iter().map(|(k, v)| (k.clone(), v.0.clone())).collect(), revisions: spec.files.keys().map(|k| (k.clone(), new_revision())).collect() };
        let mut written = false;
        for _ in 0..FILE_TRIES {
            let existing = self.files(&t, name).await?;
            match self.write_files(&t, name, &uid, &files, existing.as_ref()).await {
                Ok(()) => {
                    written = true;
                    break;
                }
                Err(FilesWrite::Moved) => continue,
                Err(FilesWrite::Failed(e)) => return Err(e),
            }
        }
        if !written {
            return Err(err(ErrorCode::Unavailable, format!("sandbox {name}'s files kept changing; try again")));
        }
        let statuses: Vec<FileStatus> = files.revisions.iter().map(|(key, revision)| FileStatus { key: key.clone(), revision: revision.clone() }).collect();
        let view = self
            .act_view(&t, name, |tx| {
                if tx.get(name).is_some_and(|r| r.status.phase != Phase::Deleted) {
                    return Err(err(ErrorCode::SpecMismatch, format!("sandbox {name} was made meanwhile")));
                }
                tx.check_spec(&spec)?;
                tx.create(name, want, uid, statuses);
                Ok(())
            })
            .await?;
        Ok((true, view))
    }

    async fn sandbox(&self, who: &Principal, name: &SandboxName) -> Result<Sandbox> {
        let t = self.tenant_of(who)?;
        self.read(&t, |st, rules| st.sandbox(rules, name)).await
    }

    async fn sandboxes(&self, who: &Principal, selectors: &[LabelSelector]) -> Result<SandboxList> {
        let t = self.tenant_of(who)?;
        // One moment: the list and its cursor under the same lock.
        Ok(self.read(&t, |st, rules| SandboxList { sandboxes: st.list(rules, selectors), cursor: CursorPos::new(&self.epoch, st.last_seq()).encode() }).await)
    }

    async fn patch_sandbox(&self, who: &Principal, name: &SandboxName, if_match: Option<Revision>, patch: SandboxPatch) -> Result<Sandbox> {
        let t = self.tenant_of(who)?;
        self.act_view(&t, name, |tx| tx.patch(name, if_match, patch)).await
    }

    async fn delete_sandbox(&self, who: &Principal, name: &SandboxName, volume: VolumeChoice) -> Result<Sandbox> {
        let t = self.tenant_of(who)?;
        self.act_view(&t, name, |tx| tx.delete_sandbox(name, volume)).await
    }

    async fn pause(&self, who: &Principal, name: &SandboxName) -> Result<Sandbox> {
        let t = self.tenant_of(who)?;
        self.act_view(&t, name, |tx| tx.pause(name)).await
    }

    async fn resume(&self, who: &Principal, name: &SandboxName) -> Result<Sandbox> {
        let t = self.tenant_of(who)?;
        self.act_view(&t, name, |tx| tx.resume(name)).await
    }

    async fn put_file(&self, who: &Principal, name: &SandboxName, key: &FileKey, if_match: Option<Revision>, bytes: Bytes) -> Result<Sandbox> {
        let t = self.tenant_of(who)?;
        let _one_at_a_time = t.lock_name(name).await;
        for _ in 0..FILE_TRIES {
            let (uid, revision) = self
                .read(&t, |st, rules| {
                    Tx::new(st, rules, now()).check_file(name, key, if_match.as_ref())?;
                    let r = &st.records[name];
                    Ok::<_, ApiError>((r.status.uid.clone(), r.status.files.iter().find(|f| &f.key == key).map(|f| f.revision.clone())))
                })
                .await?;
            let secret = self.files(&t, name).await?;
            let mut files = secret.as_ref().map(Files::from_secret).unwrap_or_default();
            let others: usize = files.contents.iter().filter(|(k, _)| *k != key).map(|(_, v)| v.len()).sum();
            validate_files_size(others + bytes.len())?;
            // The same contents, already this revision's: nothing changes.
            if files.contents.get(key).map(Vec::as_slice) == Some(&bytes[..]) && files.revisions.get(key) == revision.as_ref() {
                return self.read(&t, |st, rules| st.sandbox(rules, name)).await;
            }
            let new = new_revision();
            files.contents.insert(key.clone(), bytes.to_vec());
            files.revisions.insert(key.clone(), new.clone());
            match self.write_files(&t, name, &uid, &files, secret.as_ref()).await {
                Ok(()) => {}
                Err(FilesWrite::Moved) => continue,
                Err(FilesWrite::Failed(e)) => return Err(e),
            }
            return self
                .act_view(&t, name, |tx| {
                    tx.check_file(name, key, None)?;
                    if tx.get(name).is_none_or(|r| r.status.uid != uid) {
                        return Err(err(ErrorCode::NotFound, format!("sandbox {name} was deleted meanwhile")));
                    }
                    tx.file_changed(name, key, new);
                    Ok(())
                })
                .await;
        }
        Err(err(ErrorCode::Unavailable, format!("sandbox {name}'s files kept changing; try again")))
    }

    async fn events(&self, who: &Principal, from: Option<CursorPos>, wait: Duration, selectors: &[LabelSelector]) -> Result<EventPage> {
        let t = self.tenant_of(who)?;
        let mut changed = t.changed.subscribe();
        let deadline = tokio::time::Instant::now() + wait;
        let mut after = {
            let st = t.state.lock().await;
            match &from {
                None => st.last_seq(),
                Some(c) if c.epoch != self.epoch => return Err(cursor_expired()),
                Some(c) if c.seq > st.last_seq() => return Err(err(ErrorCode::InvalidRequest, "that cursor isn't one of Yard's")),
                Some(c) => c.seq,
            }
        };
        loop {
            changed.borrow_and_update();
            {
                let st = t.state.lock().await;
                match st.poll(after, selectors) {
                    Poll::Expired => return Err(cursor_expired()),
                    Poll::Events(events, through) if !events.is_empty() => return Ok(EventPage { events, cursor: CursorPos::new(&self.epoch, through).encode() }),
                    Poll::Events(_, through) => after = through,
                }
            }
            if tokio::time::timeout_at(deadline, changed.changed()).await.is_err() {
                return Ok(EventPage { events: vec![], cursor: CursorPos::new(&self.epoch, after).encode() });
            }
        }
    }

    async fn gateway(&self, who: &Principal, name: SandboxName, to: Upstream, req: Request) -> Response {
        self.pass(who, name, to, req).await.unwrap_or_else(|e| e.into_response())
    }

    async fn logs(&self, who: &Principal, name: &SandboxName, container: LogContainer, tail: u32) -> Result<LogLines> {
        self.container_log(&*self.tenant_of(who)?, name, container, tail).await
    }

    async fn egress(&self, who: &Principal, name: &SandboxName, tail: u32) -> Result<EgressList> {
        self.egress_decisions(&*self.tenant_of(who)?, name, tail).await
    }

    async fn put_repo(&self, who: &Principal, name: &SandboxName, repo: &RepoName, bundle: BundleIn) -> Result<RepoReceipt> {
        let t = self.tenant_of(who)?;
        let uid = self.wake_and_hold(&t, name, "put a repository in", ErrorCode::WrongPhase).await?;
        self.touch(&t, name, now()).await;
        let _transfer = t.transfer(name);
        let created = self.read(&t, |st, _| st.records.get(name).is_none_or(|r| !r.status.repos.contains_key(repo))).await;
        let addr = self.pod_addr(&t, name, DECKHAND_PORT).await?;
        let heads = bundle.heads.clone();
        let over = bundle.over();
        let sent = Arc::new(AtomicU64::new(0));
        let req = http::Request::builder()
            .method("PUT")
            .uri(format!("/v1/repos/{repo}"))
            .header(http::header::HOST, "deckhand")
            .header(deckhand::SANDBOX_HEADER, &uid)
            .header(http::header::CONTENT_TYPE, GIT_BUNDLE)
            .body(counted(bundle.body, sent.clone()))
            .map_err(|e| err(ErrorCode::Internal, e.to_string()))?;
        let exchange = async {
            let answer = gateway::proxy(addr, name.as_str(), req).await;
            // Cut off on its way for being too big: 413, whatever came of the rest.
            if over.load(Ordering::Relaxed) {
                return Err(BundleIn::too_large());
            }
            small_answer(answer?).await
        };
        let limit = |_| err(ErrorCode::Unavailable, format!("deckhand didn't take the bundle within {} minutes", TRANSFER_LIMIT.as_secs() / 60));
        let (status, body) = tokio::time::timeout(TRANSFER_LIMIT, exchange).await.map_err(limit)??;
        let size = sent.load(Ordering::Relaxed);
        match status.as_u16() {
            200 => {}
            400 | 422 => return Err(err(ErrorCode::InvalidRequest, format!("git didn't take the bundle: {}", said(&body)))),
            s => return Err(err(ErrorCode::Unavailable, format!("deckhand answered {s}: {}", said(&body)))),
        }
        log("repository", json!({"tenant": t.namespace, "sandbox": name, "repo": repo, "bytes": size}));
        self.act(&t, |tx| {
            if tx.get(name).is_some_and(|r| r.status.uid == uid && r.status.phase != Phase::Deleted) {
                tx.note(name, |s| tasks::merge_heads(s.repos.entry(repo.clone()).or_default(), &heads));
            }
            Ok(())
        })
        .await?;
        Ok(RepoReceipt { sandbox: name.clone(), repo: repo.clone(), created, bundle_bytes: size, heads })
    }

    async fn put_task(&self, who: &Principal, id: &TaskId, spec: TaskSpec) -> Result<(bool, Task)> {
        let t = self.tenant_of(who)?;
        spec.validate()?;
        let there = self
            .read(&t, |st, rules| {
                let tx = Tx::new(st, rules, now());
                if let Some(answer) = tx.existing_task(id, &spec) {
                    return Some(answer);
                }
                // Nothing is made for a task that couldn't run.
                if !st.records.get(&spec.sandbox).is_some_and(|r| r.status.phase != Phase::Deleted)
                    && let Some(create) = &spec.create
                    && let Err(e) = tx.check_task_create(&spec, create)
                {
                    return Some(Err(e));
                }
                None
            })
            .await;
        if let Some(answer) = there {
            return answer.map(|task| (false, task));
        }
        let missing = self.read(&t, |st, _| !st.records.get(&spec.sandbox).is_some_and(|r| r.status.phase != Phase::Deleted)).await;
        if missing && let Some(create) = &spec.create {
            match self.put_sandbox(who, &spec.sandbox, create.clone()).await {
                // Made meanwhile with another spec: that's the sandbox, and `create` isn't compared.
                Ok(_) => {}
                Err(e) if e.code() == ErrorCode::SpecMismatch => {}
                Err(e) => return Err(e),
            }
        }
        let (created, view) = self.act_then(&t, |tx| tx.create_task(id, &spec), |st, _| st.task(id)).await?;
        Ok((created, view?))
    }

    async fn task(&self, who: &Principal, id: &TaskId) -> Result<Task> {
        let t = self.tenant_of(who)?;
        self.read(&t, |st, _| st.task(id)).await
    }

    async fn tasks(&self, who: &Principal, selectors: &[LabelSelector], sandbox: Option<&SandboxName>) -> Result<TaskList> {
        let t = self.tenant_of(who)?;
        Ok(self.read(&t, |st, _| TaskList { tasks: st.task_list(selectors, sandbox), cursor: CursorPos::new(&self.epoch, st.last_seq()).encode() }).await)
    }

    async fn cancel_task(&self, who: &Principal, id: &TaskId) -> Result<Task> {
        let t = self.tenant_of(who)?;
        self.cancel(&t, id).await
    }

    async fn bundle(&self, who: &Principal, id: &TaskId) -> Result<Option<BundleOut>> {
        let t = self.tenant_of(who)?;
        let (name, uid, repo) = self.read(&t, |st, rules| tasks::bundle_target(st, rules, id)).await?;
        let woke = self.wake_and_hold(&t, &name, "read a bundle from", ErrorCode::WrongPhase).await?;
        if woke != uid {
            return Err(err(ErrorCode::WrongPhase, format!("task {id}'s sandbox was deleted")));
        }
        // A read: not activity, but the sandbox isn't paused under it (see TRANSFER_LIMIT).
        let transfer = t.transfer(&name);
        let addr = self.pod_addr(&t, &name, DECKHAND_PORT).await?;
        let branch = TaskSpec::branch(id);
        let req = http::Request::builder()
            .method("GET")
            .uri(format!("/v1/repos/{repo}/bundle?branch={}", branch.replace('/', "%2F")))
            .header(http::header::HOST, "deckhand")
            .header(deckhand::SANDBOX_HEADER, &uid)
            .body(Body::empty())
            .map_err(|e| err(ErrorCode::Internal, e.to_string()))?;
        // git makes the bundle before its first byte: that has its limit too.
        let r = tokio::time::timeout(BUNDLE_START_LIMIT, gateway::proxy(addr, name.as_str(), req))
            .await
            .map_err(|_| err(ErrorCode::Unavailable, format!("deckhand didn't start the bundle within {} s", BUNDLE_START_LIMIT.as_secs())))??;
        match r.status().as_u16() {
            200 => {
                let length = r.headers().get(http::header::CONTENT_LENGTH).and_then(|v| v.to_str().ok()?.parse::<u64>().ok());
                // The sandbox stays up while the bundle is read, up to TRANSFER_LIMIT.
                let body = Body::new(r.into_body().map_frame(move |f| {
                    let _ = &transfer;
                    f
                }));
                Ok(Some(match length {
                    Some(n) => BundleOut::sized(body, n)?,
                    None => BundleOut::capped(body),
                }))
            }
            204 => Ok(None),
            413 => Err(BundleIn::too_large()),
            s => {
                let (_, body) = small_answer(r).await?;
                Err(err(ErrorCode::Unavailable, format!("deckhand answered {s}: {}", said(&body))))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_deckhand_said_is_one_short_printable_line() {
        let body = serde_json::json!({"error": format!("fatal: \u{1b}]52;c;ZXZpbA==\u{7}\u{1b}[2J\u{9b}31m\nnext line\r{}", "x".repeat(2000))}).to_string();
        let s = said(body.as_bytes());
        assert!(!s.chars().any(char::is_control), "{s:?}");
        assert!(s.starts_with("fatal:  ]52;c;ZXZpbA==  [2J 31m next line "), "{s:?}");
        assert_eq!(s.chars().count(), SAID_LIMIT);
        assert_eq!(said(b"not json"), "no reason given");
    }
}
