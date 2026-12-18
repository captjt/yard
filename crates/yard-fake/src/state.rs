//! What the fake holds, and every rule that moves it. Nothing here waits or does I/O: a caller
//! locks it, `tick`s it to the clock's time, and acts. Each due thing (a start's end, an idle
//! pause, a release, a ttl) happens at the time it was due, in order, however far the clock
//! jumped.

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    sync::Arc,
    time::Duration as StdDuration,
};

pub use yard_server::{ApiError, Principal};
use yard_types::{
    Annotations, BundleHead, EgressDecision, EgressList, ErrorCode, Event, FileContent, FileKey, FileStatus, LabelSelector, Labels, LogContainer, LogLines, Phase, RepoName,
    RepoReceipt, Revision, Sandbox, SandboxEvent, SandboxEventType, SandboxName, SandboxPatch, SandboxSpec, TASK_RETENTION, Task, TaskEvent, TaskId, TaskPhase, TaskSpec, Time,
    VolumeChoice, VolumeState, files_total_bytes, reasons, task_reasons, validate_files_size,
};

use crate::{
    clock::plus,
    config::{AgentMode, FakeTemplate, Start, Timing},
};

pub struct State {
    pub tenants: BTreeMap<String, Tenant>,
    /// Changes when the fake "restarts": a cursor from before answers 410.
    pub epoch: String,
}

pub struct Tenant {
    templates: Arc<BTreeMap<yard_types::TemplateName, FakeTemplate>>,
    allowed: BTreeSet<yard_types::TemplateName>,
    timing: Timing,
    agent: AgentMode,
    sandboxes: BTreeMap<SandboxName, Sbx>,
    tasks: BTreeMap<TaskId, Tsk>,
    events: VecDeque<Stored>,
    /// The `seq` the next event gets; the last one's is one less.
    next_seq: u64,
    /// The highest `seq` dropped for its age (0: none).
    pruned_through: u64,
    order: u64,
    pub dirty: bool,
    /// Canned log lines a test sets, by sandbox and container.
    logs: BTreeMap<(SandboxName, LogContainer), Vec<String>>,
    /// Canned egress decisions a test sets, by sandbox.
    egress: BTreeMap<SandboxName, Vec<EgressDecision>>,
}

struct Stored {
    seq: u64,
    at: Time,
    labels: Labels,
    event: Event,
}

struct Sbx {
    name: SandboxName,
    uid: String,
    /// As sent, but with no annotations, and with its files as they are now.
    spec: SandboxSpec,
    annotations: Annotations,
    revision: Revision,
    file_revisions: BTreeMap<FileKey, Revision>,
    phase: Phase,
    reason: Option<String>,
    message: Option<String>,
    generation: u64,
    volume: VolumeState,
    volume_before_start: VolumeState,
    created_at: Time,
    phase_at: Time,
    ready_at: Option<Time>,
    queue_order: Option<u64>,
    last_activity: Time,
    repos: BTreeMap<RepoName, Vec<BundleHead>>,
    /// A fault: the next start fails, with or without a volume.
    fail_next_start: Option<bool>,
    /// This start fails, with or without a volume.
    failing: Option<bool>,
}

struct Tsk {
    id: TaskId,
    uid: String,
    spec: TaskSpec,
    sandbox_uid: String,
    phase: TaskPhase,
    reason: Option<String>,
    message: Option<String>,
    created_at: Time,
    phase_at: Time,
    delivered_at: Option<Time>,
    finished_at: Option<Time>,
    /// Its sandbox's generation when it was delivered (or last carried across a restart).
    generation: Option<u64>,
    seen_working: bool,
    survives_restart: bool,
    bundle: Option<Vec<u8>>,
}

/// Something due at a time.
#[derive(Debug, Clone)]
enum Due {
    StartEnds(SandboxName),
    IdlePause(SandboxName),
    Release(SandboxName),
    TtlDelete(SandboxName),
    DropRecord(SandboxName),
    StartTimeout(SandboxName),
    DropTask(TaskId),
    Deliver(TaskId),
    AutoWork(TaskId),
    AutoDone(TaskId),
    Prune,
}

/// What the scripted agent does next.
#[derive(Debug, Clone, Copy, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentStep {
    Working,
    Waiting,
    /// Back at an empty prompt.
    Idle,
    /// It stopped with an error.
    Error,
}

/// The answer to a poll.
pub enum Poll {
    Events(Vec<Event>, u64),
    Expired,
}

fn new_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

/// Opaque on purpose, so no client can do arithmetic on one.
fn new_revision() -> Revision {
    Revision::new(uuid::Uuid::new_v4().simple().to_string()[..12].to_string()).expect("hex is a revision")
}

fn ms(n: u64) -> StdDuration {
    StdDuration::from_millis(n)
}

fn not_found(what: &str, name: &str) -> ApiError {
    ApiError::new(ErrorCode::NotFound, format!("no {what} {name}"))
}

impl State {
    pub fn tenant(&mut self, name: &str) -> &mut Tenant {
        self.tenants.get_mut(name).expect("a token's tenant exists")
    }

    pub fn tick(&mut self, now: Time) {
        for t in self.tenants.values_mut() {
            t.tick(now);
        }
    }

    /// Whether anything changed since it was last asked.
    pub fn take_dirty(&mut self) -> bool {
        self.tenants.values_mut().fold(false, |d, t| std::mem::take(&mut t.dirty) | d)
    }

    pub fn next_due(&self) -> Option<Time> {
        self.tenants.values().filter_map(|t| t.next_due().map(|(at, _)| at)).min()
    }

    /// As a controller restart: the events go, and every cursor answers 410. Sandboxes and tasks
    /// are in Kubernetes, so they stay.
    pub fn restart(&mut self) {
        self.epoch = new_id();
        for t in self.tenants.values_mut() {
            t.events.clear();
            t.next_seq = 1;
            t.pruned_through = 0;
            t.dirty = true;
        }
    }
}

