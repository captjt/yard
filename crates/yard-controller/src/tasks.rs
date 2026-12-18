//! Tasks in the controller: their rules, and the work that delivers each one and follows its
//! agent through deckhand.
//!
//! The rules are the fake's: a task follows its sandbox while it's undelivered (`queued`,
//! `starting`), is cut off (`failed`, `interrupted`) when its pod goes while its agent is on it,
//! fails with its sandbox, and stays `waiting` across a pause; at the next `ready` it's still
//! `waiting` only if its agent came back to the same question.
//!
//! What deckhand says is input, never truth: the controller asks it about one task, by its uid,
//! outside the tenant's lock, and then decides under the lock only if nothing moved meanwhile
//! (the task, its sandbox's uid and generation, the sandbox still `ready`). Nothing deckhand says
//! can name or move another task, sandbox or tenant.

use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    sync::{Arc, Mutex},
    time::Duration as StdDuration,
};

use serde_json::json;
use yard_server::{ApiError, err};
use yard_types::{ErrorCode, LabelSelector, Phase, SandboxEventType, SandboxName, SandboxSpec, Task, TaskId, TaskPhase, TaskSpec, Template, reasons, task_reasons};

use crate::{
    crd::{YardSandbox, YardTask, YardTaskSpec, YardTaskStatus},
    ctl::{Ctl, Tenant, log},
    deckhand::{self, Delivery, Seen, State},
    store::{Step, TenantState, Tx, new_uid},
};

/// How long a sandbox's `ready` is held for the tasks that were waiting in its earlier pod.
pub const SETTLE: StdDuration = StdDuration::from_secs(30);

pub fn not_found(id: &TaskId) -> ApiError {
    err(ErrorCode::NotFound, format!("no task {id}"))
}

fn same(have: &YardTaskSpec, want: &TaskSpec) -> bool {
    have.sandbox == want.sandbox && have.agent == want.agent && have.prompt == want.prompt && have.repo == want.repo && have.git_ref == want.git_ref && have.labels == want.labels
}

impl TenantState {
    pub fn task_view(&self, id: &TaskId, r: &YardTask) -> Task {
        let sandbox = self.records.get(&r.spec.sandbox).filter(|s| s.status.uid == r.status.sandbox_uid);
        let st = &r.status;
        Task {
            id: id.clone(),
            uid: st.uid.clone(),
            sandbox: r.spec.sandbox.clone(),
            sandbox_uid: st.sandbox_uid.clone(),
            agent: r.spec.agent.clone(),
            prompt: r.spec.prompt.clone(),
            repo: r.spec.repo.clone(),
            git_ref: r.spec.git_ref.clone(),
            labels: r.spec.labels.clone(),
            phase: st.phase,
            position: if st.phase == TaskPhase::Queued { sandbox.and_then(|s| self.position(s)) } else { None },
            reason: st.reason.clone(),
            message: st.message.clone(),
            sandbox_phase: sandbox.map(|s| s.status.phase),
            session: st.session.clone(),
            pane: st.pane.clone(),
            branch: r.spec.repo.as_ref().map(|_| TaskSpec::branch(id)),
            created_at: st.created_at,
            phase_at: st.phase_at,
            delivered_at: st.delivered_at,
            finished_at: st.finished_at,
        }
    }

    pub fn task(&self, id: &TaskId) -> Result<Task, ApiError> {
        self.tasks.get(id).map(|r| self.task_view(id, r)).ok_or_else(|| not_found(id))
    }

    pub fn task_list(&self, selectors: &[LabelSelector], sandbox: Option<&SandboxName>) -> Vec<Task> {
        self.tasks
            .iter()
            .filter(|(_, r)| LabelSelector::all_match(selectors, &r.spec.labels) && sandbox.is_none_or(|s| &r.spec.sandbox == s))
            .map(|(id, r)| self.task_view(id, r))
            .collect()
    }

    /// The sandbox's tasks that were waiting in an earlier pod than `generation`'s.
    pub fn carried(&self, name: &SandboxName, generation: u64) -> Vec<(TaskId, String)> {
        let Some(uid) = self.records.get(name).map(|r| &r.status.uid) else { return vec![] };
        self.tasks
            .iter()
            .filter(|(_, t)| &t.spec.sandbox == name && &t.status.sandbox_uid == uid && t.status.phase == TaskPhase::Waiting && t.status.generation != Some(generation))
            .map(|(id, t)| (id.clone(), t.status.uid.clone()))
            .collect()
    }

    /// Whether a task holds the sandbox awake (one not yet delivered, `delivered` or `working`),
    /// and whether one waits.
    pub fn task_hold(&self, name: &SandboxName) -> (bool, bool) {
        let Some(uid) = self.records.get(name).map(|r| &r.status.uid) else { return (false, false) };
        let mine = || self.tasks.values().filter(|t| &t.spec.sandbox == name && &t.status.sandbox_uid == uid);
        let held = |t: &YardTask| matches!(t.status.phase, TaskPhase::Queued | TaskPhase::Starting | TaskPhase::Delivered | TaskPhase::Working);
        (mine().any(held), mine().any(|t| t.status.phase == TaskPhase::Waiting))
    }
}

