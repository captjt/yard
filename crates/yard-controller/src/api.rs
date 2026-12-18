//! API v0 on the controller: `yard-server` parses and checks every request (tokens, scopes,
//! names, bodies and their limits), and this answers them from the tenant's memory, its Secrets
//! and its pods.

use std::{collections::BTreeMap, net::SocketAddr, sync::Arc, time::Duration};

use axum::{extract::Request, response::IntoResponse, response::Response};
use bytes::Bytes;
use k8s_openapi::api::core::v1::{Pod, Secret};
use kube::{Api, api::PostParams};
use yard_server::{ApiError, Backend, CursorPos, Principal, Upstream, cursor_expired, err};
use yard_types::{
    ErrorCode, EventPage, FileKey, FileStatus, LabelSelector, Phase, Revision, Sandbox, SandboxList, SandboxName, SandboxPatch, SandboxSpec, Template, TemplateName, VolumeChoice,
    validate_files_size,
};

use crate::{
    crd::YardSandboxSpec,
    ctl::{Ctl, Tenant, kube_said},
    gateway,
    objects::{DECKHAND_PORT, Files, REX_PORT, secret_name},
    store::{Poll, Tx, new_revision, new_uid, now},
    token,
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

    /// For the gateway's Rex route: wakes it if it's paused, and holds the request until it's
    /// ready, it can't be, or `wake_timeout` passes.
    async fn wake_and_hold(&self, t: &Tenant, name: &SandboxName) -> Result<()> {
        let mut changed = t.changed.subscribe();
        let (ready, uid) = self.act_then(t, |tx| tx.wake(name, "connect to"), |st, _| st.records.get(name).map(|r| r.status.uid.clone())).await?;
        if ready {
            return Ok(());
        }
        let deadline = tokio::time::Instant::now() + self.cfg.wake_timeout;
        loop {
            changed.borrow_and_update();
            let answer = self
                .read(t, |st, rules| match st.records.get(name).filter(|r| Some(&r.status.uid) == uid.as_ref()) {
                    Some(r) if r.status.phase == Phase::Ready => Some(Ok(())),
                    Some(r) if r.status.phase == Phase::Starting => None,
                    None => Some(Err(err(ErrorCode::NotFound, format!("no sandbox {name}")))),
                    Some(r) if r.status.phase == Phase::Deleted => Some(Err(err(ErrorCode::NotFound, format!("no sandbox {name}")))),
                    Some(r) => Some(Err(err(ErrorCode::WrongPhase, format!("can't connect to sandbox {name}: it's {}", r.status.phase)).with_sandbox(st.view(rules, r)))),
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

    async fn pass(&self, who: &Principal, name: SandboxName, to: Upstream, req: Request) -> Result<Response> {
        let t = self.tenant_of(who)?;
        let port = match to {
            Upstream::Rex => {
                self.wake_and_hold(&t, &name).await?;
                // A connection to Rex is activity, and starts the idle time again.
                self.touch(&t, &name, now()).await;
                REX_PORT
            }
            Upstream::Deckhand => {
                // deckhand's routes never wake one, so nothing that polls a screen keeps it up.
                self.read(&t, |st, rules| match st.records.get(&name) {
                    None => Err(err(ErrorCode::NotFound, format!("no sandbox {name}"))),
                    Some(r) if r.status.phase == Phase::Deleted => Err(err(ErrorCode::NotFound, format!("no sandbox {name}"))),
                    Some(r) if r.status.phase == Phase::Ready => Ok(()),
                    Some(r) if r.status.phase == Phase::Starting => Err(err(ErrorCode::WrongPhase, format!("sandbox {name} is starting")).with_sandbox(st.view(rules, r))),
                    Some(r) => Err(err(ErrorCode::WrongPhase, format!("can't reach deckhand in sandbox {name}: it's {}", r.status.phase)).with_sandbox(st.view(rules, r))),
                })
                .await?;
                DECKHAND_PORT
            }
        };
        let addr = self.pod_addr(&t, &name, port).await?;
        gateway::proxy(addr, name.as_str(), req).await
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
}
