//! A tenant's records and events, and every rule that moves a sandbox between phases: the
//! controller's memory, behind the tenant's one lock. A task's own moves are in
//! [`crate::tasks`]; a sandbox's moves carry its tasks with them here.
//!
//! A decision is made on a [`Tx`]: a working copy of the records it touches, and the steps that
//! got there, each a record as it should be written and the event it sends. [`commit`] writes
//! each step's `YardSandbox` or `YardTask` (the whole object, compared on `resourceVersion`), then
//! puts it in memory, then sends its event: so an event is never ahead of what Kubernetes holds, and a list
//! and its cursor, read under the same lock, are from one moment. A step that can't be written
//! stops the rest; whatever was left undone is done again from what the records say (the queue
//! is admitted on every tick).
//!
//! Nothing slow happens under the lock: no pods, Secrets or volumes, no calls to a sandbox. Those
//! follow from the records, in [`crate::reconcile`].
//!
//! The rules are the fake's (`yard-fake`'s `state.rs`), which the conformance suite checks; where
//! Kubernetes makes a difference (a pod is ready when Kubernetes says so; a failed start keeps its
//! volume only if it was ever bound), it says so.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, VecDeque},
    future::Future,
    time::Duration as StdDuration,
};

use serde::{Serialize, de::DeserializeOwned};
use yard_server::ApiError;
use yard_types::{
    ErrorCode, Event, FileKey, FileStatus, LabelSelector, Labels, Phase, Revision, Sandbox, SandboxEvent, SandboxEventType, SandboxName, SandboxPatch, SandboxSpec, TaskEvent,
    TaskId, TemplateIdle, TemplateName, Time, VolumeChoice, VolumeState, reasons,
};

use crate::crd::{YardSandbox, YardSandboxSpec, YardSandboxStatus, YardTask, YardTemplateSpec};

/// A record only the controller writes: a `YardSandbox` or a `YardTask`.
pub trait Record:
    kube::Resource<DynamicType = (), Scope = k8s_openapi::NamespaceResourceScope> + Clone + std::fmt::Debug + Serialize + DeserializeOwned + Send + Sync + 'static
{
    /// Whether two copies hold the same spec and status, whatever their metadata.
    fn same_content(&self, other: &Self) -> bool;
    /// A new object holding this one's spec and status.
    fn fresh(&self, name: &str, namespace: &str) -> Self;
    /// Yard's own uid for it: a record taking over a deleted one has a new one.
    fn uid(&self) -> &str;
}

impl Record for YardSandbox {
    fn same_content(&self, other: &Self) -> bool {
        self.spec == other.spec && self.status == other.status
    }
    fn fresh(&self, name: &str, namespace: &str) -> Self {
        YardSandbox::new(name, namespace, self.spec.clone(), self.status.clone())
    }
    fn uid(&self) -> &str {
        &self.status.uid
    }
}

impl Record for YardTask {
    fn same_content(&self, other: &Self) -> bool {
        self.spec == other.spec && self.status == other.status
    }
    fn fresh(&self, name: &str, namespace: &str) -> Self {
        YardTask::new(name, namespace, self.spec.clone(), self.status.clone())
    }
    fn uid(&self) -> &str {
        &self.status.uid
    }
}

pub fn new_uid() -> String {
    uuid::Uuid::new_v4().to_string()
}

/// Opaque on purpose, so no client can do arithmetic on one.
pub fn new_revision() -> Revision {
    Revision::new(uuid::Uuid::new_v4().simple().to_string()[..12].to_string()).expect("hex is a revision")
}

pub fn now() -> Time {
    Time(jiff::Timestamp::now())
}

pub fn plus(t: Time, d: StdDuration) -> Time {
    Time(t.0 + jiff::SignedDuration::try_from(d).unwrap_or(jiff::SignedDuration::MAX))
}

fn not_found(name: &SandboxName) -> ApiError {
    ApiError::new(ErrorCode::NotFound, format!("no sandbox {name}"))
}

/// What a tenant's decisions read besides its records: the cluster's templates, the ones it's
/// allowed, and how long events are kept.
pub struct Rules<'a> {
    pub templates: &'a BTreeMap<TemplateName, YardTemplateSpec>,
    pub allowed: &'a BTreeSet<TemplateName>,
    pub retention: StdDuration,
}

impl Rules<'_> {
    /// A template a sandbox can start from now: there, and allowed.
    fn usable(&self, name: &TemplateName) -> Result<&YardTemplateSpec, String> {
        match self.templates.get(name) {
            None => Err(format!("template {name} isn't on this cluster any more")),
            Some(_) if !self.allowed.contains(name) => Err(format!("this tenant isn't allowed template {name} any more")),
            Some(t) => match t.problem() {
                Some(p) => Err(format!("template {name} can't be built: {p}")),
                None => Ok(t),
            },
        }
    }

    pub fn idle(&self, name: &TemplateName) -> TemplateIdle {
        self.templates.get(name).map(|t| t.idle()).unwrap_or_else(YardTemplateSpec::default_idle)
    }

    fn max(&self, name: &TemplateName) -> usize {
        self.templates.get(name).map_or(0, |t| t.max as usize)
    }
}

impl YardTemplateSpec {
    fn default_idle() -> TemplateIdle {
        let after = yard_types::Limit::After(yard_types::Duration::from_secs(15 * 60).expect("15m"));
        TemplateIdle {
            after,
            waiting_after: after,
            release_after: yard_types::Limit::After(yard_types::Duration::from_secs(86_400).expect("1d")),
            ignore_clients: vec![],
            probes: vec![],
        }
    }
}

struct Stored {
    seq: u64,
    at: Time,
    labels: Labels,
    event: Event,
}

/// The answer to a poll.
pub enum Poll {
    Events(Vec<Event>, u64),
    Expired,
}

/// A tenant's memory.
pub struct TenantState {
    pub namespace: String,
    pub records: BTreeMap<SandboxName, YardSandbox>,
    pub tasks: BTreeMap<TaskId, YardTask>,
    /// Sandboxes where deckhand last saw an agent waiting on a person: `waiting_after` applies.
    pub agents_waiting: BTreeSet<SandboxName>,
    events: VecDeque<Stored>,
    /// The `seq` the next event gets.
    next_seq: u64,
    /// The highest `seq` dropped for its age (0: none).
    pruned_through: u64,
    /// Activity seen and not yet written (`active_at` is written at most once a minute).
    pub active: HashMap<SandboxName, Time>,
    /// Whether the last commit stopped at a write Kubernetes refused or failed, rather than at a
    /// record changed outside Yard (which memory now has, so a try at once is right).
    pub refused: bool,
}

impl TenantState {
    pub fn new(namespace: &str, records: impl IntoIterator<Item = YardSandbox>, tasks: impl IntoIterator<Item = YardTask>) -> Self {
        let records = records.into_iter().filter_map(|r| Some((r.metadata.name.as_deref()?.parse().ok()?, r))).collect();
        let tasks = tasks.into_iter().filter_map(|r| Some((r.metadata.name.as_deref()?.parse().ok()?, r))).collect();
        TenantState {
            namespace: namespace.into(),
            records,
            tasks,
            agents_waiting: BTreeSet::new(),
            events: VecDeque::new(),
            next_seq: 1,
            pruned_through: 0,
            active: HashMap::new(),
            refused: false,
        }
    }

    pub fn last_seq(&self) -> u64 {
        self.next_seq - 1
    }

