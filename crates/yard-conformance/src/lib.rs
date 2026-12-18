//! Yard API v0's conformance suite. It tests the contract through the API alone, so it runs
//! unchanged against the fake (`yard-fake`) and against a real Yard on a cluster.
//!
//! A [`Target`] is a base URL, tokens, and the names of fixture templates that behave in known
//! ways (one that's never ready, one that always fails, one with `max: 1`, and so on). Each case
//! has an ID, a group, and the line of the design's tables or rules it checks:
//!
//! - `core`: through the API alone.
//! - `timing`: needs the target's clock moved ([`Hooks::advance`]): idle, `release_after`, `ttl`,
//!   event retention, the gateway's hold.
//! - `agent`: needs a task's agent scripted ([`Hooks::agent`]).
//! - `faults`: needs faults injected: the API down, a start that fails, a pod that dies, a
//!   sandbox deleted outside the API, a restart.
//!
//! A case needs the hooks its groups imply (`timing`: [`Hook::Advance`]; `agent`:
//! [`Hook::Agent`]) and any it names; one whose hooks the target doesn't offer is skipped, and
//! says which. Cases that change what other cases see (the clock, faults, the `max: 1` template,
//! the tenant's whole event stream) run alone, after the rest. Cases that must wait out event
//! retention or the gateway's wake timeout are `slow`: a real target runs them only when asked.
//!
//! A target's `margin` is how far either side of a deadline a case looks: a minute on the fake,
//! whose clock jumps, and a few seconds more than the controller's polling on a real one.

mod cases;
mod client;
mod ctx;
mod hooks;

use std::{
    collections::BTreeSet,
    fmt,
    sync::Arc,
    time::{Duration, Instant},
};

pub use client::{Api, Body, Resp};
pub use ctx::Ctx;
pub use hooks::{BoxFut, ControlHooks, Hook, Hooks};

/// What a case needs beyond the API.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Group {
    Core,
    Timing,
    Agent,
    Faults,
}

impl Group {
    pub fn as_str(self) -> &'static str {
        match self {
            Group::Core => "core",
            Group::Timing => "timing",
            Group::Agent => "agent",
            Group::Faults => "faults",
        }
    }
}

impl std::str::FromStr for Group {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        match s {
            "core" => Ok(Group::Core),
            "timing" => Ok(Group::Timing),
            "agent" => Ok(Group::Agent),
            "faults" => Ok(Group::Faults),
            _ => Err(format!("no group {s}: core, timing, agent or faults")),
        }
    }
}

/// The tokens the suite uses. All but `other` belong to the target's tenant.
#[derive(Clone, Debug)]
pub struct Tokens {
    /// `read`, `manage` and `attach`.
    pub full: String,
    pub read: String,
    pub manage: String,
    pub attach: String,
    /// `read`, `manage` and `attach`, in another tenant.
    pub other: String,
}

/// The fixture templates, and the names inside them the suite relies on.
///
/// Each of the first seven must take the optional file [`Fixtures::file`] and the agent
/// [`Fixtures::agent`], and the tenant must be allowed each of them; `not_allowed` must be a
/// template the tenant isn't allowed. `small` must also be allowed in the other tenant.
#[derive(Clone, Debug)]
pub struct Fixtures {
    /// Becomes ready; a high `max`.
    pub basic: String,
    /// `max: 1`.
    pub small: String,
    /// `tasks: false`.
    pub no_tasks: String,
    /// Also takes the required file [`Fixtures::required_file`].
    pub files: String,
    /// Never becomes ready.
    pub stuck: String,
    /// Fails to start, with its volume made.
    pub broken: String,
    /// Fails to start before it has a volume.
    pub broken_no_volume: String,
    pub not_allowed: String,
    pub agent: String,
    pub file: String,
    pub required_file: String,
}

impl Fixtures {
    /// The names `yard-fake`'s example config uses.
    pub fn example() -> Self {
        Fixtures {
            basic: "basic".into(),
            small: "small".into(),
            no_tasks: "no-tasks".into(),
            files: "files".into(),
            stuck: "stuck".into(),
            broken: "broken".into(),
            broken_no_volume: "broken-no-volume".into(),
            not_allowed: "elsewhere".into(),
            agent: "claude".into(),
            file: "token".into(),
            required_file: "seed".into(),
        }
    }
}