impl Tenant {
    pub fn new(templates: Arc<BTreeMap<yard_types::TemplateName, FakeTemplate>>, allowed: BTreeSet<yard_types::TemplateName>, timing: Timing, agent: AgentMode) -> Self {
        Tenant {
            templates,
            allowed,
            timing,
            agent,
            sandboxes: BTreeMap::new(),
            tasks: BTreeMap::new(),
            events: VecDeque::new(),
            next_seq: 1,
            pruned_through: 0,
            order: 0,
            dirty: false,
            logs: BTreeMap::new(),
            egress: BTreeMap::new(),
        }
    }

    fn retention(&self) -> StdDuration {
        StdDuration::from_secs(self.timing.event_retention_secs)
    }

    fn template(&self, s: &Sbx) -> &FakeTemplate {
        &self.templates[&s.spec.template]
    }

    fn sbx(&mut self, name: &SandboxName) -> &mut Sbx {
        self.sandboxes.get_mut(name).expect("a sandbox the fake knows")
    }

    // ---- Views ----

    fn position(&self, s: &Sbx) -> Option<u32> {
        let mine = s.queue_order?;
        let ahead = self.sandboxes.values().filter(|o| o.spec.template == s.spec.template && o.queue_order.is_some_and(|q| q < mine)).count();
        Some(ahead as u32 + 1)
    }

    fn view(&self, s: &Sbx) -> Sandbox {
        let template = &self.template(s).template;
        let idle = s.spec.idle.resolve(&template.idle);
        let release_after = idle.release_after;
        let ttl = s.spec.ttl();
        Sandbox {
            name: s.name.clone(),
            uid: s.uid.clone(),
            template: s.spec.template.clone(),
            revision: s.revision.clone(),
            phase: s.phase,
            position: self.position(s),
            reason: s.reason.clone(),
            message: s.message.clone(),
            generation: s.generation,
            volume: s.volume,
            labels: s.spec.labels.clone(),
            annotations: s.annotations.clone(),
            env: s.spec.env.clone(),
            files: s.file_revisions.iter().map(|(key, revision)| FileStatus { key: key.clone(), revision: revision.clone() }).collect(),
            repos: s.repos.keys().cloned().collect(),
            idle,
            ttl,
            created_at: s.created_at,
            phase_at: s.phase_at,
            ready_at: s.ready_at,
            releases_at: (s.phase == Phase::Paused).then(|| release_after.duration().map(|d| s.phase_at.plus(d))).flatten(),
            deletes_at: matches!(s.phase, Phase::Released | Phase::Failed).then(|| ttl.duration().map(|d| s.phase_at.plus(d))).flatten(),
        }
    }

    fn task_view(&self, t: &Tsk) -> Task {
        let sandbox = self.sandboxes.get(&t.spec.sandbox).filter(|s| s.uid == t.sandbox_uid);
        Task {
            id: t.id.clone(),
            uid: t.uid.clone(),
            sandbox: t.spec.sandbox.clone(),
            sandbox_uid: t.sandbox_uid.clone(),
            agent: t.spec.agent.clone(),
            prompt: t.spec.prompt.clone(),
            repo: t.spec.repo.clone(),
            git_ref: t.spec.git_ref.clone(),
            labels: t.spec.labels.clone(),
            phase: t.phase,
            position: if t.phase == TaskPhase::Queued { sandbox.and_then(|s| self.position(s)) } else { None },
            reason: t.reason.clone(),
            message: t.message.clone(),
            sandbox_phase: sandbox.map(|s| s.phase),
            session: t.delivered_at.map(|_| format!("task-{}", t.id)),
            pane: t.delivered_at.map(|_| "agent".to_string()),
            branch: t.spec.repo.as_ref().map(|_| TaskSpec::branch(&t.id)),
            created_at: t.created_at,
            phase_at: t.phase_at,
            delivered_at: t.delivered_at,
            finished_at: t.finished_at,
        }
    }

    fn get(&self, name: &SandboxName) -> Result<&Sbx, ApiError> {
        self.sandboxes.get(name).ok_or_else(|| not_found("sandbox", name.as_str()))
    }

    fn wrong_phase(&self, name: &SandboxName, doing: &str) -> ApiError {
        let s = &self.sandboxes[name];
        ApiError::new(ErrorCode::WrongPhase, format!("can't {doing} sandbox {name}: it's {}", s.phase)).with_sandbox(self.view(s))
    }

    pub fn sandbox(&self, name: &SandboxName) -> Result<Sandbox, ApiError> {
        self.get(name).map(|s| self.view(s))
    }

    /// Its container's canned lines, the last `tail`: only while it has a pod, as deckhand's
    /// routes answer only while it's up.
    pub fn logs(&self, name: &SandboxName, container: LogContainer, tail: u32) -> Result<LogLines, ApiError> {
        let s = self.get(name)?;
        if s.phase == Phase::Deleted {
            return Err(not_found("sandbox", name.as_str()));
        }
        if !s.phase.has_pod() {
            return Err(self.wrong_phase(name, &format!("read the {} log of", container.as_str())));
        }
        let all = self.logs.get(&(name.clone(), container)).map(Vec::as_slice).unwrap_or_default();
        let lines = all[all.len().saturating_sub(tail as usize)..].to_vec();
        Ok(LogLines { sandbox: name.clone(), container, generation: s.generation, lines })
    }

    /// Its canned egress decisions, the last `tail`, in any phase its record is kept.
    pub fn egress(&self, name: &SandboxName, tail: u32) -> Result<EgressList, ApiError> {
        self.get(name)?;
        let all = self.egress.get(name).map(Vec::as_slice).unwrap_or_default();
        Ok(EgressList { sandbox: name.clone(), decisions: all[all.len().saturating_sub(tail as usize)..].to_vec() })
    }

    pub fn set_logs(&mut self, name: &SandboxName, container: LogContainer, lines: Vec<String>) {
        self.logs.insert((name.clone(), container), lines);
    }