impl Tx<'_> {
    pub fn task_get(&self, id: &TaskId) -> Option<&YardTask> {
        match self.task_work.get(id) {
            Some(w) => w.as_ref(),
            None => self.st.tasks.get(id),
        }
    }

    fn task_rec(&mut self, id: &TaskId) -> &mut YardTask {
        if !self.task_work.contains_key(id) {
            let r = self.st.tasks.get(id).cloned();
            self.task_work.insert(id.clone(), r);
        }
        self.task_work.get_mut(id).and_then(Option::as_mut).expect("a task")
    }

    fn task_step(&mut self, id: &TaskId, event: bool) {
        let record = self.task_get(id).cloned();
        self.steps.push(Step::Task { id: id.clone(), record, event });
    }

    /// The tasks of the sandbox by that name as it is now (its uid's).
    fn tasks_of(&self, name: &SandboxName) -> Vec<TaskId> {
        let Some(uid) = self.get(name).map(|r| r.status.uid.clone()) else { return vec![] };
        let ids: BTreeSet<TaskId> = self.st.tasks.keys().chain(self.task_work.keys()).cloned().collect();
        ids.into_iter().filter(|id| self.task_get(id).is_some_and(|t| &t.spec.sandbox == name && t.status.sandbox_uid == uid)).collect()
    }

    /// The task moves to `phase`: activity in its sandbox, as an agent's move is.
    fn set_task_phase(&mut self, id: &TaskId, phase: TaskPhase) {
        let now = self.now;
        let t = self.task_rec(id);
        t.status.phase = phase;
        t.status.phase_at = now;
        if phase == TaskPhase::Working {
            t.status.seen_working = true;
        }
        if phase.is_finished() {
            t.status.finished_at = Some(now);
        }
        let sandbox = t.spec.sandbox.clone();
        self.saw_activity(&sandbox, now);
        self.task_step(id, true);
    }

    fn finish_task(&mut self, id: &TaskId, phase: TaskPhase, reason: &str, message: Option<String>) {
        let now = self.now;
        let t = self.task_rec(id);
        t.status.phase = phase;
        t.status.phase_at = now;
        t.status.finished_at = Some(now);
        t.status.reason = Some(reason.into());
        if message.is_some() {
            t.status.message = message;
        }
        self.task_step(id, true);
    }

    /// Undelivered tasks show whether their sandbox is queued or on its way.
    pub(crate) fn tasks_follow(&mut self, name: &SandboxName) {
        let phase = if self.get(name).is_some_and(|r| r.status.phase == Phase::Queued) { TaskPhase::Queued } else { TaskPhase::Starting };
        let now = self.now;
        for id in self.tasks_of(name) {
            let have = self.task_get(&id).map(|t| t.status.phase);
            if matches!(have, Some(TaskPhase::Queued | TaskPhase::Starting)) && have != Some(phase) {
                let t = self.task_rec(&id);
                t.status.phase = phase;
                t.status.phase_at = now;
                self.task_step(&id, true);
            }
        }
    }

    /// Its pod goes: a task its agent was on is cut off.
    pub(crate) fn interrupt_tasks(&mut self, name: &SandboxName) {
        for id in self.tasks_of(name) {
            if self.task_get(&id).is_some_and(|t| matches!(t.status.phase, TaskPhase::Delivered | TaskPhase::Working)) {
                self.finish_task(&id, TaskPhase::Failed, task_reasons::INTERRUPTED, None);
            }
        }
    }

    /// Its sandbox failed or was deleted: every unfinished task fails with it.
    pub(crate) fn fail_tasks(&mut self, name: &SandboxName, reason: &str) {
        for id in self.tasks_of(name) {
            if self.task_get(&id).is_some_and(|t| !t.status.phase.is_finished()) {
                self.finish_task(&id, TaskPhase::Failed, reason, None);
            }
        }
    }

    /// At a new pod's `ready`: a task waiting in the earlier pod stays waiting only if its agent
    /// came back to its question (`survived`); one delivered or working there was cut off.
    pub fn settle_tasks(&mut self, name: &SandboxName, settled: &Settled) {
        let Some(generation) = self.get(name).filter(|r| r.status.phase == Phase::Ready).map(|r| r.status.generation) else { return };
        for id in self.tasks_of(name) {
            let Some(t) = self.task_get(&id) else { continue };
            if t.status.generation == Some(generation) {
                continue;
            }
            match t.status.phase {
                TaskPhase::Waiting if settled.waiting.contains(&id) => {
                    let t = self.task_rec(&id);
                    t.status.generation = Some(generation);
                    t.status.seen_working = false;
                    self.task_step(&id, false);
                }
                TaskPhase::Waiting | TaskPhase::Delivered | TaskPhase::Working => {
                    let why = settled.why.get(&id).cloned();
                    self.finish_task(&id, TaskPhase::Failed, task_reasons::INTERRUPTED, why);
                }
                _ => {}
            }
        }
    }

    /// `PUT /v1/tasks/{id}` of a task that's there: the same spec answers it, another is 409.
    pub fn existing_task(&self, id: &TaskId, spec: &TaskSpec) -> Option<Result<Task, ApiError>> {
        let r = self.task_get(id)?;
        let view = self.st.task_view(id, r);
        Some(if same(&r.spec, spec) { Ok(view) } else { Err(err(ErrorCode::SpecMismatch, format!("task {id} is there with a different spec")).with_task(view)) })
    }

    fn template_view(&self, name: &yard_types::TemplateName) -> Option<Template> {
        self.rules.templates.get(name).map(|t| t.view(name))
    }

    /// A task that would make its sandbox: the checks before anything is made.
    pub fn check_task_create(&self, spec: &TaskSpec, create: &SandboxSpec) -> Result<(), ApiError> {
        self.check_spec(create)?;
        let template = self.template_view(&create.template).ok_or_else(|| err(ErrorCode::UnknownTemplate, format!("no template {}", create.template)))?;
        if !template.tasks {
            return Err(err(ErrorCode::TasksDisabled, format!("template {} takes no tasks", template.name)));
        }
        spec.validate_for(&template)?;
        if let Some(repo) = &spec.repo {
            return Err(err(ErrorCode::UnknownRepo, format!("a new sandbox has no repository {repo}: put it in first")));
        }
        Ok(())
    }

    /// A new task in the sandbox its spec names (there, and not deleted), resuming it when it's
    /// paused, released or failed. `false` when the same task was made meanwhile.
    pub fn create_task(&mut self, id: &TaskId, spec: &TaskSpec) -> Result<bool, ApiError> {
        if let Some(there) = self.existing_task(id, spec) {
            return there.map(|_| false);
        }
        let name = &spec.sandbox;
        let r = self.get(name).filter(|r| r.status.phase != Phase::Deleted).ok_or_else(|| err(ErrorCode::NotFound, format!("no sandbox {name}, and no create to make it with")))?;
        let view = || self.st.view(self.rules, r);
        let Some(template) = self.template_view(&r.spec.template) else {
            return Err(err(ErrorCode::TasksDisabled, format!("sandbox {name}'s template {} isn't on this cluster any more", r.spec.template)).with_sandbox(view()));
        };
        if !template.tasks {
            return Err(err(ErrorCode::TasksDisabled, format!("sandbox {name}'s template {} takes no tasks", template.name)).with_sandbox(view()));
        }
        spec.validate_for(&template)?;
        if let Some(repo) = &spec.repo
            && !r.status.repos.contains_key(repo)
        {
            return Err(err(ErrorCode::UnknownRepo, format!("sandbox {name} has no repository {repo}")).with_sandbox(view()));
        }
        match r.status.phase {
            Phase::Paused => self.start(name, SandboxEventType::Resumed, reasons::RESUMED),
            Phase::Released | Phase::Failed => self.admit_or_queue(name, SandboxEventType::Resumed, SandboxEventType::Resumed, reasons::RESUMED),
            _ => {}
        }
        let now = self.now;
        // Work given to it: activity, as an agent's move is.
        self.saw_activity(name, now);
        let s = &self.get(name).expect("there").status;
        let (phase, reason) = match s.phase {
            Phase::Queued => (TaskPhase::Queued, None),
            // A resume its template refused: the task fails with it.
            Phase::Failed => (TaskPhase::Failed, Some(task_reasons::SANDBOX_FAILED.to_string())),
            _ => (TaskPhase::Starting, None),
        };
        let status = YardTaskStatus {
            uid: new_uid(),
            sandbox_uid: s.uid.clone(),
            phase,
            reason,
            message: None,
            generation: None,
            session: None,
            pane: None,
            created_at: now,
            phase_at: now,
            delivered_at: None,
            finished_at: phase.is_finished().then_some(now),
            seen_working: false,
            interrupt_pending: false,
        };
        let record_spec = YardTaskSpec {
            sandbox: name.clone(),
            agent: spec.agent.clone(),
            prompt: spec.prompt.clone(),
            repo: spec.repo.clone(),
            git_ref: spec.git_ref.clone(),
            labels: spec.labels.clone(),
        };
        let record = YardTask::new(id.as_str(), &self.st.namespace, record_spec, status);
        self.task_work.insert(id.clone(), Some(record));
        self.task_step(id, true);
        Ok(true)
    }

    /// `DELETE /v1/tasks/{id}`: `reached` says whether deckhand was told (`None`: not asked,
    /// its sandbox had no pod). A finished task stays as it is.
    pub fn cancel_task(&mut self, id: &TaskId, uid: &str, reached: Option<bool>, reason: &str) -> Result<(), ApiError> {
        let t = self.task_get(id).ok_or_else(|| not_found(id))?;
        if t.status.uid != uid || t.status.phase.is_finished() {
            return Ok(());
        }
        let delivered = t.status.delivered_at.is_some();
        let sandbox = t.spec.sandbox.clone();
        // Its agent may have its prompt (or be about to): it's stopped when deckhand can be told.
        let pending = reached != Some(true) && (delivered || reached.is_some());
        self.task_rec(id).status.interrupt_pending = pending;
        self.finish_task(id, TaskPhase::Canceled, reason, pending.then(|| "canceled; its agent couldn't be reached, so it's interrupted when its sandbox is next ready".into()));
        let now = self.now;
        self.saw_activity(&sandbox, now);
        Ok(())
    }

    /// A canceled task's agent was interrupted: nothing a client sees changes. A record deleted
    /// outside goes now: that was all it waited for.
    pub fn interrupted(&mut self, id: &TaskId, uid: &str) {
        if self.task_get(id).is_some_and(|t| t.status.uid == uid && t.status.interrupt_pending) {
            self.task_rec(id).status.interrupt_pending = false;
            if self.task_get(id).is_some_and(|t| t.metadata.deletion_timestamp.is_some()) {
                self.drop_task(id);
            } else {
                self.task_step(id, false);
            }
        }
    }

    /// Its record deleted outside (`kubectl delete`, which leaves it with a deletion time): the
    /// operator means it. An unfinished task is canceled, reason `external`, and its agent
    /// interrupted when deckhand can be told; the record goes once nothing is owed its agent.
    pub fn task_deleted_outside(&mut self, id: &TaskId, uid: &str) -> Result<(), ApiError> {
        let Some(t) = self.task_get(id).filter(|t| t.status.uid == uid) else { return Ok(()) };
        if !t.status.phase.is_finished() {
            self.cancel_task(id, uid, Some(false), yard_types::task_reasons::EXTERNAL)?;
        }
        if self.task_get(id).is_some_and(|t| t.metadata.deletion_timestamp.is_some() && released(self.st, t)) {
            self.drop_task(id);
        }
        Ok(())
    }

    /// What deckhand said about a task, asked when its sandbox was `ready` at `generation`:
    /// taken only if that's still so, and only for that task. `canceling`: an API cancel is on
    /// its way, and marks the task itself; deckhand's `canceled` is its doing.
    pub fn task_seen(&mut self, id: &TaskId, uid: &str, generation: u64, seen: &Seen, canceling: bool) {
        if canceling && seen.state == State::Canceled {
            return;
        }
        if seen.uid != uid {
            return;
        }
        let Some(t) = self.task_get(id).filter(|t| t.status.uid == uid) else { return };
        let up = self.get(&t.spec.sandbox).is_some_and(|s| s.status.uid == t.status.sandbox_uid && s.status.phase == Phase::Ready && s.status.generation == generation);
        if !up {
            return;
        }
        let phase = t.status.phase;
        if phase.is_finished() {
            // Canceled while its delivery was on its way: its agent has it, so it's stopped.
            if phase == TaskPhase::Canceled && matches!(seen.state, State::Delivered | State::Working | State::Waiting) && !t.status.interrupt_pending {
                self.task_rec(id).status.interrupt_pending = true;
                self.task_step(id, false);
            }
            return;
        }
        let undelivered = matches!(phase, TaskPhase::Queued | TaskPhase::Starting);
        if !undelivered && t.status.generation != Some(generation) {
            return;
        }
        let message = seen.message();
        match seen.state {
            State::Undelivered | State::Delivering => {}
            State::NotReady => {
                if undelivered && t.status.message != message {
                    self.task_rec(id).status.message = message;
                    self.task_step(id, false);
                }
            }
            State::Delivered | State::Working | State::Waiting | State::Done => {
                if undelivered {
                    let now = self.now;
                    let t = self.task_rec(id);
                    t.status.delivered_at = Some(now);
                    t.status.generation = Some(generation);
                    t.status.message = None;
                    self.set_task_phase(id, TaskPhase::Delivered);
                }
                let (session, pane) = (seen.session(), seen.pane());
                let t = self.task_rec(id);
                if session.is_some() && (t.status.session != session || t.status.pane != pane) {
                    t.status.session = session;
                    t.status.pane = pane;
                    self.task_step(id, false);
                }
                let have = self.task_get(id).map(|t| t.status.phase).unwrap_or(phase);
                let want = match seen.state {
                    State::Working => Some(TaskPhase::Working),
                    State::Waiting => Some(TaskPhase::Waiting),
                    State::Done => Some(TaskPhase::Done),
                    // Never backwards: a deckhand that restarted may not have seen it work.
                    _ => None,
                };
                if let Some(want) = want.filter(|w| *w != have) {
                    // Rex's `done` after the prompt was typed, in this pod, is the agent's own word
                    // that a turn ran, even one too quick to be seen: it was working first.
                    if want == TaskPhase::Done && !self.task_get(id).is_some_and(|t| t.status.seen_working) {
                        self.set_task_phase(id, TaskPhase::Working);
                    }
                    self.set_task_phase(id, want);
                }
            }
            State::Failed => self.finish_task(id, TaskPhase::Failed, task_reasons::AGENT_FAILED, message.or_else(|| Some("the agent stopped with an error".into()))),
            State::Interrupted => self.finish_task(id, TaskPhase::Failed, task_reasons::INTERRUPTED, message),
            State::UnknownRef => self.finish_task(id, TaskPhase::Failed, task_reasons::UNKNOWN_REF, message),
            State::Full => self.finish_task(id, TaskPhase::Failed, task_reasons::SANDBOX_FULL, message.or_else(|| Some("its sandbox's sessions are all in use".into()))),
            State::Undeliverable => self.finish_task(id, TaskPhase::Failed, task_reasons::UNDELIVERABLE, message),
            // Not through the API (which marks it before deckhand hears): canceled in the sandbox.
            State::Canceled => self.finish_task(id, TaskPhase::Canceled, task_reasons::EXTERNAL, message.or_else(|| Some("canceled in its sandbox, not through the API".into()))),
        }
    }

    /// Puts right what a commit stopped part way can leave (it writes one record at a time, and
    /// stops at the first it can't): each tick, under the lock, so at load too. What it did.
    /// - An unfinished task whose sandbox is gone (deleted, or another by its name) fails with
    ///   it; one whose sandbox failed, likewise.
    /// - One `delivered` or `working` where there's no pod was cut off.
    /// - One `waiting` from an earlier pod, in a sandbox ready since without settling it, was cut
    ///   off: nothing asked whether its agent came back.
    /// - One not yet delivered, in a sandbox paused for idleness, resumes it.
    pub fn repair_tasks(&mut self) -> Vec<(TaskId, &'static str)> {
        let mut done = vec![];
        let ids: Vec<TaskId> = self.st.tasks.keys().cloned().collect();
        for id in ids {
            let Some(t) = self.task_get(&id).filter(|t| !t.status.phase.is_finished()) else { continue };
            let (name, phase, generation) = (t.spec.sandbox.clone(), t.status.phase, t.status.generation);
            let Some(s) = self.get(&name).filter(|s| s.status.uid == t.status.sandbox_uid && s.status.phase != Phase::Deleted) else {
                self.finish_task(&id, TaskPhase::Failed, task_reasons::SANDBOX_DELETED, None);
                done.push((id, "its sandbox is gone"));
                continue;
            };
            let s = &s.status;
            match phase {
                _ if s.phase == Phase::Failed => {
                    self.finish_task(&id, TaskPhase::Failed, task_reasons::SANDBOX_FAILED, None);
                    done.push((id, "its sandbox failed"));
                }
                TaskPhase::Delivered | TaskPhase::Working if !s.phase.has_pod() => {
                    self.finish_task(&id, TaskPhase::Failed, task_reasons::INTERRUPTED, None);
                    done.push((id, "its sandbox has no pod"));
                }
                TaskPhase::Waiting if s.phase == Phase::Ready && generation != Some(s.generation) => {
                    let why = "it was waiting in an earlier pod, and nothing asked whether its agent came back".to_string();
                    self.finish_task(&id, TaskPhase::Failed, task_reasons::INTERRUPTED, Some(why));
                    done.push((id, "it wasn't settled in its sandbox's new pod"));
                }
                TaskPhase::Queued | TaskPhase::Starting if s.phase == Phase::Paused && s.reason.as_deref() == Some(reasons::IDLE) => {
                    self.start(&name, SandboxEventType::Resumed, reasons::RESUMED);
                    done.push((id, "its sandbox was paused for idleness before it was delivered"));
                }
                _ => {}
            }
        }
        done
    }

    /// A finished task whose retention is over.
    pub fn drop_task(&mut self, id: &TaskId) {
        self.task_work.insert(id.clone(), None);
        self.steps.push(Step::Task { id: id.clone(), record: None, event: false });
    }
}