/// A Yard to test.
#[derive(Clone)]
pub struct Target {
    /// `http://host:port`, without a trailing `/`.
    pub base_url: String,
    /// The tokens' tenant, and the other tenant's, for the hooks.
    pub tenant: String,
    pub other_tenant: String,
    pub tokens: Tokens,
    pub fixtures: Fixtures,
    pub hooks: Option<Arc<dyn Hooks>>,
    /// The longest a sandbox of `basic` may take to become ready.
    pub ready_timeout: Duration,
    /// How long the gateway holds a request for a sandbox to become ready, before 504.
    pub wake_timeout: Duration,
    /// How long the target keeps events (at least 10 minutes).
    pub event_retention: Duration,
    /// How long it keeps a finished task's record: 7 days, or less on a target made for tests.
    pub task_retention: Duration,
    /// What the gateway's Rex route is asked for (`/s/{name}/api/<this>`), and deckhand's.
    pub rex_path: String,
    pub deckhand_path: String,
    /// Cases run at once, outside those that run alone.
    pub concurrency: usize,
    /// How far either side of a deadline a case looks for what happens at it.
    pub margin: Duration,
}

impl Target {
    /// `yard-fake` started with its example config, at `api_url` and `control_url`.
    pub fn fake(api_url: &str, control_url: &str) -> Target {
        Target {
            base_url: api_url.trim_end_matches('/').into(),
            tenant: "yard".into(),
            other_tenant: "other".into(),
            tokens: Tokens { full: "yard-full".into(), read: "yard-read".into(), manage: "yard-manage".into(), attach: "yard-attach".into(), other: "other-full".into() },
            fixtures: Fixtures::example(),
            hooks: Some(Arc::new(ControlHooks::all(control_url))),
            ready_timeout: Duration::from_secs(10),
            wake_timeout: Duration::from_secs(120),
            event_retention: Duration::from_secs(600),
            task_retention: yard_types::TASK_RETENTION.std(),
            rex_path: "control".into(),
            deckhand_path: "healthz".into(),
            concurrency: 8,
            margin: Duration::from_secs(60),
        }
    }
}

type Run = Arc<dyn Fn(Ctx) -> BoxFut<'static, Result<(), String>> + Send + Sync>;

/// One test: one cell of a table, or one rule.
#[derive(Clone)]
pub struct Case {
    pub id: String,
    pub group: Group,
    /// Other groups whose hooks it needs.
    pub also: Vec<Group>,
    /// Where in the design it comes from: a table and its cell, or a rule.
    pub doc: String,
    /// Runs alone, after the rest.
    pub alone: bool,
    /// Waits out event retention or the wake timeout: a real target runs it only when asked.
    pub slow: bool,
    /// Hooks it needs beyond those its groups imply.
    pub hooks: Vec<Hook>,
    run: Run,
}

impl Case {
    pub fn groups(&self) -> BTreeSet<Group> {
        std::iter::once(self.group).chain(self.also.iter().copied()).collect()
    }

    /// Every hook it needs.
    pub fn needs(&self) -> BTreeSet<Hook> {
        let implied = self.groups().into_iter().filter_map(|g| match g {
            Group::Timing => Some(Hook::Advance),
            Group::Agent => Some(Hook::Agent),
            Group::Core | Group::Faults => None,
        });
        implied.chain(self.hooks.iter().copied()).collect()
    }
}

impl fmt::Debug for Case {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} [{}] {}", self.id, self.group.as_str(), self.doc)
    }
}

/// Every case, in order.
pub fn cases() -> Vec<Case> {
    cases::all()
}

#[derive(Debug, Clone)]
pub enum Outcome {
    Passed,
    Failed(String),
    Skipped(String),
}

#[derive(Debug, Clone)]
pub struct CaseResult {
    pub id: String,
    pub group: Group,
    pub doc: String,
    pub outcome: Outcome,
    pub took: Duration,
}

#[derive(Debug, Default)]
pub struct Report {
    pub results: Vec<CaseResult>,
}

impl Report {
    pub fn failed(&self) -> Vec<&CaseResult> {
        self.results.iter().filter(|r| matches!(r.outcome, Outcome::Failed(_))).collect()
    }