    pub fn set_egress(&mut self, name: &SandboxName, decisions: Vec<EgressDecision>) {
        self.egress.insert(name.clone(), decisions);
    }

    pub fn list(&self, selectors: &[LabelSelector]) -> Vec<Sandbox> {
        self.sandboxes.values().filter(|s| s.phase != Phase::Deleted && LabelSelector::all_match(selectors, &s.spec.labels)).map(|s| self.view(s)).collect()
    }

    pub fn task(&self, id: &TaskId) -> Result<Task, ApiError> {
        self.tasks.get(id).map(|t| self.task_view(t)).ok_or_else(|| not_found("task", id.as_str()))
    }

    pub fn list_tasks(&self, selectors: &[LabelSelector], sandbox: Option<&SandboxName>) -> Vec<Task> {
        self.tasks.values().filter(|t| LabelSelector::all_match(selectors, &t.spec.labels) && sandbox.is_none_or(|s| &t.spec.sandbox == s)).map(|t| self.task_view(t)).collect()
    }

    pub fn templates(&self) -> Vec<yard_types::Template> {
        self.allowed.iter().filter_map(|n| self.templates.get(n)).map(|t| t.template.clone()).collect()
    }

    pub fn template_named(&self, name: &yard_types::TemplateName) -> Result<yard_types::Template, ApiError> {
        self.allowed.contains(name).then(|| self.templates.get(name)).flatten().map(|t| t.template.clone()).ok_or_else(|| not_found("template", name.as_str()))
    }

    // ---- Events ----

    pub fn last_seq(&self) -> u64 {
        self.next_seq - 1
    }

    fn push(&mut self, at: Time, labels: Labels, event: Event) {
        self.events.push_back(Stored { seq: self.next_seq, at, labels, event });
        self.next_seq += 1;
        self.dirty = true;
    }

    fn emit(&mut self, name: &SandboxName, at: Time, kind: SandboxEventType) {
        let s = &self.sandboxes[name];
        let event = SandboxEvent {
            seq: self.next_seq,
            at,
            kind,
            sandbox: s.name.clone(),
            uid: s.uid.clone(),
            phase: s.phase,
            generation: s.generation,
            volume: s.volume,
            revision: s.revision.clone(),
            position: self.position(s),
            reason: s.reason.clone(),
        };
        let labels = s.spec.labels.clone();
        self.push(at, labels, Event::Sandbox(event));
    }

    fn emit_task(&mut self, id: &TaskId, at: Time) {
        let t = &self.tasks[id];
        let view = self.task_view(t);
        let event = TaskEvent {
            seq: self.next_seq,
            at,
            kind: t.phase,
            task: t.id.clone(),
            uid: t.uid.clone(),
            sandbox: t.spec.sandbox.clone(),
            position: view.position,
            reason: t.reason.clone(),
        };
        let labels = t.spec.labels.clone();
        self.push(at, labels, Event::Task(event));
    }

    /// The events after `after` that match, and how far it looked.
    pub fn poll(&self, after: u64, selectors: &[LabelSelector]) -> Poll {
        if after < self.pruned_through {
            return Poll::Expired;
        }
        let events = self.events.iter().filter(|e| e.seq > after && LabelSelector::all_match(selectors, &e.labels)).map(|e| e.event.clone()).collect();
        Poll::Events(events, self.last_seq().max(after))
    }

    // ---- Moves between phases ----

    fn next_order(&mut self) -> u64 {
        self.order += 1;
        self.order
    }

    fn placed(&self, template: &yard_types::TemplateName) -> usize {
        self.sandboxes.values().filter(|s| &s.spec.template == template && s.phase.counts_against_max()).count()
    }

    fn queue_head(&self, template: &yard_types::TemplateName) -> Option<SandboxName> {
        self.sandboxes.values().filter(|s| &s.spec.template == template && s.phase == Phase::Queued).min_by_key(|s| s.queue_order).map(|s| s.name.clone())
    }

    fn has_place(&self, template: &yard_types::TemplateName) -> bool {
        self.placed(template) < self.templates[template].template.max as usize
    }

    /// Starts it if its template has a place and no one is queued ahead of it; else queues it.
    fn admit_or_queue(&mut self, name: &SandboxName, at: Time, start_kind: SandboxEventType, queue_kind: SandboxEventType, reason: &str) {
        let template = self.sandboxes[name].spec.template.clone();
        let queued_ahead = self.sandboxes.values().any(|s| s.spec.template == template && s.phase == Phase::Queued && &s.name != name);
        if self.has_place(&template) && !queued_ahead {
            self.start(name, at, start_kind, reason);
        } else {
            self.enqueue(name, at, queue_kind, reason);
        }
    }

    /// Starts the queue's head while the template has places.
    fn admit(&mut self, template: &yard_types::TemplateName, at: Time) {
        while self.has_place(template) {
            let Some(head) = self.queue_head(template) else { break };
            self.start(&head, at, SandboxEventType::Starting, reasons::ADMITTED);
        }
    }

    fn start(&mut self, name: &SandboxName, at: Time, kind: SandboxEventType, reason: &str) {
        let s = self.sbx(name);
        s.phase = Phase::Starting;
        s.generation += 1;
        s.volume_before_start = s.volume;
        s.volume = VolumeState::Kept;
        s.queue_order = None;
        s.phase_at = at;
        s.reason = Some(reason.into());
        s.message = None;
        s.failing = s.fail_next_start.take();
        self.emit(name, at, kind);
        self.tasks_follow(name, at);
    }

    fn enqueue(&mut self, name: &SandboxName, at: Time, kind: SandboxEventType, reason: &str) {
        let order = self.next_order();
        let s = self.sbx(name);
        s.phase = Phase::Queued;
        s.queue_order = Some(order);
        s.phase_at = at;
        s.reason = Some(reason.into());
        s.message = None;
        self.emit(name, at, kind);
        self.tasks_follow(name, at);
    }