    /// When the sandbox was last active, as far as anyone knows.
    pub fn active_at(&self, name: &SandboxName) -> Option<Time> {
        let r = self.records.get(name)?;
        [r.status.ready_at, r.status.active_at, self.active.get(name).copied()].into_iter().flatten().max()
    }

    pub(crate) fn position(&self, r: &YardSandbox) -> Option<u32> {
        if r.status.phase != Phase::Queued {
            return None;
        }
        let mine = queue_key(r);
        let ahead = self.records.values().filter(|o| o.spec.template == r.spec.template && o.status.phase == Phase::Queued && queue_key(o) < mine).count();
        Some(ahead as u32 + 1)
    }

    pub fn view(&self, rules: &Rules, r: &YardSandbox) -> Sandbox {
        let (spec, st) = (&r.spec, &r.status);
        let idle = spec.idle.resolve(&rules.idle(&spec.template));
        let (release_after, ttl_limit) = (idle.release_after, spec.ttl);
        let ttl = ttl_limit.unwrap_or(yard_types::Limit::After(yard_types::DEFAULT_TTL));
        Sandbox {
            name: r.metadata.name.as_deref().unwrap_or_default().parse().expect("a record's name is a sandbox name"),
            uid: st.uid.clone(),
            template: spec.template.clone(),
            revision: st.revision.clone(),
            phase: st.phase,
            position: self.position(r),
            reason: st.reason.clone(),
            message: st.message.clone(),
            generation: st.generation,
            volume: st.volume,
            labels: spec.labels.clone(),
            annotations: spec.annotations.clone(),
            env: spec.env.clone(),
            files: st.files.clone(),
            repos: st.repos.keys().cloned().collect(),
            idle,
            ttl,
            created_at: st.created_at,
            phase_at: st.phase_at,
            ready_at: st.ready_at,
            releases_at: (st.phase == Phase::Paused).then(|| release_after.duration().map(|d| st.phase_at.plus(d))).flatten(),
            deletes_at: matches!(st.phase, Phase::Released | Phase::Failed).then(|| ttl.duration().map(|d| st.phase_at.plus(d))).flatten(),
        }
    }

    pub fn sandbox(&self, rules: &Rules, name: &SandboxName) -> Result<Sandbox, ApiError> {
        self.records.get(name).map(|r| self.view(rules, r)).ok_or_else(|| not_found(name))
    }

    pub fn list(&self, rules: &Rules, selectors: &[LabelSelector]) -> Vec<Sandbox> {
        self.records.values().filter(|r| r.status.phase != Phase::Deleted && LabelSelector::all_match(selectors, &r.spec.labels)).map(|r| self.view(rules, r)).collect()
    }

    fn emit(&mut self, name: &SandboxName, at: Time, kind: SandboxEventType) {
        let r = &self.records[name];
        let event = SandboxEvent {
            seq: self.next_seq,
            at,
            kind,
            sandbox: name.clone(),
            uid: r.status.uid.clone(),
            phase: r.status.phase,
            generation: r.status.generation,
            volume: r.status.volume,
            revision: r.status.revision.clone(),
            position: self.position(r),
            reason: r.status.reason.clone(),
        };
        let labels = r.spec.labels.clone();
        self.events.push_back(Stored { seq: self.next_seq, at, labels, event: Event::Sandbox(event) });
        self.next_seq += 1;
    }

    /// A task moved to the phase its record holds.
    fn emit_task(&mut self, id: &TaskId, at: Time) {
        let r = &self.tasks[id];
        let position = (r.status.phase == yard_types::TaskPhase::Queued)
            .then(|| self.records.get(&r.spec.sandbox).filter(|s| s.status.uid == r.status.sandbox_uid).and_then(|s| self.position(s)))
            .flatten();
        let event = TaskEvent {
            seq: self.next_seq,
            at,
            kind: r.status.phase,
            task: id.clone(),
            uid: r.status.uid.clone(),
            sandbox: r.spec.sandbox.clone(),
            position,
            reason: r.status.reason.clone(),
        };
        let labels = r.spec.labels.clone();
        self.events.push_back(Stored { seq: self.next_seq, at, labels, event: Event::Task(event) });
        self.next_seq += 1;
    }

    /// A record that's gone from Kubernetes altogether (its finalizer taken off by hand): there's
    /// nothing to write, so memory says it's deleted, and sends the event, and drops it after
    /// retention like any other.
    pub fn gone_outside(&mut self, name: &SandboxName, at: Time) {
        let Some(r) = self.records.get_mut(name) else { return };
        if r.status.phase == Phase::Deleted {
            self.records.remove(name);
            return;
        }
        // A takeover then makes a new object rather than replacing one that's gone.
        r.metadata.deletion_timestamp = Some(k8s_openapi::apimachinery::pkg::apis::meta::v1::Time(at.0.to_string().parse().expect("a time is a time")));
        let s = &mut r.status;
        if s.volume == VolumeState::Kept {
            s.volume = VolumeState::Deleted;
        }
        s.phase = Phase::Deleted;
        s.phase_at = at;
        s.queued_at = None;
        s.reason = Some(reasons::EXTERNAL.into());
        s.message = None;
        s.pod_uid = None;
        self.agents_waiting.remove(name);
        self.emit(name, at, SandboxEventType::Deleted);
    }

    /// The events after `after` that match, and how far it looked.
    pub fn poll(&self, after: u64, selectors: &[LabelSelector]) -> Poll {
        if after < self.pruned_through {
            return Poll::Expired;
        }
        let events = self.events.iter().filter(|e| e.seq > after && LabelSelector::all_match(selectors, &e.labels)).map(|e| e.event.clone()).collect();
        Poll::Events(events, self.last_seq().max(after))
    }

    /// Drops events older than `retention`; when the next one is due to go.
    pub fn prune(&mut self, now: Time, retention: StdDuration) -> Option<Time> {
        while let Some(e) = self.events.front() {
            let due = plus(e.at, retention);
            if due > now {
                return Some(due);
            }
            self.pruned_through = e.seq;
            self.events.pop_front();
        }
        None
    }
}

/// A queue's order: when it joined, then its name.
fn queue_key(r: &YardSandbox) -> (Option<Time>, &str) {
    (r.status.queued_at, r.metadata.name.as_deref().unwrap_or_default())
}

/// One write, and the event it sends.
#[derive(Debug, Clone)]
pub enum Step {
    Sandbox {
        name: SandboxName,
        /// The record as it should be written; `None` drops it.
        record: Option<YardSandbox>,
        event: Option<SandboxEventType>,
    },
    Task {
        id: TaskId,
        record: Option<YardTask>,
        /// Whether it moved to a phase (the event says which).
        event: bool,
    },
}

/// A decision in progress: the records it changed, and how.
pub struct Tx<'a> {
    pub(crate) st: &'a TenantState,
    pub(crate) rules: &'a Rules<'a>,
    pub now: Time,
    work: BTreeMap<SandboxName, Option<YardSandbox>>,
    pub(crate) task_work: BTreeMap<TaskId, Option<YardTask>>,
    pub steps: Vec<Step>,
    /// Activity seen while deciding: memory only, put in [`TenantState::active`] with the commit.
    pub activity: BTreeMap<SandboxName, Time>,
}

impl<'a> Tx<'a> {
    pub fn new(st: &'a TenantState, rules: &'a Rules<'a>, now: Time) -> Self {
        Tx { st, rules, now, work: BTreeMap::new(), task_work: BTreeMap::new(), steps: vec![], activity: BTreeMap::new() }
    }