    pub fn count(&self) -> (usize, usize, usize) {
        let n = |f: fn(&Outcome) -> bool| self.results.iter().filter(|r| f(&r.outcome)).count();
        (n(|o| matches!(o, Outcome::Passed)), n(|o| matches!(o, Outcome::Failed(_))), n(|o| matches!(o, Outcome::Skipped(_))))
    }
}

impl fmt::Display for Report {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for r in &self.results {
            let (mark, note) = match &r.outcome {
                Outcome::Passed => ("ok  ", String::new()),
                Outcome::Failed(m) => ("FAIL", format!("\n      {m}")),
                Outcome::Skipped(m) => ("skip", format!("  ({m})")),
            };
            writeln!(f, "{mark} {:<7} {:<46} {:>6}ms{note}", r.group.as_str(), r.id, r.took.as_millis())?;
        }
        let (passed, failed, skipped) = self.count();
        write!(f, "{passed} passed, {failed} failed, {skipped} skipped")
    }
}

/// Which cases to run. A case left out by `skip` or `slow` is reported as skipped, with why.
#[derive(Clone, Debug, Default)]
pub struct Filter {
    /// Only these groups (all, when empty). A case is in each group `--list` shows for it: its own,
    /// and those whose hooks it needs.
    pub groups: Vec<Group>,
    /// Only IDs starting with one of these (all, when empty).
    pub prefixes: Vec<String>,
    /// Not IDs starting with one of these.
    pub skip: Vec<String>,
    /// Run the slow cases too.
    pub slow: bool,
}

impl Filter {
    fn keeps(&self, c: &Case) -> bool {
        (self.groups.is_empty() || c.groups().iter().any(|g| self.groups.contains(g))) && (self.prefixes.is_empty() || self.prefixes.iter().any(|p| c.id.starts_with(p.as_str())))
    }

    /// Why a kept case isn't run.
    fn holds_back(&self, c: &Case) -> Option<String> {
        if let Some(p) = self.skip.iter().find(|p| c.id.starts_with(p.as_str())) {
            return Some(format!("left out by --skip {p}"));
        }
        (c.slow && !self.slow).then(|| "slow: --slow runs it".to_string())
    }
}

/// Runs the cases `filter` keeps against `target`: the ones that can share it first, some at
/// once, then the ones that run alone, one by one.
pub async fn run(target: Target, filter: &Filter) -> Report {
    let target = Arc::new(target);
    let run_id = ctx::run_id();
    let chosen: Vec<Case> = cases().into_iter().filter(|c| filter.keeps(c)).collect();
    let mut results = Vec::new();
    let (held, chosen): (Vec<_>, Vec<_>) = chosen.into_iter().partition(|c| filter.holds_back(c).is_some());
    for c in held {
        let why = filter.holds_back(&c).unwrap_or_default();
        results.push(CaseResult { id: c.id, group: c.group, doc: c.doc, outcome: Outcome::Skipped(why), took: Duration::ZERO });
    }
    let (shared, alone): (Vec<_>, Vec<_>) = chosen.into_iter().partition(|c| !c.alone);
    let limit = Arc::new(tokio::sync::Semaphore::new(target.concurrency.max(1)));
    let mut set = tokio::task::JoinSet::new();
    for (i, case) in shared.into_iter().enumerate() {
        let (target, limit, run_id) = (target.clone(), limit.clone(), run_id.clone());
        set.spawn(async move {
            let _permit = limit.acquire_owned().await;
            (i, run_case(&target, &run_id, case).await)
        });
    }
    let mut first = Vec::new();
    while let Some(r) = set.join_next().await {
        first.push(r.expect("a case's task doesn't panic"));
    }
    first.sort_by_key(|(i, _)| *i);
    results.extend(first.into_iter().map(|(_, r)| r));
    for case in alone {
        results.push(run_case(&target, &run_id, case).await);
    }
    Report { results }
}