    fn become_ready(&mut self, name: &SandboxName, at: Time) {
        let s = self.sbx(name);
        s.phase = Phase::Ready;
        s.phase_at = at;
        s.ready_at = Some(at);
        s.last_activity = at;
        s.reason = None;
        let generation = s.generation;
        self.emit(name, at, SandboxEventType::Ready);
        // A waiting agent from an earlier pod: carried across only if the script says so.
        for id in self.task_ids(name) {
            let t = &self.tasks[&id];
            if t.phase == TaskPhase::Waiting && t.generation != Some(generation) {
                if t.survives_restart {
                    let t = self.tasks.get_mut(&id).unwrap();
                    t.generation = Some(generation);
                    t.seen_working = false;
                } else {
                    self.finish_task(&id, at, TaskPhase::Failed, task_reasons::INTERRUPTED);
                }
            }
        }
    }

    fn fail_start(&mut self, name: &SandboxName, at: Time, volume: bool, reason: &str, message: &str) {
        let s = self.sbx(name);
        s.phase = Phase::Failed;
        s.phase_at = at;
        s.volume = if volume || s.volume_before_start == VolumeState::Kept { VolumeState::Kept } else { VolumeState::None };
        s.reason = Some(reason.into());
        s.message = Some(message.into());
        s.failing = None;
        let template = s.spec.template.clone();
        self.emit(name, at, SandboxEventType::Failed);
        for id in self.unfinished_tasks(name) {
            self.finish_task(&id, at, TaskPhase::Failed, task_reasons::SANDBOX_FAILED);
        }
        self.admit(&template, at);
    }

    /// The pod goes: paused or released. A task its agent was on is cut off.
    fn stop_pod(&mut self, name: &SandboxName, at: Time, to: Phase, reason: &str) {
        let had_pod = self.sandboxes[name].phase.has_pod();
        if had_pod {
            self.interrupt_tasks(name, at);
        }
        let s = self.sbx(name);
        s.phase = to;
        s.phase_at = at;
        s.queue_order = None;
        s.reason = Some(reason.into());
        s.message = None;
        let template = s.spec.template.clone();
        self.emit(name, at, if to == Phase::Paused { SandboxEventType::Paused } else { SandboxEventType::Released });
        if to == Phase::Released {
            self.admit(&template, at);
        }
    }

    fn delete(&mut self, name: &SandboxName, at: Time, reason: &str) {
        let s = self.sbx(name);
        s.volume = match s.volume {
            VolumeState::Kept => VolumeState::Deleted,
            v => v,
        };
        s.phase = Phase::Deleted;
        s.phase_at = at;
        s.queue_order = None;
        s.reason = Some(reason.into());
        s.message = None;
        let template = s.spec.template.clone();
        self.emit(name, at, SandboxEventType::Deleted);
        for id in self.unfinished_tasks(name) {
            self.finish_task(&id, at, TaskPhase::Failed, task_reasons::SANDBOX_DELETED);
        }
        self.admit(&template, at);
    }

    /// Its pod died: `starting` again on a new pod, its generation raised.
    pub fn kill_pod(&mut self, name: &SandboxName, at: Time) -> Result<(), ApiError> {
        let phase = self.get(name)?.phase;
        if !phase.has_pod() {
            return Err(self.wrong_phase(name, "kill the pod of"));
        }
        self.interrupt_tasks(name, at);
        self.start(name, at, SandboxEventType::Starting, reasons::RESTARTED);
        Ok(())
    }

    pub fn delete_outside(&mut self, name: &SandboxName, at: Time) -> Result<(), ApiError> {
        if self.get(name)?.phase == Phase::Deleted {
            return Ok(());
        }
        self.delete(name, at, reasons::EXTERNAL);
        Ok(())
    }

    pub fn fail_next_start(&mut self, name: &SandboxName, volume: bool) -> Result<(), ApiError> {
        self.get(name)?;
        self.sbx(name).fail_next_start = Some(volume);
        Ok(())
    }

    pub fn touch(&mut self, name: &SandboxName, at: Time) -> Result<(), ApiError> {
        self.get(name)?;
        self.sbx(name).last_activity = at;
        self.dirty = true;
        Ok(())
    }

    // ---- Tasks, as their sandbox moves ----

    fn task_ids(&self, name: &SandboxName) -> Vec<TaskId> {
        let uid = &self.sandboxes[name].uid;
        self.tasks.values().filter(|t| &t.spec.sandbox == name && &t.sandbox_uid == uid).map(|t| t.id.clone()).collect()
    }

    fn unfinished_tasks(&self, name: &SandboxName) -> Vec<TaskId> {
        self.task_ids(name).into_iter().filter(|id| !self.tasks[id].phase.is_finished()).collect()
    }

    /// Undelivered tasks show whether their sandbox is queued or on its way.
    fn tasks_follow(&mut self, name: &SandboxName, at: Time) {
        let phase = if self.sandboxes[name].phase == Phase::Queued { TaskPhase::Queued } else { TaskPhase::Starting };
        for id in self.task_ids(name) {
            let t = self.tasks.get_mut(&id).unwrap();
            if matches!(t.phase, TaskPhase::Queued | TaskPhase::Starting) && t.phase != phase {
                t.phase = phase;
                t.phase_at = at;
                self.emit_task(&id, at);
            }
        }
    }

    fn interrupt_tasks(&mut self, name: &SandboxName, at: Time) {
        for id in self.task_ids(name) {
            if matches!(self.tasks[&id].phase, TaskPhase::Delivered | TaskPhase::Working) {
                self.finish_task(&id, at, TaskPhase::Failed, task_reasons::INTERRUPTED);
            }
        }
    }

    fn finish_task(&mut self, id: &TaskId, at: Time, phase: TaskPhase, reason: &str) {
        let t = self.tasks.get_mut(id).unwrap();
        t.phase = phase;
        t.phase_at = at;
        t.finished_at = Some(at);
        t.reason = Some(reason.into());
        self.emit_task(id, at);
    }