/// What to do for a task now.
enum Next {
    Deliver(Delivery),
    Follow { after: State, working_seen: bool },
    Interrupt,
}

struct Job {
    next: Next,
    at: deckhand::At,
    generation: u64,
}

fn job(st: &TenantState, id: &TaskId, uid: &str, ip: Option<String>) -> Option<Job> {
    let t = st.tasks.get(id).filter(|t| t.status.uid == uid)?;
    let s = st.records.get(&t.spec.sandbox).filter(|s| s.status.uid == t.status.sandbox_uid && s.status.phase == Phase::Ready)?;
    let generation = s.status.generation;
    let next = match t.status.phase {
        TaskPhase::Queued | TaskPhase::Starting => Next::Deliver(Delivery {
            id: id.clone(),
            uid: uid.into(),
            agent: t.spec.agent.clone(),
            prompt: t.spec.prompt.clone(),
            repo: t.spec.repo.clone(),
            git_ref: t.spec.git_ref.clone(),
        }),
        TaskPhase::Delivered | TaskPhase::Working | TaskPhase::Waiting if t.status.generation == Some(generation) => {
            let after = match t.status.phase {
                TaskPhase::Working => State::Working,
                TaskPhase::Waiting => State::Waiting,
                _ => State::Delivered,
            };
            Next::Follow { after, working_seen: t.status.seen_working }
        }
        TaskPhase::Canceled if t.status.interrupt_pending => Next::Interrupt,
        _ => return None,
    };
    Some(Job { next, at: deckhand::At { ip: ip?, sandbox: s.status.uid.clone() }, generation })
}