async fn run_case(target: &Arc<Target>, run_id: &str, case: Case) -> CaseResult {
    let start = Instant::now();
    let result = |outcome| CaseResult { id: case.id.clone(), group: case.group, doc: case.doc.clone(), outcome, took: start.elapsed() };
    let supported = |h: &Hook| target.hooks.as_ref().is_some_and(|hooks| hooks.supports(*h));
    let missing: Vec<&str> = case.needs().iter().filter(|h| !supported(h)).map(|h| h.as_str()).collect();
    if !missing.is_empty() {
        return result(Outcome::Skipped(format!("the target doesn't offer the hook {}", missing.join(", "))));
    }
    let cx = Ctx::new(target.clone(), run_id, &case.id);
    // A case that waits out the target's deadlines gets as long as they take.
    let waits = if case.group == Group::Timing || case.slow { target.event_retention * 3 + target.wake_timeout + target.margin * 20 } else { Duration::ZERO };
    let limit = target.ready_timeout * 6 + target.wake_timeout + Duration::from_secs(60) + waits;
    let outcome = match tokio::time::timeout(limit, (case.run)(cx.clone())).await {
        Ok(Ok(())) => Outcome::Passed,
        Ok(Err(m)) => Outcome::Failed(m),
        Err(_) => Outcome::Failed(format!("took longer than {}s", limit.as_secs())),
    };
    cx.clean_up().await;
    result(outcome)
}

/// Fails a case with a message unless `cond` holds.
#[macro_export]
macro_rules! ensure {
    ($cond:expr, $($fmt:tt)+) => {
        if !$cond {
            return Err(format!($($fmt)+));
        }
    };
}

/// Fails a case unless the two are equal, showing both.
#[macro_export]
macro_rules! ensure_eq {
    ($left:expr, $right:expr, $($fmt:tt)+) => {{
        let (l, r) = (&$left, &$right);
        if l != r {
            return Err(format!("{}: got {:?}, want {:?}", format!($($fmt)+), l, r));
        }
    }};
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn case_ids_are_unique_and_fit_in_a_label() {
        let all = cases();
        let mut ids: Vec<&str> = all.iter().map(|c| c.id.as_str()).collect();
        ids.sort();
        let before = ids.len();
        ids.dedup();
        assert_eq!(ids.len(), before, "two cases share an ID");
        for id in ids {
            assert!(id.parse::<yard_types::LabelValue>().is_ok(), "{id} isn't a label value: each case labels what it makes with its ID");
        }
    }

    /// `--group agent` ran 7 of the 10 cases `--list` shows under agent, and said "7 passed, 0
    /// failed, 0 skipped": the three whose own group is timing or faults were left out unsaid.
    #[test]
    fn a_group_runs_every_case_listed_under_it() {
        let all = cases();
        for g in [Group::Core, Group::Agent, Group::Timing, Group::Faults] {
            let filter = Filter { groups: vec![g], ..Filter::default() };
            let kept: BTreeSet<&str> = all.iter().filter(|c| filter.keeps(c)).map(|c| c.id.as_str()).collect();
            let listed: BTreeSet<&str> = all.iter().filter(|c| c.groups().contains(&g)).map(|c| c.id.as_str()).collect();
            assert_eq!(kept, listed, "--group {}", g.as_str());
        }
        let agent = Filter { groups: vec![Group::Agent], ..Filter::default() };
        assert!(all.iter().any(|c| c.group != Group::Agent && agent.keeps(c)), "a case that needs the agent's hooks runs with --group agent");
        // One the group holds but can't run without --slow is reported, with why: never dropped.
        let timing = Filter { groups: vec![Group::Timing], ..Filter::default() };
        let slow: Vec<&Case> = all.iter().filter(|c| c.slow && timing.keeps(c)).collect();
        assert!(!slow.is_empty());
        for c in slow {
            assert_eq!(timing.holds_back(c).as_deref(), Some("slow: --slow runs it"), "{}", c.id);
        }
    }

    #[test]
    fn every_cell_of_the_action_table_has_a_case() {
        let ids: BTreeSet<String> = cases().into_iter().map(|c| c.id).collect();
        let rows = ["put-same-spec", "pause", "resume", "delete-keep", "delete-delete", "patch-a-file", "gateway-rex", "gateway-deckhand"];
        for row in rows {
            for phase in yard_types::Phase::ALL {
                assert!(ids.contains(&format!("table.{row}.{phase}")), "no case for {row} × {phase}");
            }
        }
    }
}