    fn set_task_phase(&mut self, id: &TaskId, at: Time, phase: TaskPhase) {
        let t = self.tasks.get_mut(id).unwrap();
        t.phase = phase;
        t.phase_at = at;
        if phase == TaskPhase::Working {
            t.seen_working = true;
        }
        if phase.is_finished() {
            t.finished_at = Some(at);
        }
        let sandbox = t.spec.sandbox.clone();
        if let Some(s) = self.sandboxes.get_mut(&sandbox) {
            s.last_activity = at;
        }
        self.emit_task(id, at);
    }

    fn deliver(&mut self, id: &TaskId, at: Time) {
        let t = &self.tasks[id];
        let s = &self.sandboxes[&t.spec.sandbox];
        if let (Some(repo), Some(r)) = (&t.spec.repo, &t.spec.git_ref) {
            let wanted = format!("refs/heads/{r}");
            if !s.repos.get(repo).is_some_and(|heads| heads.iter().any(|h| h.name == wanted)) {
                self.tasks.get_mut(id).unwrap().message = Some(format!("{r} isn't a branch of {repo}"));
                return self.finish_task(id, at, TaskPhase::Failed, task_reasons::UNKNOWN_REF);
            }
        }
        let generation = s.generation;
        let t = self.tasks.get_mut(id).unwrap();
        t.delivered_at = Some(at);
        t.generation = Some(generation);
        self.set_task_phase(id, at, TaskPhase::Delivered);
    }

    // ---- The clock ----

    fn next_due(&self) -> Option<(Time, Due)> {
        let mut best: Option<(Time, Due)> = None;
        let mut consider = |at: Option<Time>, due: Due| {
            if let Some(at) = at
                && best.as_ref().is_none_or(|(b, _)| at < *b)
            {
                best = Some((at, due));
            }
        };
        for s in self.sandboxes.values() {
            let template = self.template(s);
            let idle = s.spec.idle.resolve(&template.template.idle);
            match s.phase {
                Phase::Starting => {
                    let ends = match (s.failing, template.start) {
                        (Some(_), Start::Ready { after_ms } | Start::Fail { after_ms, .. }) => Some(after_ms),
                        (Some(_), Start::Never) => Some(300),
                        (None, Start::Ready { after_ms } | Start::Fail { after_ms, .. }) => Some(after_ms),
                        (None, Start::Never) => None,
                    };
                    // A start that would end after its template's start_timeout fails at the timeout.
                    let timeout = s.phase_at.plus(template.template.start_timeout);
                    match ends.map(|n| plus(s.phase_at, ms(n))) {
                        Some(at) if at <= timeout => consider(Some(at), Due::StartEnds(s.name.clone())),
                        _ => consider(Some(timeout), Due::StartTimeout(s.name.clone())),
                    }
                }
                Phase::Ready => {
                    let tasks: Vec<&Tsk> = self.tasks.values().filter(|t| t.spec.sandbox == s.name && t.sandbox_uid == s.uid).collect();
                    let held = tasks.iter().any(|t| matches!(t.phase, TaskPhase::Queued | TaskPhase::Starting | TaskPhase::Delivered | TaskPhase::Working));
                    let waiting = tasks.iter().any(|t| t.phase == TaskPhase::Waiting);
                    let after = if waiting { idle.waiting_after } else { idle.after };
                    if !held && let Some(d) = after.duration() {
                        consider(Some(s.last_activity.plus(d)), Due::IdlePause(s.name.clone()));
                    }
                }
                Phase::Paused => consider(idle.release_after.duration().map(|d| s.phase_at.plus(d)), Due::Release(s.name.clone())),
                Phase::Released | Phase::Failed => consider(s.spec.ttl().duration().map(|d| s.phase_at.plus(d)), Due::TtlDelete(s.name.clone())),
                Phase::Deleted => consider(Some(plus(s.phase_at, self.retention())), Due::DropRecord(s.name.clone())),
                Phase::Queued => {}
            }
        }
        for t in self.tasks.values() {
            if let Some(finished) = t.finished_at {
                let keep = std::time::Duration::from_secs(TASK_RETENTION.secs()).max(self.retention());
                consider(Some(plus(finished, keep)), Due::DropTask(t.id.clone()));
            }
            let Some(s) = self.sandboxes.get(&t.spec.sandbox).filter(|s| s.uid == t.sandbox_uid) else { continue };
            match t.phase {
                TaskPhase::Queued | TaskPhase::Starting if s.phase == Phase::Ready => {
                    let from = s.ready_at.unwrap_or(s.phase_at).max(t.created_at);
                    consider(Some(plus(from, ms(self.timing.delivery_ms))), Due::Deliver(t.id.clone()));
                }
                TaskPhase::Delivered if matches!(self.agent, AgentMode::Auto { .. }) => consider(Some(t.phase_at), Due::AutoWork(t.id.clone())),
                TaskPhase::Working if s.phase == Phase::Ready => {
                    if let AgentMode::Auto { work_ms } = self.agent {
                        consider(Some(plus(t.phase_at, ms(work_ms))), Due::AutoDone(t.id.clone()));
                    }
                }
                _ => {}
            }
        }
        if let Some(e) = self.events.front() {
            consider(Some(plus(e.at, self.retention())), Due::Prune);
        }
        best
    }

    pub fn tick(&mut self, now: Time) {
        while let Some((at, due)) = self.next_due().filter(|(at, _)| *at <= now) {
            self.apply(at, due);
        }
    }