    /// When it was last active, with what this decision has seen.
    pub fn active_at(&self, name: &SandboxName) -> Option<Time> {
        self.st.active_at(name).max(self.activity.get(name).copied())
    }

    pub fn saw_activity(&mut self, name: &SandboxName, at: Time) {
        let e = self.activity.entry(name.clone()).or_insert(at);
        *e = (*e).max(at);
    }

    pub fn start_timeout(&self, name: &SandboxName) -> yard_types::Duration {
        self.get(name).and_then(|r| self.rules.templates.get(&r.spec.template)).map_or(yard_types::DEFAULT_START_TIMEOUT, |t| t.start_timeout())
    }

    /// The memory as it was when this decision began.
    pub fn state(&self) -> &TenantState {
        self.st
    }

    pub fn idle(&self, name: &SandboxName) -> Option<TemplateIdle> {
        let r = self.get(name)?;
        Some(r.spec.idle.resolve(&self.rules.idle(&r.spec.template)))
    }

    pub fn get(&self, name: &SandboxName) -> Option<&YardSandbox> {
        match self.work.get(name) {
            Some(r) => r.as_ref(),
            None => self.st.records.get(name),
        }
    }

    fn all(&self) -> impl Iterator<Item = &YardSandbox> {
        let unchanged = self.st.records.iter().filter(|(n, _)| !self.work.contains_key(*n)).map(|(_, r)| r);
        unchanged.chain(self.work.values().flatten())
    }

    pub(crate) fn rec(&mut self, name: &SandboxName) -> &mut YardSandbox {
        if !self.work.contains_key(name) {
            let r = self.st.records.get(name).cloned();
            self.work.insert(name.clone(), r);
        }
        self.work.get_mut(name).and_then(Option::as_mut).expect("a record the decision knows")
    }

    pub(crate) fn step(&mut self, name: &SandboxName, event: Option<SandboxEventType>) {
        let record = self.get(name).cloned();
        self.steps.push(Step::Sandbox { name: name.clone(), record, event });
    }

    pub fn view(&self, name: &SandboxName) -> Option<Sandbox> {
        // Positions are worked out from memory at commit; a view before then is of the copy.
        self.get(name).map(|r| self.st.view(self.rules, r))
    }

    pub(crate) fn wrong_phase(&self, name: &SandboxName, doing: &str) -> ApiError {
        let phase = self.get(name).map(|r| r.status.phase.to_string()).unwrap_or_default();
        let mut e = ApiError::new(ErrorCode::WrongPhase, format!("can't {doing} sandbox {name}: it's {phase}"));
        if let Some(v) = self.view(name) {
            e = e.with_sandbox(v);
        }
        e
    }

    pub(crate) fn existing(&self, name: &SandboxName) -> Result<&YardSandbox, ApiError> {
        self.get(name).ok_or_else(|| not_found(name))
    }

    // ---- Admission ----

    fn placed(&self, template: &TemplateName) -> usize {
        self.all().filter(|r| &r.spec.template == template && r.status.phase.counts_against_max()).count()
    }

    fn queue_head(&self, template: &TemplateName) -> Option<SandboxName> {
        self.all()
            .filter(|r| &r.spec.template == template && r.status.phase == Phase::Queued)
            .min_by(|a, b| queue_key(a).cmp(&queue_key(b)))
            .and_then(|r| r.metadata.name.as_deref()?.parse().ok())
    }

    fn has_place(&self, template: &TemplateName) -> bool {
        self.placed(template) < self.rules.max(template)
    }

    /// Starts it if its template has a place and no one is queued ahead of it; else queues it.
    pub(crate) fn admit_or_queue(&mut self, name: &SandboxName, start_kind: SandboxEventType, queue_kind: SandboxEventType, reason: &str) {
        let template = self.rec(name).spec.template.clone();
        let queued_ahead = self.all().any(|r| r.spec.template == template && r.status.phase == Phase::Queued && r.metadata.name.as_deref() != Some(name.as_str()));
        // One whose template can't start any more isn't queued for good: its start fails.
        if (self.has_place(&template) && !queued_ahead) || self.rules.usable(&template).is_err() {
            self.start(name, start_kind, reason);
        } else {
            self.enqueue(name, queue_kind, reason);
        }
    }

    /// Starts the queue's head while the template has places.
    pub fn admit(&mut self, template: &TemplateName) {
        // A queue whose template has gone, or can't be used any more, would wait for good:
        // each start fails instead.
        if self.rules.usable(template).is_err() {
            while let Some(head) = self.queue_head(template) {
                self.start(&head, SandboxEventType::Starting, reasons::ADMITTED);
            }
            return;
        }
        while self.has_place(template) {
            let Some(head) = self.queue_head(template) else { break };
            self.start(&head, SandboxEventType::Starting, reasons::ADMITTED);
        }
    }

    /// Every template's queue.
    pub fn admit_all(&mut self) {
        let templates: BTreeSet<TemplateName> = self.all().filter(|r| r.status.phase == Phase::Queued).map(|r| r.spec.template.clone()).collect();
        for t in templates {
            self.admit(&t);
        }
    }

    // ---- Moves between phases ----

    /// A start, from the template as it is now: one that's gone or no longer allowed fails it.
    pub(crate) fn start(&mut self, name: &SandboxName, kind: SandboxEventType, reason: &str) {
        if let Some(why) = self.begin_start(name, kind, reason) {
            self.fail_start(name, reasons::START_FAILED, &why);
        }
    }

    /// A start's first move: `starting`, on a new generation. Why its template refuses it, if it
    /// does: the caller fails the start, after anything that has to come first.
    fn begin_start(&mut self, name: &SandboxName, kind: SandboxEventType, reason: &str) -> Option<String> {
        let template = self.rec(name).spec.template.clone();
        let refused = self.rules.usable(&template).err();
        let now = self.now;
        let r = self.rec(name);
        let s = &mut r.status;
        s.phase = Phase::Starting;
        s.generation += 1;
        s.volume = VolumeState::Kept;
        s.queued_at = None;
        s.phase_at = now;
        s.reason = Some(reason.into());
        s.message = None;
        s.pod_uid = None;
        self.step(name, Some(kind));
        self.tasks_follow(name);
        refused
    }

    fn enqueue(&mut self, name: &SandboxName, kind: SandboxEventType, reason: &str) {
        let now = self.now;
        let s = &mut self.rec(name).status;
        s.phase = Phase::Queued;
        s.queued_at = Some(now);
        s.phase_at = now;
        s.reason = Some(reason.into());
        s.message = None;
        self.step(name, Some(kind));
        self.tasks_follow(name);
    }

    /// Its pod is ready. Only from `starting`, at the generation it was started for.
    pub fn become_ready(&mut self, name: &SandboxName, generation: u64, pod_uid: &str) -> bool {
        if !self.get(name).is_some_and(|r| r.status.phase == Phase::Starting && r.status.generation == generation) {
            return false;
        }
        let now = self.now;
        let s = &mut self.rec(name).status;
        s.phase = Phase::Ready;
        s.phase_at = now;
        s.ready_at = Some(now);
        s.active_at = Some(now);
        s.reason = None;
        s.pod_uid = Some(pod_uid.into());
        self.step(name, Some(SandboxEventType::Ready));
        true
    }