/// The task work: every task that has something to do has one loop doing it. Woken by every
/// commit, and every few seconds.
pub async fn run(ctl: Arc<Ctl>) {
    let busy: Arc<Mutex<HashSet<(String, String)>>> = Arc::default();
    loop {
        let tenants: Vec<Arc<Tenant>> = ctl.tenants.read().expect("tenants").values().cloned().collect();
        for t in tenants {
            let ids: Vec<(TaskId, String)> = {
                let st = t.state.lock().await;
                st.tasks
                    .iter()
                    .filter(|(_, r)| !r.status.phase.is_finished() || r.status.interrupt_pending)
                    .filter(|(_, r)| st.records.get(&r.spec.sandbox).is_some_and(|s| s.status.uid == r.status.sandbox_uid && s.status.phase == Phase::Ready))
                    .map(|(id, r)| (id.clone(), r.status.uid.clone()))
                    .collect()
            };
            for (id, uid) in ids {
                let key = (t.namespace.clone(), uid.clone());
                if !busy.lock().expect("busy").insert(key.clone()) {
                    continue;
                }
                let (ctl, t, busy) = (ctl.clone(), t.clone(), busy.clone());
                tokio::spawn(async move {
                    work(&ctl, &t, &id, &uid).await;
                    // A tenant Kubernetes is refusing: its task isn't tried again before its wait.
                    tokio::time::sleep(t.refused_wait()).await;
                    busy.lock().expect("busy").remove(&key);
                });
            }
        }
        tokio::select! {
            _ = ctl.tasks_wake.notified() => {}
            _ = tokio::time::sleep(StdDuration::from_secs(3)) => {}
        }
    }
}

/// One task's loop, while there's something to do for it. A round takes a second at least,
/// whatever deckhand answers: its long poll is its own to keep, and an answer that comes back at
/// once and moves nothing mustn't spin.
async fn work(ctl: &Arc<Ctl>, t: &Arc<Tenant>, id: &TaskId, uid: &str) {
    loop {
        let round = tokio::time::Instant::now();
        let ip = {
            let name = t.state.lock().await.tasks.get(id).map(|r| r.spec.sandbox.clone());
            name.and_then(|n| t.pod(&n)).and_then(|p| p.ip)
        };
        let Some(job) = ctl.read(t, |st, _| job(st, id, uid, ip)).await else { return };
        let generation = job.generation;
        match job.next {
            Next::Deliver(d) => {
                log("delivering", json!({"tenant": t.namespace, "task": deckhand::describe(&d)}));
                match deckhand::deliver(ctl, &job.at, &d).await {
                    Ok(seen) => {
                        log("deckhand", json!({"tenant": t.namespace, "task": id, "state": seen.state.as_str()}));
                        let wait = matches!(seen.state, State::NotReady | State::Delivering | State::Undelivered);
                        decide(ctl, t, |tx| tx.task_seen(id, uid, generation, &seen, t.is_canceling(uid))).await;
                        if wait {
                            tokio::time::sleep(StdDuration::from_secs(3)).await;
                        }
                    }
                    Err(e) => {
                        log("delivering", json!({"tenant": t.namespace, "task": id, "error": e}));
                        let seen = delivery_failed(uid, &e);
                        decide(ctl, t, |tx| tx.task_seen(id, uid, generation, &seen, t.is_canceling(uid))).await;
                        tokio::time::sleep(StdDuration::from_secs(5)).await;
                    }
                }
            }
            Next::Follow { after, working_seen } => {
                let hint = working_seen.then_some(State::Working);
                match deckhand::look(ctl, &job.at, uid, Some(after), StdDuration::from_secs(25), None, hint).await {
                    Ok(seen) => {
                        if seen.state != after {
                            log("deckhand", json!({"tenant": t.namespace, "task": id, "state": seen.state.as_str()}));
                        }
                        decide(ctl, t, |tx| tx.task_seen(id, uid, generation, &seen, t.is_canceling(uid))).await;
                    }
                    Err(e) => {
                        log("following", json!({"tenant": t.namespace, "task": id, "error": e}));
                        tokio::time::sleep(StdDuration::from_secs(5)).await;
                    }
                }
            }
            Next::Interrupt => match deckhand::cancel(ctl, &job.at, uid, SETTLE + StdDuration::from_secs(15)).await {
                Ok(_) => {
                    log("interrupted", json!({"tenant": t.namespace, "task": id}));
                    decide(ctl, t, |tx| tx.interrupted(id, uid)).await;
                }
                Err(e) => {
                    log("interrupting", json!({"tenant": t.namespace, "task": id, "error": e}));
                    tokio::time::sleep(StdDuration::from_secs(5)).await;
                }
            },
        }
        tokio::time::sleep_until(round + StdDuration::from_secs(1)).await;
    }
}

/// A delivery deckhand couldn't make, and didn't say why it never will: on the task while it's
/// asked again, so one that keeps failing says why.
fn delivery_failed(uid: &str, e: &str) -> Seen {
    Seen { uid: uid.to_string(), state: State::NotReady, message: Some(format!("not delivered yet, and asked again: {e}")), session: None, pane: None }
}

async fn decide(ctl: &Ctl, t: &Tenant, f: impl FnOnce(&mut Tx)) {
    if let Err(e) = ctl
        .act(t, |tx| {
            f(tx);
            Ok(())
        })
        .await
    {
        log("tasks", json!({"tenant": t.namespace, "error": e.body.error.message}));
        tokio::time::sleep(StdDuration::from_secs(1)).await;
    }
}

/// Before a new pod's `ready`: asks deckhand, for each task that was waiting in the earlier pod,
/// whether its agent came back to its question. Each is settled the moment its agent reports;
/// [`SETTLE`] is only the most an agent that never reports is waited for.
/// What the earlier pod's waiting tasks came back as in a new one.
#[derive(Debug, Default)]
pub struct Settled {
    /// Their agents came back to their questions.
    pub waiting: BTreeSet<TaskId>,
    /// Why the others didn't, as deckhand says (one line, capped), when it said.
    pub why: BTreeMap<TaskId, String>,
}

pub async fn settle(ctl: &Ctl, at: &deckhand::At, tasks: &[(TaskId, String)]) -> Settled {
    let deadline = tokio::time::Instant::now() + SETTLE;
    // A pod just started: its deckhand (or its Rex) may not answer at once. One that doesn't is
    // asked again, each task on its own, until SETTLE is up.
    let asks = tasks.iter().map(|(id, uid)| async move {
        let seen = retried(deadline, StdDuration::from_secs(1), |left| deckhand::look(ctl, at, uid, None, StdDuration::ZERO, Some(left), None)).await;
        (id.clone(), seen)
    });
    let mut out = Settled::default();
    for (id, seen) in futures::future::join_all(asks).await {
        match seen {
            Ok(s) if s.state == State::Waiting => {
                out.waiting.insert(id);
            }
            Ok(s) => {
                if let Some(m) = s.message() {
                    out.why.insert(id, m);
                }
            }
            Err(_) => {
                out.why.insert(id, "its sandbox's deckhand didn't answer when the pod started".into());
            }
        }
    }
    out
}

/// Asks until it answers, `every` apart, while there's time before `deadline`; `ask` gets the time
/// left.
async fn retried<T, F: Future<Output = Result<T, String>>>(deadline: tokio::time::Instant, every: StdDuration, mut ask: impl FnMut(StdDuration) -> F) -> Result<T, String> {
    loop {
        match ask(deadline.saturating_duration_since(tokio::time::Instant::now())).await {
            Err(_) if tokio::time::Instant::now() + every < deadline => tokio::time::sleep(every).await,
            r => return r,
        }
    }
}