    fn apply(&mut self, at: Time, due: Due) {
        match due {
            Due::StartEnds(name) => {
                let s = &self.sandboxes[&name];
                match (s.failing, self.template(s).start) {
                    (Some(volume), _) | (None, Start::Fail { volume, .. }) => self.fail_start(&name, at, volume, reasons::START_FAILED, "its pod couldn't start"),
                    _ => self.become_ready(&name, at),
                }
            }
            Due::IdlePause(name) => self.stop_pod(&name, at, Phase::Paused, reasons::IDLE),
            Due::Release(name) => self.stop_pod(&name, at, Phase::Released, reasons::RELEASE_AFTER),
            Due::TtlDelete(name) => self.delete(&name, at, reasons::TTL),
            Due::DropRecord(name) => {
                self.sandboxes.remove(&name);
                self.dirty = true;
            }
            Due::StartTimeout(name) => {
                let message = format!("it wasn't ready within its template's start_timeout of {}", self.template(&self.sandboxes[&name]).template.start_timeout);
                self.fail_start(&name, at, true, reasons::START_TIMEOUT, &message);
            }
            Due::DropTask(id) => {
                self.tasks.remove(&id);
                self.dirty = true;
            }
            Due::Deliver(id) => self.deliver(&id, at),
            Due::AutoWork(id) => self.set_task_phase(&id, at, TaskPhase::Working),
            Due::AutoDone(id) => self.set_task_phase(&id, at, TaskPhase::Done),
            Due::Prune => {
                if let Some(e) = self.events.pop_front() {
                    self.pruned_through = e.seq;
                    self.dirty = true;
                }
            }
        }
    }

    // ---- The API's actions ----

    /// The checks a spec passes before anything is made: its own rules, then its template's.
    fn check_spec(&self, spec: &SandboxSpec) -> Result<&FakeTemplate, ApiError> {
        spec.validate()?;
        let template = self.templates.get(&spec.template).ok_or_else(|| ApiError::new(ErrorCode::UnknownTemplate, format!("no template {}", spec.template)))?;
        if !self.allowed.contains(&spec.template) {
            return Err(ApiError::new(ErrorCode::TemplateNotAllowed, format!("this tenant isn't allowed template {}", spec.template)));
        }
        spec.validate_for(&template.template)?;
        Ok(template)
    }

    /// `PUT /v1/sandboxes/{name}`: whether it made one, and the sandbox.
    pub fn put_sandbox(&mut self, name: &SandboxName, spec: SandboxSpec, now: Time) -> Result<(bool, Sandbox), ApiError> {
        self.check_spec(&spec)?;
        if let Some(s) = self.sandboxes.get(name).filter(|s| s.phase != Phase::Deleted) {
            return if s.spec.same_spec(&spec) {
                Ok((false, self.view(s)))
            } else {
                Err(ApiError::new(ErrorCode::SpecMismatch, format!("sandbox {name} is there with a different spec")).with_sandbox(self.view(s)))
            };
        }
        let mut stored = spec;
        let annotations = std::mem::take(&mut stored.annotations);
        let file_revisions = stored.files.keys().map(|k| (k.clone(), new_revision())).collect();
        self.sandboxes.insert(
            name.clone(),
            Sbx {
                name: name.clone(),
                uid: new_id(),
                spec: stored,
                annotations,
                revision: new_revision(),
                file_revisions,
                phase: Phase::Queued,
                reason: None,
                message: None,
                generation: 0,
                volume: VolumeState::None,
                volume_before_start: VolumeState::None,
                created_at: now,
                phase_at: now,
                ready_at: None,
                queue_order: None,
                last_activity: now,
                repos: BTreeMap::new(),
                fail_next_start: None,
                failing: None,
            },
        );
        self.admit_or_queue(name, now, SandboxEventType::Starting, SandboxEventType::Queued, reasons::CREATED);
        Ok((true, self.view(&self.sandboxes[name])))
    }

    pub fn pause(&mut self, name: &SandboxName, now: Time) -> Result<Sandbox, ApiError> {
        match self.get(name)?.phase {
            Phase::Queued | Phase::Deleted => return Err(self.wrong_phase(name, "pause")),
            Phase::Starting | Phase::Ready => self.stop_pod(name, now, Phase::Paused, reasons::REQUESTED),
            Phase::Paused | Phase::Released | Phase::Failed => {}
        }
        self.sandbox(name)
    }

    pub fn resume(&mut self, name: &SandboxName, now: Time) -> Result<Sandbox, ApiError> {
        match self.get(name)?.phase {
            Phase::Deleted => return Err(self.wrong_phase(name, "resume")),
            Phase::Queued | Phase::Starting | Phase::Ready => {}
            Phase::Paused => self.start(name, now, SandboxEventType::Resumed, reasons::RESUMED),
            Phase::Released | Phase::Failed => self.admit_or_queue(name, now, SandboxEventType::Resumed, SandboxEventType::Resumed, reasons::RESUMED),
        }
        self.sandbox(name)
    }

    pub fn delete_sandbox(&mut self, name: &SandboxName, volume: VolumeChoice, now: Time) -> Result<Sandbox, ApiError> {
        let s = self.get(name)?;
        match (volume, s.phase) {
            (_, Phase::Deleted) | (VolumeChoice::Keep, Phase::Released) => {}
            // Queued after a resume from released (or failed), it still has its volume: kept.
            (VolumeChoice::Keep, Phase::Queued) if s.volume == VolumeState::Kept => self.stop_pod(name, now, Phase::Released, reasons::REQUESTED),
            (VolumeChoice::Keep, Phase::Queued) => self.delete(name, now, reasons::REQUESTED),
            (VolumeChoice::Keep, Phase::Starting | Phase::Ready | Phase::Paused) => self.stop_pod(name, now, Phase::Released, reasons::REQUESTED),
            (VolumeChoice::Keep, Phase::Failed) if s.volume == VolumeState::Kept => self.stop_pod(name, now, Phase::Released, reasons::REQUESTED),
            (VolumeChoice::Keep, Phase::Failed) | (VolumeChoice::Delete, _) => self.delete(name, now, reasons::REQUESTED),
        }
        self.sandbox(name)
    }