    /// The start failed: the volume is kept only if it was ever bound.
    pub fn fail_start(&mut self, name: &SandboxName, reason: &str, message: &str) {
        let now = self.now;
        let s = &mut self.rec(name).status;
        s.volume = if s.volume_bound { VolumeState::Kept } else { VolumeState::None };
        s.phase = Phase::Failed;
        s.reason = Some(reason.into());
        s.message = Some(message.into());
        s.pod_uid = None;
        s.phase_at = now;
        let template = self.rec(name).spec.template.clone();
        self.step(name, Some(SandboxEventType::Failed));
        self.fail_tasks(name, yard_types::task_reasons::SANDBOX_FAILED);
        self.admit(&template);
    }

    /// The pod goes: paused or released. A task its agent was on is cut off.
    /// The sandbox's write goes first, then its tasks': one that fails leaves the tasks as they
    /// were, beside a pod that's still there.
    pub fn stop_pod(&mut self, name: &SandboxName, to: Phase, reason: &str) {
        let had_pod = self.get(name).is_some_and(|r| r.status.phase.has_pod());
        let now = self.now;
        let s = &mut self.rec(name).status;
        s.phase = to;
        s.phase_at = now;
        s.queued_at = None;
        s.reason = Some(reason.into());
        s.message = None;
        s.pod_uid = None;
        let template = self.rec(name).spec.template.clone();
        self.step(name, Some(if to == Phase::Paused { SandboxEventType::Paused } else { SandboxEventType::Released }));
        if had_pod {
            self.interrupt_tasks(name);
        }
        if to == Phase::Released {
            self.admit(&template);
        }
    }

    pub fn delete(&mut self, name: &SandboxName, reason: &str) {
        let now = self.now;
        let s = &mut self.rec(name).status;
        if s.volume == VolumeState::Kept {
            s.volume = VolumeState::Deleted;
        }
        s.phase = Phase::Deleted;
        s.phase_at = now;
        s.queued_at = None;
        s.reason = Some(reason.into());
        s.message = None;
        s.pod_uid = None;
        let template = self.rec(name).spec.template.clone();
        self.step(name, Some(SandboxEventType::Deleted));
        self.fail_tasks(name, yard_types::task_reasons::SANDBOX_DELETED);
        self.admit(&template);
    }

    /// Its pod died, or went: `starting` again on a new pod, its generation raised. A task its
    /// agent was on is cut off.
    pub fn restart(&mut self, name: &SandboxName) {
        let refused = self.begin_start(name, SandboxEventType::Starting, reasons::RESTARTED);
        // Cut off with its pod, even if the start then fails for its template: that fails only
        // what its agent didn't have.
        self.interrupt_tasks(name);
        if let Some(why) = refused {
            self.fail_start(name, reasons::START_FAILED, &why);
        }
    }

    /// The record goes, its retention over.
    pub fn drop_record(&mut self, name: &SandboxName) {
        self.work.insert(name.clone(), None);
        self.steps.push(Step::Sandbox { name: name.clone(), record: None, event: None });
    }

    /// Writes what's in the record without an event (a bound volume, activity).
    pub fn note(&mut self, name: &SandboxName, f: impl FnOnce(&mut YardSandboxStatus)) {
        f(&mut self.rec(name).status);
        self.step(name, None);
    }

    // ---- The API's actions ----

    /// The checks a spec passes before anything is made: its own rules, then its template's.
    pub fn check_spec(&self, spec: &SandboxSpec) -> Result<(), ApiError> {
        spec.validate()?;
        let template = self.rules.templates.get(&spec.template).ok_or_else(|| ApiError::new(ErrorCode::UnknownTemplate, format!("no template {}", spec.template)))?;
        if !self.rules.allowed.contains(&spec.template) {
            return Err(ApiError::new(ErrorCode::TemplateNotAllowed, format!("this tenant isn't allowed template {}", spec.template)));
        }
        // One Yard can't build isn't listed, so it isn't there to start from either.
        if template.problem().is_some() {
            return Err(ApiError::new(ErrorCode::UnknownTemplate, format!("no template {}", spec.template)));
        }
        spec.validate_for(&template.view(&spec.template))?;
        Ok(())
    }

    /// A PUT's checks. A sandbox that's there already, of the same template, is compared with
    /// the spec rather than refused when its template has gone, been taken away or broken
    /// since: a PUT of what's there still answers it.
    pub fn check_put(&self, name: &SandboxName, spec: &SandboxSpec) -> Result<(), ApiError> {
        let there = self.get(name).filter(|r| r.status.phase != Phase::Deleted);
        if there.is_some_and(|r| r.spec.template == spec.template) && self.rules.usable(&spec.template).is_err() {
            spec.validate()?;
            return Ok(());
        }
        self.check_spec(spec)
    }

    /// A new sandbox under `name`, or one taking over a deleted record of it. `uid` and the files'
    /// revisions were chosen when its Secret was written.
    pub fn create(&mut self, name: &SandboxName, spec: YardSandboxSpec, uid: String, files: Vec<FileStatus>) {
        let now = self.now;
        let status = YardSandboxStatus {
            uid,
            revision: new_revision(),
            phase: Phase::Queued,
            reason: None,
            message: None,
            generation: 0,
            volume: VolumeState::None,
            volume_bound: false,
            files,
            queued_at: None,
            created_at: now,
            phase_at: now,
            ready_at: None,
            active_at: None,
            pod_uid: None,
            repos: BTreeMap::new(),
        };
        let record = match self.get(name) {
            // A takeover keeps the object, and so its metadata.
            Some(old) => YardSandbox { spec, status, ..old.clone() },
            None => YardSandbox::new(name.as_str(), &self.st.namespace, spec, status),
        };
        self.work.insert(name.clone(), Some(record));
        self.admit_or_queue(name, SandboxEventType::Starting, SandboxEventType::Queued, reasons::CREATED);
    }

    pub fn pause(&mut self, name: &SandboxName) -> Result<(), ApiError> {
        match self.existing(name)?.status.phase {
            Phase::Queued | Phase::Deleted => return Err(self.wrong_phase(name, "pause")),
            Phase::Starting | Phase::Ready => self.stop_pod(name, Phase::Paused, reasons::REQUESTED),
            Phase::Paused | Phase::Released | Phase::Failed => {}
        }
        Ok(())
    }

    pub fn resume(&mut self, name: &SandboxName) -> Result<(), ApiError> {
        match self.existing(name)?.status.phase {
            Phase::Deleted => return Err(self.wrong_phase(name, "resume")),
            Phase::Queued | Phase::Starting | Phase::Ready => {}
            Phase::Paused => self.start(name, SandboxEventType::Resumed, reasons::RESUMED),
            Phase::Released | Phase::Failed => self.admit_or_queue(name, SandboxEventType::Resumed, SandboxEventType::Resumed, reasons::RESUMED),
        }
        Ok(())
    }

    pub fn delete_sandbox(&mut self, name: &SandboxName, volume: VolumeChoice) -> Result<(), ApiError> {
        let s = &self.existing(name)?.status;
        match (volume, s.phase) {
            (_, Phase::Deleted) | (VolumeChoice::Keep, Phase::Released) => {}
            // Queued after a resume from released (or failed), it still has its volume: kept.
            (VolumeChoice::Keep, Phase::Queued) if s.volume == VolumeState::Kept => self.stop_pod(name, Phase::Released, reasons::REQUESTED),
            (VolumeChoice::Keep, Phase::Queued) => self.delete(name, reasons::REQUESTED),
            (VolumeChoice::Keep, Phase::Starting | Phase::Ready | Phase::Paused) => self.stop_pod(name, Phase::Released, reasons::REQUESTED),
            (VolumeChoice::Keep, Phase::Failed) if s.volume == VolumeState::Kept => self.stop_pod(name, Phase::Released, reasons::REQUESTED),
            (VolumeChoice::Keep, Phase::Failed) | (VolumeChoice::Delete, _) => self.delete(name, reasons::REQUESTED),
        }
        Ok(())
    }