/// The finished tasks whose retention is over, and when the next one's is.
pub fn retention(st: &TenantState, now: yard_types::Time, keep: StdDuration) -> (Vec<(TaskId, String)>, Option<yard_types::Time>) {
    let mut due = vec![];
    let mut next: Option<yard_types::Time> = None;
    for (id, t) in &st.tasks {
        let Some(finished) = t.status.finished_at else { continue };
        // Deleted outside: it goes as soon as nothing is owed its agent.
        let at = if t.metadata.deletion_timestamp.is_some() && released(st, t) { now } else { crate::store::plus(finished, keep) };
        if at <= now {
            due.push((id.clone(), t.status.uid.clone()));
        } else {
            next = Some(next.map_or(at, |n| n.min(at)));
        }
    }
    (due, next)
}

/// A finished task owes its agent nothing: no interrupt, or none that could still be given (its
/// sandbox is gone).
fn released(st: &TenantState, t: &YardTask) -> bool {
    t.status.phase.is_finished() && (!t.status.interrupt_pending || sandbox_of(st, t).is_none_or(|s| s.status.phase == Phase::Deleted))
}

/// The sandbox's record for a task's own checks.
pub fn sandbox_of<'a>(st: &'a TenantState, t: &YardTask) -> Option<&'a YardSandbox> {
    st.records.get(&t.spec.sandbox).filter(|s| s.status.uid == t.status.sandbox_uid)
}

/// The heads a bundle brought, put with what the repository had.
pub fn merge_heads(have: &mut Vec<yard_types::BundleHead>, came: &[yard_types::BundleHead]) {
    for h in came {
        have.retain(|e| e.name != h.name);
        have.push(h.clone());
    }
}