    pub fn patch(&mut self, name: &SandboxName, if_match: Option<Revision>, patch: SandboxPatch, now: Time) -> Result<Sandbox, ApiError> {
        let s = self.get(name)?;
        if s.phase == Phase::Deleted {
            return Err(self.wrong_phase(name, "change"));
        }
        let Some(if_match) = if_match else {
            return Err(ApiError::new(ErrorCode::RevisionRequired, "a PATCH needs If-Match with the revision it's based on"));
        };
        if if_match != s.revision {
            return Err(ApiError::new(ErrorCode::RevisionMismatch, format!("sandbox {name} has moved on from revision {if_match}")).with_sandbox(self.view(s)));
        }
        let next = patch.apply(&s.annotations)?;
        if next != s.annotations {
            let s = self.sbx(name);
            s.annotations = next;
            s.revision = new_revision();
            self.emit(name, now, SandboxEventType::Updated);
        }
        Ok(self.view(&self.sandboxes[name]))
    }

    pub fn put_file(&mut self, name: &SandboxName, key: &FileKey, if_match: Option<Revision>, bytes: Vec<u8>, now: Time) -> Result<Sandbox, ApiError> {
        let s = self.get(name)?;
        if s.phase == Phase::Deleted {
            return Err(self.wrong_phase(name, "change"));
        }
        if self.template(s).template.slot(key).is_none() {
            return Err(ApiError::new(ErrorCode::InvalidRequest, format!("{key} isn't one of template {}'s file slots", s.spec.template)));
        }
        if let Some(want) = if_match
            && s.file_revisions.get(key) != Some(&want)
        {
            return Err(ApiError::new(ErrorCode::RevisionMismatch, format!("file {key} has moved on from revision {want}")).with_sandbox(self.view(s)));
        }
        let others = files_total_bytes(s.spec.files.iter().filter(|(k, _)| *k != key).map(|(_, v)| v));
        validate_files_size(others + bytes.len())?;
        if s.spec.files.get(key).map(|f| &f.0) != Some(&bytes) {
            let s = self.sbx(name);
            s.spec.files.insert(key.clone(), FileContent(bytes));
            s.file_revisions.insert(key.clone(), new_revision());
            s.revision = new_revision();
            self.emit(name, now, SandboxEventType::Updated);
        }
        self.sandbox(name)
    }

    /// For the gateway's Rex route, and the repos and bundle routes: wakes it if it's paused.
    /// `Ok(true)` once it's ready; `Ok(false)` while it's starting.
    pub fn wake(&mut self, name: &SandboxName, now: Time, deleted: ErrorCode, doing: &str) -> Result<bool, ApiError> {
        match self.get(name)?.phase {
            Phase::Ready => Ok(true),
            Phase::Starting => Ok(false),
            Phase::Paused => {
                self.start(name, now, SandboxEventType::Resumed, reasons::RESUMED);
                Ok(false)
            }
            Phase::Deleted if deleted == ErrorCode::NotFound => Err(not_found("sandbox", name.as_str())),
            _ => Err(self.wrong_phase(name, doing)),
        }
    }

    /// While a request is held: `Some` once there's an answer.
    pub fn held(&self, name: &SandboxName, uid: &str, deleted: ErrorCode, doing: &str) -> Option<Result<(), ApiError>> {
        match self.sandboxes.get(name).filter(|s| s.uid == uid).map(|s| s.phase) {
            Some(Phase::Ready) => Some(Ok(())),
            Some(Phase::Starting) => None,
            Some(Phase::Deleted) | None if deleted == ErrorCode::NotFound => Some(Err(not_found("sandbox", name.as_str()))),
            None => Some(Err(ApiError::new(ErrorCode::WrongPhase, format!("sandbox {name} was deleted")))),
            Some(_) => Some(Err(self.wrong_phase(name, doing))),
        }
    }

    pub fn uid(&self, name: &SandboxName) -> Option<String> {
        self.sandboxes.get(name).map(|s| s.uid.clone())
    }

    pub fn put_repo(&mut self, name: &SandboxName, repo: &RepoName, heads: Vec<BundleHead>, size: u64) -> Result<RepoReceipt, ApiError> {
        if self.get(name)?.phase != Phase::Ready {
            return Err(self.wrong_phase(name, "put a repository in"));
        }
        let s = self.sbx(name);
        let created = !s.repos.contains_key(repo);
        let entry = s.repos.entry(repo.clone()).or_default();
        for h in &heads {
            entry.retain(|e| e.name != h.name);
            entry.push(h.clone());
        }
        self.dirty = true;
        Ok(RepoReceipt { sandbox: name.clone(), repo: repo.clone(), created, bundle_bytes: size, heads })
    }