    pub fn patch(&mut self, name: &SandboxName, if_match: Option<Revision>, patch: SandboxPatch) -> Result<(), ApiError> {
        let r = self.existing(name)?;
        if r.status.phase == Phase::Deleted {
            return Err(self.wrong_phase(name, "change"));
        }
        let Some(if_match) = if_match else {
            return Err(ApiError::new(ErrorCode::RevisionRequired, "a PATCH needs If-Match with the revision it's based on"));
        };
        if if_match != r.status.revision {
            let view = self.view(name).expect("it's there");
            return Err(ApiError::new(ErrorCode::RevisionMismatch, format!("sandbox {name} has moved on from revision {if_match}")).with_sandbox(view));
        }
        let next = patch.apply(&r.spec.annotations)?;
        if next != r.spec.annotations {
            let r = self.rec(name);
            r.spec.annotations = next;
            r.status.revision = new_revision();
            self.step(name, Some(SandboxEventType::Updated));
        }
        Ok(())
    }

    /// What a file `PUT` checks before its contents are read or written: it's there and not
    /// deleted, the key is one of its template's slots, and `If-Match` names the file's revision.
    pub fn check_file(&self, name: &SandboxName, key: &FileKey, if_match: Option<&Revision>) -> Result<(), ApiError> {
        let r = self.existing(name)?;
        if r.status.phase == Phase::Deleted {
            return Err(self.wrong_phase(name, "change"));
        }
        let slots = self.rules.templates.get(&r.spec.template).map(|t| t.files.iter().any(|s| &s.key == key));
        if slots != Some(true) {
            return Err(ApiError::new(ErrorCode::InvalidRequest, format!("{key} isn't one of template {}'s file slots", r.spec.template)));
        }
        let current = r.status.files.iter().find(|f| &f.key == key).map(|f| &f.revision);
        if let Some(want) = if_match
            && current != Some(want)
        {
            let view = self.view(name).expect("it's there");
            return Err(ApiError::new(ErrorCode::RevisionMismatch, format!("file {key} has moved on from revision {want}")).with_sandbox(view));
        }
        Ok(())
    }

    /// A file's contents changed (they're in the Secret already): its revision, and the
    /// sandbox's, move.
    pub fn file_changed(&mut self, name: &SandboxName, key: &FileKey, revision: Revision) {
        let r = self.rec(name);
        r.status.files.retain(|f| &f.key != key);
        r.status.files.push(FileStatus { key: key.clone(), revision });
        r.status.files.sort_by(|a, b| a.key.cmp(&b.key));
        r.status.revision = new_revision();
        self.step(name, Some(SandboxEventType::Updated));
    }

    /// For the gateway's Rex route: wakes it if it's paused. `Ok(true)` once it's ready;
    /// `Ok(false)` while it's starting.
    /// For the gateway's Rex route, and the repos and bundle routes: wakes it if it's paused.
    /// `Ok(true)` once it's ready. A deleted one is `deleted` (404 for the gateway, which can't
    /// tell it from one never made; 409 for a route that names it to change it).
    pub fn wake(&mut self, name: &SandboxName, doing: &str, deleted: ErrorCode) -> Result<bool, ApiError> {
        match self.get(name).map(|r| r.status.phase) {
            Some(Phase::Ready) => Ok(true),
            Some(Phase::Starting) => Ok(false),
            Some(Phase::Paused) => {
                self.start(name, SandboxEventType::Resumed, reasons::RESUMED);
                Ok(false)
            }
            None => Err(not_found(name)),
            Some(Phase::Deleted) if deleted == ErrorCode::NotFound => Err(not_found(name)),
            Some(_) => Err(self.wrong_phase(name, doing)),
        }
    }
}

/// Why a write didn't happen.
#[derive(Debug)]
pub enum WriteError {
    /// `resourceVersion` moved on.
    Conflict,
    AlreadyExists,
    Other(String),
}

/// Where records are written: Kubernetes, or memory in tests.
pub trait Writer: Send + Sync {
    fn create<R: Record>(&self, record: &R) -> impl Future<Output = Result<R, WriteError>> + Send;
    /// Replaces it, if `resourceVersion` is still the one it carries.
    fn replace<R: Record>(&self, record: &R) -> impl Future<Output = Result<R, WriteError>> + Send;
    fn get<R: Record>(&self, namespace: &str, name: &str) -> impl Future<Output = Result<Option<R>, WriteError>> + Send;
    /// Takes the finalizer off and deletes it: the record is gone.
    fn remove<R: Record>(&self, record: &R) -> impl Future<Output = Result<(), WriteError>> + Send;
}

impl std::fmt::Display for WriteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WriteError::Conflict => f.write_str("it was changed meanwhile"),
            WriteError::AlreadyExists => f.write_str("it's there already"),
            WriteError::Other(e) => f.write_str(e),
        }
    }
}

fn unavailable(what: &str, e: &WriteError) -> ApiError {
    ApiError::new(ErrorCode::Unavailable, format!("Kubernetes didn't take the change to {what}: {e}"))
}

/// Writes each step, then puts it in memory, then sends its event. Stops at the first step that
/// can't be written. Whether any event was sent.
pub async fn commit<W: Writer>(st: &mut TenantState, w: &W, now: Time, steps: Vec<Step>) -> Result<bool, ApiError> {
    let mut sent = false;
    st.refused = false;
    for step in steps {
        match step {
            Step::Sandbox { name, record, event } => {
                let what = format!("sandbox {name}");
                let ns = st.namespace.clone();
                let written = match write(w, &ns, &mut st.records, &name, record, &what).await {
                    Ok(written) => written,
                    Err((e, refused)) => {
                        st.refused = refused;
                        return Err(e);
                    }
                };
                // Whether an agent waits is the pod's: a new one's first idle check says it again.
                if st.records.get(&name).is_none_or(|r| r.status.phase != Phase::Ready) {
                    st.agents_waiting.remove(&name);
                }
                if !written {
                    st.active.remove(&name);
                } else if let Some(kind) = event {
                    st.emit(&name, now, kind);
                    sent = true;
                }
            }
            Step::Task { id, record, event } => {
                let what = format!("task {id}");
                let ns = st.namespace.clone();
                let written = match write(w, &ns, &mut st.tasks, &id, record, &what).await {
                    Ok(written) => written,
                    Err((e, refused)) => {
                        st.refused = refused;
                        return Err(e);
                    }
                };
                if written && event {
                    st.emit_task(&id, now);
                    sent = true;
                }
            }
        }
    }
    Ok(sent)
}

