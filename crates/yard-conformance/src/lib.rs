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
//! A case that needs hooks the target doesn't have is skipped, and says so. Cases that change
//! what other cases see (the clock, faults, the `max: 1` template, the tenant's whole event
//! stream) run alone, after the rest.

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
pub use hooks::{BoxFut, FakeHooks, Hooks};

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
    /// What the gateway's Rex route is asked for (`/s/{name}/api/<this>`), and deckhand's.
    pub rex_path: String,
    pub deckhand_path: String,
    /// Cases run at once, outside those that run alone.
    pub concurrency: usize,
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
            hooks: Some(Arc::new(FakeHooks::new(control_url))),
            ready_timeout: Duration::from_secs(10),
            wake_timeout: Duration::from_secs(120),
            event_retention: Duration::from_secs(600),
            rex_path: "control".into(),
            deckhand_path: "healthz".into(),
            concurrency: 8,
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
    run: Run,
}

impl Case {
    pub fn needs(&self) -> BTreeSet<Group> {
        std::iter::once(self.group).chain(self.also.iter().copied()).filter(|g| *g != Group::Core).collect()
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

/// Which cases to run.
#[derive(Clone, Debug, Default)]
pub struct Filter {
    /// Only these groups (all, when empty).
    pub groups: Vec<Group>,
    /// Only IDs starting with one of these (all, when empty).
    pub prefixes: Vec<String>,
}

impl Filter {
    fn keeps(&self, c: &Case) -> bool {
        (self.groups.is_empty() || self.groups.contains(&c.group)) && (self.prefixes.is_empty() || self.prefixes.iter().any(|p| c.id.starts_with(p.as_str())))
    }
}

/// Runs the cases `filter` keeps against `target`: the ones that can share it first, some at
/// once, then the ones that run alone, one by one.
pub async fn run(target: Target, filter: &Filter) -> Report {
    let target = Arc::new(target);
    let run_id = ctx::run_id();
    let chosen: Vec<Case> = cases().into_iter().filter(|c| filter.keeps(c)).collect();
    let (shared, alone): (Vec<_>, Vec<_>) = chosen.into_iter().partition(|c| !c.alone);
    let mut results = Vec::new();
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
    let supported = |g: &Group| target.hooks.as_ref().is_some_and(|h| h.supports(*g));
    if let Some(g) = case.needs().iter().find(|g| !supported(g)) {
        return result(Outcome::Skipped(format!("the target has no {} hooks", g.as_str())));
    }
    let cx = Ctx::new(target.clone(), run_id, &case.id);
    let limit = target.ready_timeout * 6 + target.wake_timeout + Duration::from_secs(60);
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