/// For `GET /v1/tasks/{id}/bundle`: the task's sandbox, to wake and hold for, and its repository.
pub fn bundle_target(st: &TenantState, rules: &crate::store::Rules, id: &TaskId) -> Result<(SandboxName, String, yard_types::RepoName), ApiError> {
    let t = st.tasks.get(id).ok_or_else(|| not_found(id))?;
    let view = || st.task_view(id, t);
    let Some(repo) = t.spec.repo.clone() else {
        return Err(err(ErrorCode::NoBranch, format!("task {id} has no repository, so no branch")).with_task(view()));
    };
    if t.status.delivered_at.is_none() {
        return Err(err(ErrorCode::WrongPhase, format!("task {id} hasn't been delivered")).with_task(view()));
    }
    match sandbox_of(st, t) {
        Some(s) if s.status.phase != Phase::Deleted => Ok((t.spec.sandbox.clone(), s.status.uid.clone(), repo)),
        Some(s) => Err(err(ErrorCode::WrongPhase, format!("task {id}'s sandbox was deleted")).with_sandbox(st.view(rules, s))),
        None => Err(err(ErrorCode::WrongPhase, format!("task {id}'s sandbox was deleted")).with_task(view())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::tests::{World, make, n};

    fn spec(sandbox: &str) -> TaskSpec {
        serde_json::from_value(json!({"sandbox": sandbox, "agent": "scripted", "prompt": "Do the thing."})).unwrap()
    }

    fn id(s: &str) -> TaskId {
        s.parse().unwrap()
    }

    fn seen(uid: &str, state: State) -> Seen {
        serde_json::from_value(json!({"uid": uid, "state": state.as_str(), "session": "s1", "pane": "b1"})).unwrap()
    }

    fn task(w: &World, t: &str) -> YardTask {
        w.st.tasks[&id(t)].clone()
    }

    async fn ready(w: &mut World, name: &str) -> u64 {
        let generation = w.st.records[&n(name)].status.generation;
        w.act(|tx| Ok(tx.become_ready(&n(name), generation, "pod"))).await.unwrap();
        generation
    }

    /// A sandbox, ready, with a task delivered in it: the task's uid and the generation.
    async fn delivered(w: &mut World, sandbox: &str, t: &str) -> (String, u64) {
        make(w, sandbox, "t").await;
        w.act(|tx| tx.create_task(&id(t), &spec(sandbox))).await.unwrap();
        let generation = ready(w, sandbox).await;
        let uid = task(w, t).status.uid;
        w.act(|tx| {
            tx.task_seen(&id(t), &uid, generation, &seen(&uid, State::Delivered), false);
            Ok(())
        })
        .await
        .unwrap();
        (uid, generation)
    }

    async fn says(w: &mut World, t: &str, uid: &str, generation: u64, state: State) {
        w.act(|tx| {
            tx.task_seen(&id(t), uid, generation, &seen(uid, state), false);
            Ok(())
        })
        .await
        .unwrap();
    }

    fn phase(w: &World, t: &str) -> (TaskPhase, Option<String>) {
        let r = task(w, t);
        (r.status.phase, r.status.reason)
    }

    #[tokio::test]
    async fn an_undelivered_task_follows_its_sandbox_and_is_delivered_once_it_says_so() {
        let mut w = World::new();
        make(&mut w, "a", "t").await;
        w.act(|tx| tx.create_task(&id("t1"), &spec("a"))).await.unwrap();
        assert_eq!(phase(&w, "t1").0, TaskPhase::Starting);
        w.act(|tx| tx.pause(&n("a"))).await.unwrap();
        assert_eq!(phase(&w, "t1").0, TaskPhase::Starting, "undelivered across a pause");
        w.act(|tx| tx.resume(&n("a"))).await.unwrap();
        let generation = ready(&mut w, "a").await;
        assert_eq!(phase(&w, "t1").0, TaskPhase::Starting, "ready isn't delivered");
        let uid = task(&w, "t1").status.uid;
        says(&mut w, "t1", &uid, generation, State::NotReady).await;
        assert_eq!(phase(&w, "t1").0, TaskPhase::Starting);
        says(&mut w, "t1", &uid, generation, State::Delivered).await;
        let r = task(&w, "t1");
        assert_eq!((r.status.phase, r.status.generation, r.status.session.as_deref()), (TaskPhase::Delivered, Some(generation), Some("s1")));
        assert!(r.status.delivered_at.is_some());
        // Kubernetes holds what memory does.
        assert_eq!(w.w.task("t1").unwrap().status, r.status);
        assert_eq!(w.kinds().iter().filter(|k| k.starts_with("t1:")).collect::<Vec<_>>(), ["t1:starting", "t1:delivered"]);
    }

    #[tokio::test]
    async fn done_is_said_only_after_working_in_the_same_pod() {
        let mut w = World::new();
        let (uid, generation) = delivered(&mut w, "a", "t1").await;
        // A deckhand that restarted and didn't see it work says delivered: never backwards.
        says(&mut w, "t1", &uid, generation, State::Working).await;
        says(&mut w, "t1", &uid, generation, State::Delivered).await;
        assert_eq!(phase(&w, "t1").0, TaskPhase::Working);
        assert!(task(&w, "t1").status.seen_working);
        says(&mut w, "t1", &uid, generation, State::Waiting).await;
        assert_eq!(phase(&w, "t1").0, TaskPhase::Waiting);
        says(&mut w, "t1", &uid, generation, State::Done).await;
        let r = task(&w, "t1");
        assert_eq!(r.status.phase, TaskPhase::Done);
        assert!(r.status.finished_at.is_some());
        // Finished: nothing moves it after.
        says(&mut w, "t1", &uid, generation, State::Working).await;
        assert_eq!(phase(&w, "t1").0, TaskPhase::Done);
    }

    #[tokio::test]
    async fn done_straight_from_delivered_was_working_first() {
        let mut w = World::new();
        let (uid, generation) = delivered(&mut w, "a", "t1").await;
        // A turn too quick to be seen: Rex's `done`, after the prompt was typed, in this pod.
        says(&mut w, "t1", &uid, generation, State::Done).await;
        let r = task(&w, "t1");
        assert_eq!(r.status.phase, TaskPhase::Done);
        assert!(r.status.seen_working);
        assert_eq!(w.kinds().iter().filter(|k| k.starts_with("t1:")).collect::<Vec<_>>(), ["t1:starting", "t1:delivered", "t1:working", "t1:done"]);
    }

    #[tokio::test]
    async fn a_pause_that_isnt_written_leaves_its_tasks_as_they_were() {
        let mut w = World::new();
        let (uid, generation) = delivered(&mut w, "a", "t1").await;
        says(&mut w, "t1", &uid, generation, State::Working).await;
        *w.w.fail.lock().unwrap() = Some("a".into());
        assert!(w.act(|tx| tx.pause(&n("a"))).await.is_err());
        assert_eq!(phase(&w, "t1").0, TaskPhase::Working, "the pod is still there, and so is its agent");
        assert_eq!(w.w.task("t1").unwrap().status.phase, TaskPhase::Working);
        *w.w.fail.lock().unwrap() = None;
        w.act(|tx| tx.pause(&n("a"))).await.unwrap();
        assert_eq!(phase(&w, "t1"), (TaskPhase::Failed, Some("interrupted".into())));
    }

    #[tokio::test]
    async fn a_record_gone_outside_takes_its_tasks_with_it() {
        let mut w = World::new();
        let (uid, generation) = delivered(&mut w, "a", "t1").await;
        says(&mut w, "t1", &uid, generation, State::Waiting).await;
        // As watch's `vanished` does.
        w.st.gone_outside(&n("a"), crate::store::now());
        w.act(|tx| {
            tx.fail_tasks(&n("a"), task_reasons::SANDBOX_DELETED);
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(phase(&w, "t1"), (TaskPhase::Failed, Some("sandbox_deleted".into())));
    }

    #[tokio::test]
    async fn a_delivery_that_fails_says_why_and_one_with_no_room_fails_at_once() {
        let mut w = World::new();
        make(&mut w, "a", "t").await;
        w.act(|tx| tx.create_task(&id("t1"), &spec("a"))).await.unwrap();
        let generation = ready(&mut w, "a").await;
        let uid = task(&w, "t1").status.uid;
        // An error deckhand gives back: on the task, still starting.
        let failed = delivery_failed(&uid, "deckhand answered 502 Bad Gateway");
        w.act(|tx| {
            tx.task_seen(&id("t1"), &uid, generation, &failed, false);
            Ok(())
        })
        .await
        .unwrap();
        let r = task(&w, "t1");
        assert_eq!(r.status.phase, TaskPhase::Starting);
        assert_eq!(r.status.message.as_deref(), Some("not delivered yet, and asked again: deckhand answered 502 Bad Gateway"));
        // No room: failed at once, with deckhand's count.
        let full: Seen = serde_json::from_value(
            json!({"uid": uid, "state": "full", "message": "its sandbox has 2 sessions and all are in use, by unfinished tasks or by people: Rex there allows no more"}),
        )
        .unwrap();
        w.act(|tx| {
            tx.task_seen(&id("t1"), &uid, generation, &full, false);
            Ok(())
        })
        .await
        .unwrap();
        let r = task(&w, "t1");
        assert_eq!((r.status.phase, r.status.reason.as_deref()), (TaskPhase::Failed, Some(task_reasons::SANDBOX_FULL)));
        assert!(r.status.message.as_deref().is_some_and(|m| m.starts_with("its sandbox has 2 sessions")), "{:?}", r.status.message);
        // Refused for good: likewise.
        w.act(|tx| tx.create_task(&id("t2"), &spec("a"))).await.unwrap();
        let uid = task(&w, "t2").status.uid;
        says(&mut w, "t2", &uid, generation, State::Undeliverable).await;
        assert_eq!(phase(&w, "t2"), (TaskPhase::Failed, Some(task_reasons::UNDELIVERABLE.to_string())));
    }

    #[tokio::test]
    async fn a_cancel_in_the_sandbox_is_external() {
        let mut w = World::new();
        let (uid, generation) = delivered(&mut w, "a", "t1").await;
        says(&mut w, "t1", &uid, generation, State::Canceled).await;
        let r = task(&w, "t1");
        assert_eq!((r.status.phase, r.status.reason.as_deref()), (TaskPhase::Canceled, Some(task_reasons::EXTERNAL)));
        assert!(r.status.message.is_some());
    }

    #[tokio::test]
    async fn deckhands_canceled_during_an_api_cancel_is_the_apis() {
        let mut w = World::new();
        let (uid, generation) = delivered(&mut w, "a", "t1").await;
        says(&mut w, "t1", &uid, generation, State::Working).await;
        // The API told deckhand; the task work's long poll hears `canceled` before the API marks it.
        let t = Arc::new(crate::ctl::Tenant::new("t", BTreeSet::new(), vec![], vec![]));
        let first = t.canceling(&uid);
        let second = t.canceling(&uid);
        w.act(|tx| {
            tx.task_seen(&id("t1"), &uid, generation, &seen(&uid, State::Canceled), t.is_canceling(&uid));
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(phase(&w, "t1"), (TaskPhase::Working, None), "left for the API to mark");
        w.act(|tx| tx.cancel_task(&id("t1"), &uid, Some(true), task_reasons::REQUESTED)).await.unwrap();
        assert_eq!(phase(&w, "t1"), (TaskPhase::Canceled, Some(task_reasons::REQUESTED.into())));
        drop(first);
        assert!(t.is_canceling(&uid), "two cancels at once: noted till both end");
        drop(second);
        assert!(!t.is_canceling(&uid));
    }

    #[tokio::test]
    async fn a_pod_that_dies_while_its_template_is_gone_interrupts_its_agents_task() {
        let mut w = World::new();
        delivered(&mut w, "a", "t1").await;
        w.act(|tx| tx.create_task(&id("t2"), &spec("a"))).await.unwrap();
        w.templates.remove(&"t".parse::<yard_types::TemplateName>().unwrap());
        w.act(|tx| {
            tx.restart(&n("a"));
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(w.phase("a"), Phase::Failed);
        assert_eq!(phase(&w, "t1"), (TaskPhase::Failed, Some(task_reasons::INTERRUPTED.into())), "its agent had it");
        assert_eq!(phase(&w, "t2"), (TaskPhase::Failed, Some(task_reasons::SANDBOX_FAILED.into())), "never delivered");
    }

    /// The repair, decided and written: what it did.
    async fn repair(w: &mut World) -> Vec<&'static str> {
        w.act(|tx| Ok(tx.repair_tasks().into_iter().map(|(_, what)| what).collect())).await.unwrap()
    }

    /// Runs `f` with every write of task `t` failing, as Kubernetes might: its sandbox's goes in.
    async fn task_write_fails(w: &mut World, t: &str, f: impl FnOnce(&mut Tx)) {
        *w.w.fail.lock().unwrap() = Some(t.into());
        let r = w
            .act(|tx| {
                f(tx);
                Ok(())
            })
            .await;
        *w.w.fail.lock().unwrap() = None;
        assert!(r.is_err(), "the commit stopped at the task");
    }

    #[tokio::test]
    async fn the_repair_fails_an_unfinished_task_whose_sandbox_is_gone() {
        let mut w = World::new();
        delivered(&mut w, "a", "t1").await;
        task_write_fails(&mut w, "t1", |tx| tx.delete_sandbox(&n("a"), yard_types::VolumeChoice::Delete).map(|_| ()).unwrap()).await;
        assert_eq!((w.phase("a"), phase(&w, "t1").0), (Phase::Deleted, TaskPhase::Delivered), "left part way");
        assert_eq!(repair(&mut w).await, ["its sandbox is gone"]);
        assert_eq!(phase(&w, "t1"), (TaskPhase::Failed, Some(task_reasons::SANDBOX_DELETED.into())));
        assert!(repair(&mut w).await.is_empty(), "once");
    }

    #[tokio::test]
    async fn the_repair_interrupts_a_task_at_work_where_theres_no_pod() {
        let mut w = World::new();
        let (uid, generation) = delivered(&mut w, "a", "t1").await;
        says(&mut w, "t1", &uid, generation, State::Working).await;
        task_write_fails(&mut w, "t1", |tx| tx.stop_pod(&n("a"), Phase::Paused, "requested")).await;
        assert_eq!((w.phase("a"), phase(&w, "t1").0), (Phase::Paused, TaskPhase::Working), "left part way");
        assert_eq!(repair(&mut w).await, ["its sandbox has no pod"]);
        assert_eq!(phase(&w, "t1"), (TaskPhase::Failed, Some(task_reasons::INTERRUPTED.into())));
    }

    #[tokio::test]
    async fn the_repair_interrupts_a_waiting_task_its_new_pod_never_settled() {
        let mut w = World::new();
        let (uid, generation) = delivered(&mut w, "a", "t1").await;
        says(&mut w, "t1", &uid, generation, State::Waiting).await;
        w.act(|tx| {
            tx.restart(&n("a"));
            Ok(())
        })
        .await
        .unwrap();
        let g2 = w.st.records[&n("a")].status.generation;
        task_write_fails(&mut w, "t1", |tx| {
            assert!(tx.become_ready(&n("a"), g2, "pod2"));
            tx.settle_tasks(&n("a"), &Settled::default());
        })
        .await;
        assert_eq!((w.phase("a"), phase(&w, "t1").0), (Phase::Ready, TaskPhase::Waiting), "left part way");
        assert_eq!(repair(&mut w).await, ["it wasn't settled in its sandbox's new pod"]);
        let r = task(&w, "t1");
        assert_eq!((r.status.phase, r.status.reason.as_deref()), (TaskPhase::Failed, Some(task_reasons::INTERRUPTED)));
        assert!(r.status.message.is_some_and(|m| m.contains("earlier pod")));
    }

    #[tokio::test]
    async fn an_undelivered_task_is_activity_holds_a_pause_off_and_resumes_one_that_came_anyway() {
        let mut w = World::new();
        make(&mut w, "a", "t").await;
        ready(&mut w, "a").await;
        w.act(|tx| {
            tx.create_task(&id("t1"), &spec("a"))?;
            assert_eq!(tx.active_at(&n("a")), Some(tx.now), "a task given to it is activity");
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(w.st.task_hold(&n("a")), (true, false), "not yet delivered: held awake");
        // Paused for idleness all the same (as before this was so): the repair resumes it.
        w.act(|tx| {
            tx.stop_pod(&n("a"), Phase::Paused, reasons::IDLE);
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(phase(&w, "t1").0, TaskPhase::Starting);
        assert_eq!(repair(&mut w).await, ["its sandbox was paused for idleness before it was delivered"]);
        let r = &w.st.records[&n("a")].status;
        assert_eq!((r.phase, r.reason.as_deref()), (Phase::Starting, Some(reasons::RESUMED)));
    }

    #[tokio::test(start_paused = true)]
    async fn a_settle_asks_again_until_its_time_is_up() {
        let start = tokio::time::Instant::now();
        let deadline = start + SETTLE;
        let mut asked = vec![];
        let r = retried(deadline, StdDuration::from_secs(1), |left| {
            asked.push(left);
            let n = asked.len();
            async move { if n < 3 { Err("not yet".to_string()) } else { Ok(n) } }
        })
        .await;
        assert_eq!(r, Ok(3), "answered the third time");
        assert_eq!(asked[0], SETTLE);
        assert!(asked[2] < asked[0], "each with the time left");
        let mut n = 0;
        let r: Result<(), String> = retried(deadline, StdDuration::from_secs(1), |_| {
            n += 1;
            async { Err("never".to_string()) }
        })
        .await;
        assert_eq!(r, Err("never".to_string()));
        assert!(n >= 28 && tokio::time::Instant::now() <= deadline, "asked till the time was up ({n}), not past it");
    }

    #[tokio::test]
    async fn a_task_cut_off_is_never_called_done() {
        let mut w = World::new();
        let (uid, generation) = delivered(&mut w, "a", "t1").await;
        w.act(|tx| tx.pause(&n("a"))).await.unwrap();
        assert_eq!(phase(&w, "t1"), (TaskPhase::Failed, Some("interrupted".into())), "delivered, then paused");
        w.act(|tx| tx.resume(&n("a"))).await.unwrap();
        let next = ready(&mut w, "a").await;
        for g in [generation, next] {
            says(&mut w, "t1", &uid, g, State::Done).await;
        }
        assert_eq!(phase(&w, "t1").0, TaskPhase::Failed, "an answer after can't make it done");

        let (uid2, generation2) = delivered(&mut w, "b", "t2").await;
        says(&mut w, "t2", &uid2, generation2, State::Working).await;
        w.act(|tx| {
            tx.restart(&n("b"));
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(phase(&w, "t2"), (TaskPhase::Failed, Some("interrupted".into())), "working, then its pod died");
    }

    #[tokio::test]
    async fn an_answer_from_another_pod_or_about_another_task_is_dropped() {
        let mut w = World::new();
        let (uid, generation) = delivered(&mut w, "a", "t1").await;
        says(&mut w, "t1", &uid, generation + 1, State::Done).await;
        says(&mut w, "t1", "another-uid", generation, State::Done).await;
        let other = seen("another-uid", State::Done);
        w.act(|tx| {
            tx.task_seen(&id("t1"), &uid, generation, &other, false);
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(phase(&w, "t1").0, TaskPhase::Delivered, "only an answer about it, from its pod, moves it");
        w.act(|tx| tx.pause(&n("a"))).await.unwrap();
        says(&mut w, "t1", &uid, generation, State::Done).await;
        assert_eq!(phase(&w, "t1").0, TaskPhase::Failed, "nor one that arrives once the pod is gone");
    }

    #[tokio::test]
    async fn a_waiting_task_is_carried_only_if_its_agent_came_back() {
        let mut w = World::new();
        let (u1, g1) = delivered(&mut w, "a", "t1").await;
        w.act(|tx| tx.create_task(&id("t2"), &spec("a"))).await.unwrap();
        let u2 = task(&w, "t2").status.uid;
        says(&mut w, "t2", &u2, g1, State::Delivered).await;
        for (t, u) in [("t1", &u1), ("t2", &u2)] {
            says(&mut w, t, u, g1, State::Working).await;
            says(&mut w, t, u, g1, State::Waiting).await;
        }
        w.act(|tx| tx.pause(&n("a"))).await.unwrap();
        assert_eq!(phase(&w, "t1").0, TaskPhase::Waiting, "waiting across the pause");
        w.act(|tx| tx.resume(&n("a"))).await.unwrap();
        let g2 = w.st.records[&n("a")].status.generation;
        let mut carried: Vec<_> = w.st.carried(&n("a"), g2).into_iter().map(|(t, _)| t.to_string()).collect();
        carried.sort();
        assert_eq!(carried, ["t1", "t2"]);
        let settled = Settled { waiting: BTreeSet::from([id("t1")]), why: BTreeMap::from([(id("t2"), "its agent came back idle, not waiting".to_string())]) };
        w.act(|tx| {
            assert!(tx.become_ready(&n("a"), g2, "pod2"));
            tx.settle_tasks(&n("a"), &settled);
            Ok(())
        })
        .await
        .unwrap();
        let r = task(&w, "t1");
        assert_eq!((r.status.phase, r.status.generation, r.status.seen_working), (TaskPhase::Waiting, Some(g2), false), "carried, and not yet seen working here");
        assert_eq!(phase(&w, "t2"), (TaskPhase::Failed, Some("interrupted".into())));
        assert_eq!(task(&w, "t2").status.message.as_deref(), Some("its agent came back idle, not waiting"), "and why");
        // In the new pod: idle without working there isn't done.
        says(&mut w, "t1", &u1, g2, State::Working).await;
        says(&mut w, "t1", &u1, g2, State::Done).await;
        assert_eq!(phase(&w, "t1").0, TaskPhase::Done);
    }

    #[tokio::test]
    async fn a_cancel_marks_it_at_once_and_remembers_an_agent_it_couldnt_reach() {
        let mut w = World::new();
        make(&mut w, "a", "t").await;
        w.act(|tx| tx.create_task(&id("t1"), &spec("a"))).await.unwrap();
        let u1 = task(&w, "t1").status.uid;
        w.act(|tx| tx.cancel_task(&id("t1"), &u1, None, task_reasons::REQUESTED)).await.unwrap();
        let r = task(&w, "t1");
        assert_eq!((r.status.phase, r.status.interrupt_pending, r.status.message), (TaskPhase::Canceled, false, None), "never delivered: just marked");

        let (u2, generation) = delivered(&mut w, "b", "t2").await;
        w.act(|tx| tx.cancel_task(&id("t2"), &u2, Some(false), task_reasons::REQUESTED)).await.unwrap();
        let r = task(&w, "t2");
        assert_eq!((r.status.phase, r.status.interrupt_pending), (TaskPhase::Canceled, true));
        assert!(r.status.message.is_some(), "it says the interrupt is pending");
        let before = r.status.clone();
        w.act(|tx| tx.cancel_task(&id("t2"), &u2, Some(true), task_reasons::REQUESTED)).await.unwrap();
        assert_eq!(task(&w, "t2").status, before, "a finished task stays as it is");
        let events = w.kinds().len();
        w.act(|tx| {
            tx.interrupted(&id("t2"), &u2);
            Ok(())
        })
        .await
        .unwrap();
        let r = task(&w, "t2");
        assert!(!r.status.interrupt_pending);
        assert_eq!((r.status.phase, r.status.message.is_some()), (TaskPhase::Canceled, true), "nothing a client sees changes");
        assert_eq!(w.kinds().len(), events, "and no event");
        says(&mut w, "t2", &u2, generation, State::Working).await;
        assert!(task(&w, "t2").status.interrupt_pending, "a canceled task's agent seen at work is stopped again");
    }

    #[tokio::test]
    async fn a_task_fails_with_its_sandbox_and_is_dropped_after_its_retention() {
        let mut w = World::new();
        delivered(&mut w, "a", "t1").await;
        w.act(|tx| tx.delete_sandbox(&n("a"), yard_types::VolumeChoice::Delete)).await.unwrap();
        assert_eq!(phase(&w, "t1"), (TaskPhase::Failed, Some("sandbox_deleted".into())));
        let finished = task(&w, "t1").status.finished_at.unwrap();
        let keep = StdDuration::from_secs(3600);
        assert!(retention(&w.st, finished, keep).0.is_empty());
        let (due, _) = retention(&w.st, crate::store::plus(finished, keep), keep);
        assert_eq!(due.len(), 1);
        w.act(|tx| {
            tx.drop_task(&id("t1"));
            Ok(())
        })
        .await
        .unwrap();
        assert!(w.st.tasks.is_empty() && w.w.task("t1").is_none());
    }

    /// `kubectl delete` on a task's record: the watch puts its deletion time in memory, then acts.
    async fn deleted_outside(w: &mut World, t: &str) {
        let uid = task(w, t).status.uid;
        w.st.tasks.get_mut(&id(t)).unwrap().metadata.deletion_timestamp =
            Some(k8s_openapi::apimachinery::pkg::apis::meta::v1::Time(crate::store::now().0.to_string().parse().expect("a time is a time")));
        w.act(|tx| tx.task_deleted_outside(&id(t), &uid)).await.unwrap();
    }

    fn gone(w: &World, t: &str) -> bool {
        !w.st.tasks.contains_key(&id(t)) && w.w.task(t).is_none()
    }

    #[tokio::test]
    async fn a_finished_tasks_record_deleted_outside_goes_at_once() {
        let mut w = World::new();
        let (uid, generation) = delivered(&mut w, "a", "t1").await;
        says(&mut w, "t1", &uid, generation, State::Working).await;
        says(&mut w, "t1", &uid, generation, State::Done).await;
        assert_eq!(phase(&w, "t1").0, TaskPhase::Done);
        deleted_outside(&mut w, "t1").await;
        assert!(gone(&w, "t1"), "its seven days don't hold it");
        // Its ID is free: a new task takes it.
        w.act(|tx| tx.create_task(&id("t1"), &spec("a"))).await.unwrap();
        assert_ne!(task(&w, "t1").status.uid, uid);
    }

    #[tokio::test]
    async fn a_live_tasks_record_deleted_outside_is_canceled_and_goes_once_its_agent_is_interrupted() {
        let mut w = World::new();
        let (uid, generation) = delivered(&mut w, "a", "t1").await;
        says(&mut w, "t1", &uid, generation, State::Working).await;
        deleted_outside(&mut w, "t1").await;
        let r = task(&w, "t1");
        assert_eq!((r.status.phase, r.status.reason.as_deref(), r.status.interrupt_pending), (TaskPhase::Canceled, Some(task_reasons::EXTERNAL), true));
        let finished = r.status.finished_at.unwrap();
        assert!(retention(&w.st, finished, StdDuration::from_secs(3600)).0.is_empty(), "held while its agent is owed an interrupt");
        w.act(|tx| {
            tx.interrupted(&id("t1"), &uid);
            Ok(())
        })
        .await
        .unwrap();
        assert!(gone(&w, "t1"), "interrupted: nothing more to wait for");
    }

    #[tokio::test]
    async fn an_interrupt_its_sandbox_cant_take_any_more_doesnt_hold_a_deleted_record() {
        let mut w = World::new();
        let (uid, _) = delivered(&mut w, "a", "t1").await;
        w.act(|tx| tx.cancel_task(&id("t1"), &uid, Some(false), task_reasons::REQUESTED)).await.unwrap();
        deleted_outside(&mut w, "t1").await;
        assert!(task(&w, "t1").status.interrupt_pending, "its sandbox is there: the interrupt is still owed");
        w.act(|tx| tx.delete_sandbox(&n("a"), yard_types::VolumeChoice::Delete)).await.unwrap();
        let now = task(&w, "t1").status.finished_at.unwrap();
        let (due, _) = retention(&w.st, now, StdDuration::from_secs(3600));
        assert_eq!(due.len(), 1, "its sandbox deleted, nothing is owed: it goes at the next pass");
    }

    #[tokio::test]
    async fn a_record_not_deleted_keeps_its_retention() {
        let mut w = World::new();
        let (uid, _) = delivered(&mut w, "a", "t1").await;
        w.act(|tx| tx.cancel_task(&id("t1"), &uid, Some(true), task_reasons::REQUESTED)).await.unwrap();
        let finished = task(&w, "t1").status.finished_at.unwrap();
        assert!(retention(&w.st, finished, StdDuration::from_secs(3600)).0.is_empty());
        w.act(|tx| tx.task_deleted_outside(&id("t1"), &uid)).await.unwrap();
        assert!(!gone(&w, "t1"), "without a deletion time, nothing is released");
    }

    #[tokio::test]
    async fn retention_never_takes_an_unfinished_task() {
        let mut w = World::new();
        let (uid, generation) = delivered(&mut w, "a", "t1").await;
        says(&mut w, "t1", &uid, generation, State::Working).await;
        w.act(|tx| tx.create_task(&id("t2"), &spec("a"))).await.unwrap();
        let later = crate::store::plus(task(&w, "t1").status.created_at, StdDuration::from_secs(365 * 86400));
        let (due, next) = retention(&w.st, later, StdDuration::ZERO);
        assert!(due.is_empty() && next.is_none(), "a year on, with no retention: {due:?}");
    }

    #[tokio::test]
    async fn the_same_put_answers_the_task_and_another_is_refused() {
        let mut w = World::new();
        make(&mut w, "a", "t").await;
        assert!(w.act(|tx| tx.create_task(&id("t1"), &spec("a"))).await.unwrap());
        assert!(!w.act(|tx| tx.create_task(&id("t1"), &spec("a"))).await.unwrap());
        let mut other = spec("a");
        other.prompt = "Something else.".into();
        let e = w.act(|tx| tx.create_task(&id("t1"), &other)).await.unwrap_err();
        assert_eq!(e.code(), ErrorCode::SpecMismatch);
        let mut bad = spec("a");
        bad.agent = "nobody".parse().unwrap();
        assert_eq!(w.act(|tx| tx.create_task(&id("t2"), &bad)).await.unwrap_err().code(), ErrorCode::InvalidRequest);
        let mut repo = spec("a");
        repo.repo = Some("nothing-here".parse().unwrap());
        assert_eq!(w.act(|tx| tx.create_task(&id("t3"), &repo)).await.unwrap_err().code(), ErrorCode::UnknownRepo);
    }
}