/// Writes one record (or removes it, for `None`) and puts what Kubernetes answered in `memory`.
/// Whether a record is there after; on an error, whether Kubernetes refused or failed the write
/// (true) or found the record changed outside (false).
async fn write<W: Writer, K: Ord + Clone + AsRef<str>, R: Record>(
    w: &W,
    namespace: &str,
    memory: &mut BTreeMap<K, R>,
    key: &K,
    record: Option<R>,
    what: &str,
) -> Result<bool, (ApiError, bool)> {
    let failed = |e: &WriteError| (unavailable(what, e), true);
    let Some(mut record) = record else {
        if let Some(old) = memory.get(key) {
            w.remove(old).await.map_err(|e| failed(&e))?;
        }
        memory.remove(key);
        return Ok(false);
    };
    let written = match memory.get(key) {
        None => create(w, &record).await,
        // A record deleted outside can't be taken over in place: it goes, and a new one is made.
        Some(old) if old.meta().deletion_timestamp.is_some() && old.uid() != record.uid() => {
            w.remove(old).await.map_err(|e| failed(&e))?;
            record = record.fresh(key.as_ref(), namespace);
            create(w, &record).await
        }
        Some(old) => {
            *record.meta_mut() = old.meta().clone();
            replace(w, old, record).await
        }
    };
    match written {
        Ok(r) => {
            memory.insert(key.clone(), r);
            Ok(true)
        }
        Err(Resync(fresh)) => {
            // Someone else wrote it: Kubernetes is right, and memory takes what it has.
            match fresh.map(|r| *r) {
                Some(r) => memory.insert(key.clone(), r),
                None => memory.remove(key),
            };
            Err((ApiError::new(ErrorCode::Unavailable, format!("{what} was changed outside Yard; try again")), false))
        }
        Err(Failed(e)) => Err(failed(&e)),
    }
}

enum Unwritten<R> {
    /// Changed by someone else: this is what Kubernetes has.
    Resync(Option<Box<R>>),
    Failed(WriteError),
}
use Unwritten::{Failed, Resync};

async fn create<W: Writer, R: Record>(w: &W, record: &R) -> Result<R, Unwritten<R>> {
    let mut record = record.clone();
    record.meta_mut().resource_version = None;
    for _ in 0..20 {
        match w.create(&record).await {
            // The old one's finalizer is off and it's on its way out.
            Err(WriteError::AlreadyExists) => tokio::time::sleep(StdDuration::from_millis(100)).await,
            r => return r.map_err(Failed),
        }
    }
    Err(Failed(WriteError::AlreadyExists))
}

/// Replaces `old` with `record`. On a conflict it reads the record again: if its status is still
/// what memory holds (only metadata moved: a label, a `kubectl delete`), it writes on top of
/// that; otherwise someone else wrote it.
async fn replace<W: Writer, R: Record>(w: &W, old: &R, mut record: R) -> Result<R, Unwritten<R>> {
    for _ in 0..3 {
        match w.replace(&record).await {
            Err(WriteError::Conflict) => {
                let (ns, name) = (record.meta().namespace.clone().unwrap_or_default(), record.meta().name.clone().unwrap_or_default());
                let fresh: Option<R> = w.get(&ns, &name).await.map_err(Failed)?;
                match fresh {
                    Some(f) if f.same_content(old) => *record.meta_mut() = f.meta().clone(),
                    other => return Err(Resync(other.map(Box::new))),
                }
            }
            r => return r.map_err(Failed),
        }
    }
    Err(Failed(WriteError::Conflict))
}

#[cfg(test)]
pub mod tests {
    use std::sync::Mutex;

    use super::*;

    /// Records in memory, with `resourceVersion`s, as Kubernetes keeps them: by kind and name.
    #[derive(Default)]
    pub struct MemWriter {
        pub objects: Mutex<BTreeMap<(String, String), serde_json::Value>>,
        pub fail: Mutex<Option<String>>,
        rv: Mutex<u64>,
    }

    fn key<R: Record>(name: &str) -> (String, String) {
        (R::kind(&()).to_string(), name.to_string())
    }

    impl MemWriter {
        pub fn sandbox(&self, name: &str) -> YardSandbox {
            serde_json::from_value(self.objects.lock().unwrap()[&key::<YardSandbox>(name)].clone()).unwrap()
        }

        pub fn task(&self, name: &str) -> Option<YardTask> {
            self.objects.lock().unwrap().get(&key::<YardTask>(name)).map(|v| serde_json::from_value(v.clone()).unwrap())
        }

        /// Changes a sandbox's record as someone outside Yard would.
        pub fn outside(&self, name: &str, f: impl FnOnce(&mut YardSandbox)) {
            let mut r = self.sandbox(name);
            f(&mut r);
            self.objects.lock().unwrap().insert(key::<YardSandbox>(name), serde_json::to_value(&r).unwrap());
        }
    }

    impl MemWriter {
        fn next_rv(&self) -> String {
            let mut rv = self.rv.lock().unwrap();
            *rv += 1;
            rv.to_string()
        }
        fn failing(&self, name: &str) -> bool {
            self.fail.lock().unwrap().as_deref() == Some(name)
        }
    }

    impl Writer for MemWriter {
        async fn create<R: Record>(&self, record: &R) -> Result<R, WriteError> {
            let name = record.meta().name.clone().unwrap();
            if self.failing(&name) {
                return Err(WriteError::Other("down".into()));
            }
            let mut objects = self.objects.lock().unwrap();
            if objects.contains_key(&key::<R>(&name)) {
                return Err(WriteError::AlreadyExists);
            }
            let mut r = record.clone();
            r.meta_mut().resource_version = Some(self.next_rv());
            objects.insert(key::<R>(&name), serde_json::to_value(&r).unwrap());
            Ok(r)
        }
        async fn replace<R: Record>(&self, record: &R) -> Result<R, WriteError> {
            let name = record.meta().name.clone().unwrap();
            if self.failing(&name) {
                return Err(WriteError::Other("down".into()));
            }
            let mut objects = self.objects.lock().unwrap();
            let have = objects.get(&key::<R>(&name)).ok_or(WriteError::Other("gone".into()))?;
            if have["metadata"]["resourceVersion"].as_str() != record.meta().resource_version.as_deref() {
                return Err(WriteError::Conflict);
            }
            let mut r = record.clone();
            r.meta_mut().resource_version = Some(self.next_rv());
            objects.insert(key::<R>(&name), serde_json::to_value(&r).unwrap());
            Ok(r)
        }
        async fn get<R: Record>(&self, _: &str, name: &str) -> Result<Option<R>, WriteError> {
            Ok(self.objects.lock().unwrap().get(&key::<R>(name)).map(|v| serde_json::from_value(v.clone()).unwrap()))
        }
        async fn remove<R: Record>(&self, record: &R) -> Result<(), WriteError> {
            self.objects.lock().unwrap().remove(&key::<R>(record.meta().name.as_deref().unwrap()));
            Ok(())
        }
    }

    fn template(max: u32) -> YardTemplateSpec {
        serde_json::from_value(serde_json::json!({
            "capabilities": {"os": "linux", "arch": "arm64", "agents": ["scripted"]}, "isolation": "runc", "max": max,
            "containers": [{"name": "rex", "image": "x"}], "volume": {"size": "1Gi"},
            "files": [{"key": "seed", "containers": ["rex"]}],
        }))
        .unwrap()
    }

    pub struct World {
        pub st: TenantState,
        pub w: MemWriter,
        pub templates: BTreeMap<TemplateName, YardTemplateSpec>,
        pub allowed: BTreeSet<TemplateName>,
    }

    impl World {
        pub fn new() -> Self {
            let templates = BTreeMap::from([("t".parse().unwrap(), template(2)), ("one".parse().unwrap(), template(1))]);
            let allowed = templates.keys().cloned().collect();
            World { st: TenantState::new("ns", [], []), w: MemWriter::default(), templates, allowed }
        }