    pub fn put_task(&mut self, id: &TaskId, spec: TaskSpec, now: Time) -> Result<(bool, Task), ApiError> {
        spec.validate()?;
        if let Some(t) = self.tasks.get(id) {
            return if t.spec.same_spec(&spec) {
                Ok((false, self.task_view(t)))
            } else {
                Err(ApiError::new(ErrorCode::SpecMismatch, format!("task {id} is there with a different spec")).with_task(self.task_view(t)))
            };
        }
        let name = &spec.sandbox;
        let exists = self.sandboxes.get(name).filter(|s| s.phase != Phase::Deleted);
        match exists {
            None => {
                let Some(create) = &spec.create else {
                    return Err(ApiError::new(ErrorCode::NotFound, format!("no sandbox {name}, and no create to make it with")));
                };
                let template = self.check_spec(create)?;
                if !template.template.tasks {
                    return Err(ApiError::new(ErrorCode::TasksDisabled, format!("template {} takes no tasks", template.template.name)));
                }
                spec.validate_for(&template.template)?;
                if let Some(repo) = &spec.repo {
                    return Err(ApiError::new(ErrorCode::UnknownRepo, format!("a new sandbox has no repository {repo}: put it in first")));
                }
                self.put_sandbox(name, create.clone(), now)?;
            }
            Some(s) => {
                let template = &self.template(s).template;
                if !template.tasks {
                    return Err(ApiError::new(ErrorCode::TasksDisabled, format!("sandbox {name}'s template {} takes no tasks", template.name)).with_sandbox(self.view(s)));
                }
                spec.validate_for(template)?;
                if let Some(repo) = &spec.repo
                    && !s.repos.contains_key(repo)
                {
                    return Err(ApiError::new(ErrorCode::UnknownRepo, format!("sandbox {name} has no repository {repo}")).with_sandbox(self.view(s)));
                }
                match s.phase {
                    Phase::Paused => self.start(name, now, SandboxEventType::Resumed, reasons::RESUMED),
                    Phase::Released | Phase::Failed => self.admit_or_queue(name, now, SandboxEventType::Resumed, SandboxEventType::Resumed, reasons::RESUMED),
                    _ => {}
                }
            }
        }
        let s = &self.sandboxes[name];
        let phase = if s.phase == Phase::Queued { TaskPhase::Queued } else { TaskPhase::Starting };
        let mut stored = spec;
        stored.create = None;
        let task = Tsk {
            id: id.clone(),
            uid: new_id(),
            sandbox_uid: s.uid.clone(),
            spec: stored,
            phase,
            reason: None,
            message: None,
            created_at: now,
            phase_at: now,
            delivered_at: None,
            finished_at: None,
            generation: None,
            seen_working: false,
            survives_restart: false,
            bundle: None,
        };
        self.tasks.insert(id.clone(), task);
        // Work given to it: activity.
        let name = self.tasks[id].spec.sandbox.clone();
        self.sbx(&name).last_activity = now;
        self.emit_task(id, now);
        Ok((true, self.task(id)?))
    }

    pub fn cancel_task(&mut self, id: &TaskId, now: Time) -> Result<Task, ApiError> {
        let t = self.tasks.get(id).ok_or_else(|| not_found("task", id.as_str()))?;
        if !t.phase.is_finished() {
            let sandbox = t.spec.sandbox.clone();
            self.finish_task(id, now, TaskPhase::Canceled, task_reasons::REQUESTED);
            if let Some(s) = self.sandboxes.get_mut(&sandbox) {
                s.last_activity = now;
            }
        }
        self.task(id)
    }

    /// The bundle route's checks on the task: its sandbox's name and uid, to wake and hold for.
    pub fn bundle_target(&self, id: &TaskId) -> Result<(SandboxName, String), ApiError> {
        let t = self.tasks.get(id).ok_or_else(|| not_found("task", id.as_str()))?;
        if t.spec.repo.is_none() {
            return Err(ApiError::new(ErrorCode::NoBranch, format!("task {id} has no repository, so no branch")).with_task(self.task_view(t)));
        }
        if t.delivered_at.is_none() {
            return Err(ApiError::new(ErrorCode::WrongPhase, format!("task {id} hasn't been delivered")).with_task(self.task_view(t)));
        }
        if self.sandboxes.get(&t.spec.sandbox).is_none_or(|s| s.uid != t.sandbox_uid || s.phase == Phase::Deleted) {
            let e = ApiError::new(ErrorCode::WrongPhase, format!("task {id}'s sandbox was deleted"));
            return Err(match self.sandboxes.get(&t.spec.sandbox).filter(|s| s.uid == t.sandbox_uid) {
                Some(s) => e.with_sandbox(self.view(s)),
                None => e.with_task(self.task_view(t)),
            });
        }
        Ok((t.spec.sandbox.clone(), t.sandbox_uid.clone()))
    }

    pub fn bundle(&self, id: &TaskId) -> Option<Vec<u8>> {
        self.tasks.get(id).and_then(|t| t.bundle.clone())
    }

    // ---- The scripted agent ----

    /// The task's agent takes `step`. With `error`, `message` is what it said, as deckhand passes it
    /// on from inside the sandbox (default: "the agent stopped with an error").
    pub fn agent_step(&mut self, id: &TaskId, step: AgentStep, message: Option<String>, now: Time) -> Result<Task, ApiError> {
        let t = self.tasks.get(id).ok_or_else(|| not_found("task", id.as_str()))?;
        let up = self.sandboxes.get(&t.spec.sandbox).is_some_and(|s| s.uid == t.sandbox_uid && s.phase == Phase::Ready && Some(s.generation) == t.generation);
        let refuse = |why: &str| Err(ApiError::new(ErrorCode::WrongPhase, format!("the agent can't do that: {why}")));
        if !matches!(t.phase, TaskPhase::Delivered | TaskPhase::Working | TaskPhase::Waiting) {
            return refuse(&format!("task {id} is {}", t.phase));
        }
        if !up {
            return refuse("its sandbox's pod isn't up");
        }
        match step {
            AgentStep::Working => self.set_task_phase(id, now, TaskPhase::Working),
            AgentStep::Waiting => self.set_task_phase(id, now, TaskPhase::Waiting),
            AgentStep::Idle if t.seen_working => self.set_task_phase(id, now, TaskPhase::Done),
            AgentStep::Idle => return refuse("done needs the agent seen working first, in this pod"),
            AgentStep::Error => {
                self.tasks.get_mut(id).unwrap().message = Some(message.unwrap_or_else(|| "the agent stopped with an error".into()));
                self.finish_task(id, now, TaskPhase::Failed, task_reasons::AGENT_FAILED);
            }
        }
        self.task(id)
    }

    pub fn agent_survives_restart(&mut self, id: &TaskId, survives: bool) -> Result<(), ApiError> {
        let t = self.tasks.get_mut(id).ok_or_else(|| not_found("task", id.as_str()))?;
        t.survives_restart = survives;
        Ok(())
    }

    pub fn agent_commits(&mut self, id: &TaskId, bundle: Vec<u8>) -> Result<(), ApiError> {
        let t = self.tasks.get_mut(id).ok_or_else(|| not_found("task", id.as_str()))?;
        t.bundle = Some(bundle);
        Ok(())
    }
}