        /// Decides, then commits.
        pub async fn act<T>(&mut self, f: impl FnOnce(&mut Tx) -> Result<T, ApiError>) -> Result<T, ApiError> {
            let rules = Rules { templates: &self.templates, allowed: &self.allowed, retention: StdDuration::from_secs(600) };
            let (out, steps) = {
                let mut tx = Tx::new(&self.st, &rules, now());
                let out = f(&mut tx)?;
                (out, tx.steps)
            };
            commit(&mut self.st, &self.w, now(), steps).await?;
            Ok(out)
        }

        pub fn phase(&self, name: &str) -> Phase {
            self.st.records[&name.parse::<SandboxName>().unwrap()].status.phase
        }

        pub fn kinds(&self) -> Vec<String> {
            let Poll::Events(events, _) = self.st.poll(0, &[]) else { unreachable!() };
            events
                .iter()
                .map(|e| match e {
                    Event::Sandbox(s) => format!("{}:{}", s.sandbox, serde_json::to_value(s.kind).unwrap().as_str().unwrap()),
                    Event::Task(t) => format!("{}:{}", t.task, t.kind),
                })
                .collect()
        }
    }

    fn spec(template: &str) -> YardSandboxSpec {
        YardSandboxSpec {
            template: template.parse().unwrap(),
            labels: Labels::default(),
            annotations: Default::default(),
            env: Default::default(),
            idle: Default::default(),
            ttl: None,
        }
    }

    pub fn n(s: &str) -> SandboxName {
        s.parse().unwrap()
    }

    pub async fn make(w: &mut World, name: &str, template: &str) {
        w.act(|tx| {
            tx.create(&n(name), spec(template), new_uid(), vec![]);
            Ok(())
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn admission_queues_in_order_and_a_delete_admits_the_head() {
        let mut w = World::new();
        for name in ["a", "b", "c"] {
            make(&mut w, name, "one").await;
        }
        assert_eq!((w.phase("a"), w.phase("b"), w.phase("c")), (Phase::Starting, Phase::Queued, Phase::Queued));
        let rules = Rules { templates: &w.templates, allowed: &w.allowed, retention: StdDuration::from_secs(600) };
        assert_eq!(w.st.sandbox(&rules, &n("c")).unwrap().position, Some(2));
        w.act(|tx| tx.delete_sandbox(&n("a"), VolumeChoice::Delete)).await.unwrap();
        assert_eq!((w.phase("a"), w.phase("b"), w.phase("c")), (Phase::Deleted, Phase::Starting, Phase::Queued));
        assert_eq!(w.kinds(), ["a:starting", "b:queued", "c:queued", "a:deleted", "b:starting"]);
        // Kubernetes holds what memory does.
        assert_eq!(w.w.sandbox("b").status, w.st.records[&n("b")].status);
    }

    #[tokio::test]
    async fn an_agent_waiting_is_forgotten_when_its_pod_goes() {
        let mut w = World::new();
        make(&mut w, "a", "t").await;
        let generation = w.st.records[&n("a")].status.generation;
        w.act(|tx| Ok(tx.become_ready(&n("a"), generation, "pod"))).await.unwrap();
        w.st.agents_waiting.insert(n("a"));
        // A step that leaves it ready keeps it.
        w.act(|tx| {
            tx.saw_activity(&n("a"), now());
            Ok(())
        })
        .await
        .unwrap();
        assert!(w.st.agents_waiting.contains(&n("a")));
        // Paused: the next pod's first idle check says again whether one waits, so `after`, not
        // `waiting_after`, is what it's held to until then.
        w.act(|tx| tx.pause(&n("a"))).await.unwrap();
        assert!(!w.st.agents_waiting.contains(&n("a")));
    }

    #[tokio::test]
    async fn a_paused_sandbox_keeps_its_place_and_a_release_frees_it() {
        let mut w = World::new();
        make(&mut w, "a", "one").await;
        w.act(|tx| tx.pause(&n("a"))).await.unwrap();
        make(&mut w, "b", "one").await;
        assert_eq!(w.phase("b"), Phase::Queued);
        // A resume from paused never queues.
        w.act(|tx| tx.resume(&n("a"))).await.unwrap();
        assert_eq!(w.phase("a"), Phase::Starting);
        w.act(|tx| tx.delete_sandbox(&n("a"), VolumeChoice::Keep)).await.unwrap();
        assert_eq!((w.phase("a"), w.phase("b")), (Phase::Released, Phase::Starting));
        // A resume from released goes through admission.
        w.act(|tx| tx.resume(&n("a"))).await.unwrap();
        assert_eq!(w.phase("a"), Phase::Queued);
    }

    #[tokio::test]
    async fn a_delete_keep_while_queued_keeps_the_volume_it_has() {
        let mut w = World::new();
        make(&mut w, "a", "one").await;
        w.act(|tx| tx.delete_sandbox(&n("a"), VolumeChoice::Keep)).await.unwrap();
        make(&mut w, "b", "one").await;
        // Resumed from released while its template is full: queued, with its volume.
        w.act(|tx| tx.resume(&n("a"))).await.unwrap();
        let a = &w.st.records[&n("a")].status;
        assert_eq!((a.phase, a.volume), (Phase::Queued, VolumeState::Kept));
        w.act(|tx| tx.delete_sandbox(&n("a"), VolumeChoice::Keep)).await.unwrap();
        let a = &w.st.records[&n("a")].status;
        assert_eq!((a.phase, a.volume, a.queued_at), (Phase::Released, VolumeState::Kept, None), "released again, its volume kept");
        // One queued from the start has no volume to keep: deleted, as before.
        make(&mut w, "c", "one").await;
        w.act(|tx| tx.delete_sandbox(&n("c"), VolumeChoice::Keep)).await.unwrap();
        let c = &w.st.records[&n("c")].status;
        assert_eq!((c.phase, c.volume), (Phase::Deleted, VolumeState::None));
        // The other way in: failed after its volume was made, resumed while the template is full.
        make(&mut w, "d", "t").await;
        make(&mut w, "x", "t").await;
        w.act(|tx| {
            tx.note(&n("d"), |s| s.volume_bound = true);
            tx.fail_start(&n("d"), reasons::START_TIMEOUT, "slow");
            Ok(())
        })
        .await
        .unwrap();
        make(&mut w, "e", "t").await;
        w.act(|tx| tx.resume(&n("d"))).await.unwrap();
        let d = &w.st.records[&n("d")].status;
        assert_eq!((d.phase, d.volume), (Phase::Queued, VolumeState::Kept));
        w.act(|tx| tx.delete_sandbox(&n("d"), VolumeChoice::Keep)).await.unwrap();
        let d = &w.st.records[&n("d")].status;
        assert_eq!((d.phase, d.volume, d.queued_at), (Phase::Released, VolumeState::Kept, None), "released, its volume kept");
    }

    #[tokio::test]
    async fn a_failed_start_keeps_its_volume_only_if_it_was_bound() {
        let mut w = World::new();
        make(&mut w, "a", "t").await;
        make(&mut w, "b", "t").await;
        w.act(|tx| {
            tx.note(&n("b"), |s| s.volume_bound = true);
            tx.fail_start(&n("a"), reasons::START_FAILED, "ErrImagePull");
            tx.fail_start(&n("b"), reasons::START_TIMEOUT, "slow");
            Ok(())
        })
        .await
        .unwrap();
        let a = &w.st.records[&n("a")].status;
        let b = &w.st.records[&n("b")].status;
        assert_eq!((a.phase, a.volume, a.message.as_deref()), (Phase::Failed, VolumeState::None, Some("ErrImagePull")));
        assert_eq!((b.phase, b.volume), (Phase::Failed, VolumeState::Kept));
    }

    #[tokio::test]
    async fn a_start_from_a_template_no_longer_allowed_fails() {
        let mut w = World::new();
        make(&mut w, "a", "t").await;
        w.act(|tx| tx.pause(&n("a"))).await.unwrap();
        w.allowed.remove(&"t".parse::<TemplateName>().unwrap());
        w.act(|tx| tx.resume(&n("a"))).await.unwrap();
        let a = &w.st.records[&n("a")].status;
        assert_eq!((a.phase, a.reason.as_deref()), (Phase::Failed, Some(reasons::START_FAILED)));
        assert!(a.message.as_deref().unwrap().contains("allowed"), "{:?}", a.message);
    }

    #[tokio::test]
    async fn a_queue_whose_template_goes_fails_instead_of_waiting_for_good() {
        let mut w = World::new();
        for name in ["a", "b", "c"] {
            make(&mut w, name, "one").await;
        }
        w.act(|tx| tx.delete_sandbox(&n("a"), VolumeChoice::Keep)).await.unwrap();
        assert_eq!((w.phase("a"), w.phase("b"), w.phase("c")), (Phase::Released, Phase::Starting, Phase::Queued));
        w.templates.remove(&"one".parse::<TemplateName>().unwrap());
        // The queue fails, as the timers' admission would find it.
        w.act(|tx| {
            tx.admit_all();
            Ok(())
        })
        .await
        .unwrap();
        let c = &w.st.records[&n("c")].status;
        assert_eq!((c.phase, c.reason.as_deref()), (Phase::Failed, Some(reasons::START_FAILED)));
        assert!(c.message.as_deref().unwrap().contains("isn't on this cluster"), "{:?}", c.message);
        // A released one resumed isn't queued behind nothing: its start fails.
        w.act(|tx| tx.resume(&n("a"))).await.unwrap();
        assert_eq!(w.phase("a"), Phase::Failed);
        // The running one carries on.
        assert_eq!(w.phase("b"), Phase::Starting);
    }

    #[tokio::test]
    async fn a_put_of_whats_there_is_answered_after_its_template_goes_and_a_broken_template_is_refused() {
        let mut w = World::new();
        make(&mut w, "a", "t").await;
        let put = |template: &str| -> SandboxSpec { serde_json::from_value(serde_json::json!({"template": template})).unwrap() };
        let rules = Rules { templates: &w.templates, allowed: &w.allowed, retention: StdDuration::from_secs(600) };
        assert!(Tx::new(&w.st, &rules, now()).check_put(&n("a"), &put("t")).is_ok());
        w.templates.remove(&"t".parse::<TemplateName>().unwrap());
        let rules = Rules { templates: &w.templates, allowed: &w.allowed, retention: StdDuration::from_secs(600) };
        let tx = Tx::new(&w.st, &rules, now());
        assert!(tx.check_put(&n("a"), &put("t")).is_ok(), "what's there is compared, not refused");
        assert_eq!(tx.check_put(&n("new"), &put("t")).unwrap_err().body.error.code, ErrorCode::UnknownTemplate);
        // One Yard can't build is as good as not there.
        let mut broken = template(5);
        broken.isolation = yard_types::Isolation::Microvm;
        w.templates.insert("broken".parse().unwrap(), broken);
        w.allowed.insert("broken".parse().unwrap());
        let rules = Rules { templates: &w.templates, allowed: &w.allowed, retention: StdDuration::from_secs(600) };
        assert_eq!(Tx::new(&w.st, &rules, now()).check_put(&n("new"), &put("broken")).unwrap_err().body.error.code, ErrorCode::UnknownTemplate);
    }

    #[tokio::test]
    async fn a_step_that_cant_be_written_sends_no_event_and_leaves_memory_as_kubernetes_has_it() {
        let mut w = World::new();
        make(&mut w, "a", "one").await;
        make(&mut w, "b", "one").await;
        *w.w.fail.lock().unwrap() = Some("b".into());
        // Deleting a would admit b; b's write fails, so b stays queued, and a's delete stands.
        let e = w.act(|tx| tx.delete_sandbox(&n("a"), VolumeChoice::Delete)).await.unwrap_err();
        assert_eq!(e.code(), ErrorCode::Unavailable);
        assert_eq!((w.phase("a"), w.phase("b")), (Phase::Deleted, Phase::Queued));
        assert_eq!(w.kinds().last().unwrap(), "a:deleted");
        // The next tick admits it.
        *w.w.fail.lock().unwrap() = None;
        w.act(|tx| {
            tx.admit_all();
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(w.phase("b"), Phase::Starting);
    }

    #[tokio::test]
    async fn a_conflict_from_metadata_alone_is_written_through_and_one_from_a_status_isnt() {
        let mut w = World::new();
        make(&mut w, "a", "t").await;
        // A label added outside moves resourceVersion only.
        w.w.outside("a", |o| {
            o.metadata.labels = Some([("x".to_string(), "y".to_string())].into());
            o.metadata.resource_version = Some("999".into());
        });
        w.act(|tx| tx.pause(&n("a"))).await.unwrap();
        assert_eq!(w.w.sandbox("a").status.phase, Phase::Paused);
        // A status written outside: memory takes Kubernetes' word, and the request fails.
        w.w.outside("a", |o| {
            o.status.reason = Some("someone else".into());
            o.metadata.resource_version = Some("1000".into());
        });
        let e = w.act(|tx| tx.resume(&n("a"))).await.unwrap_err();
        assert_eq!(e.code(), ErrorCode::Unavailable);
        assert_eq!(w.st.records[&n("a")].status.reason.as_deref(), Some("someone else"));
    }

    #[tokio::test]
    async fn a_takeover_keeps_the_object_with_a_new_uid_and_generation() {
        let mut w = World::new();
        make(&mut w, "a", "t").await;
        let old = w.st.records[&n("a")].status.uid.clone();
        w.act(|tx| tx.delete_sandbox(&n("a"), VolumeChoice::Delete)).await.unwrap();
        make(&mut w, "a", "t").await;
        let r = &w.st.records[&n("a")];
        assert_ne!(r.status.uid, old);
        assert_eq!((r.status.phase, r.status.generation, r.status.volume_bound), (Phase::Starting, 1, false));
        assert!(r.metadata.finalizers.as_ref().unwrap().contains(&crate::crd::FINALIZER.to_string()));
    }

    #[tokio::test]
    async fn ready_only_from_the_generation_it_was_started_for() {
        let mut w = World::new();
        make(&mut w, "a", "t").await;
        assert!(!w.act(|tx| Ok(tx.become_ready(&n("a"), 7, "pod"))).await.unwrap());
        assert!(w.act(|tx| Ok(tx.become_ready(&n("a"), 1, "pod"))).await.unwrap());
        assert_eq!(w.phase("a"), Phase::Ready);
        w.act(|tx| {
            tx.restart(&n("a"));
            Ok(())
        })
        .await
        .unwrap();
        let r = &w.st.records[&n("a")].status;
        assert_eq!((r.phase, r.generation, r.reason.as_deref()), (Phase::Starting, 2, Some(reasons::RESTARTED)));
    }
}
