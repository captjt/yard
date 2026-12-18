//! Sandboxes: what a client asks for (`SandboxSpec`), what it gets back (`Sandbox`), and the
//! phases in between.

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{
    AnnotationKey, Annotations, Cursor, Duration, Env, FileKey, Files, Labels, Limit, RepoName, Revision, SandboxName, Template, TemplateIdle, TemplateName, Time, ValidationError,
    fields,
};

/// How long a released or failed sandbox is kept before it's deleted, when its spec doesn't say.
pub const DEFAULT_TTL: Duration = match Duration::from_secs_const(7 * 86_400) {
    Some(d) => d,
    None => unreachable!(),
};

/// Where a sandbox is in its life.
///
/// ```text
///             ┌──────────── resume ────────────┐
///             ▼                                │
///  queued ─▶ starting ─▶ ready ─── pause ─▶ paused ─── DELETE keep ─▶ released
///    │          │          │                   │                          │
///    └──────────┴──────────┴─── DELETE ────────┴──────────────────────────┴─▶ deleted
///               └─▶ failed (with a reason)
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    /// Waiting for admission: its template's `max` is reached. No pod, no volume.
    Queued,
    /// A pod is being started on its volume.
    Starting,
    /// Its pod is up, and Rex answers.
    Ready,
    /// No pod; its volume is kept, and it keeps its place under `max`. A connection to its Rex
    /// through the gateway wakes it.
    Paused,
    /// No pod; its volume is kept, but it has given up its place. Deleted after its `ttl`.
    Released,
    /// It couldn't start (see `reason`). Its volume is kept if it had one. Deleted after `ttl`.
    Failed,
    /// Gone, with its volume. Its record is kept as long as events are.
    Deleted,
}

impl Phase {
    /// Every phase, in the order of a sandbox's life.
    pub const ALL: [Phase; 7] = [Phase::Queued, Phase::Starting, Phase::Ready, Phase::Paused, Phase::Released, Phase::Failed, Phase::Deleted];

    /// Whether a sandbox in this phase takes a place under its template's `max`.
    pub fn counts_against_max(self) -> bool {
        matches!(self, Phase::Starting | Phase::Ready | Phase::Paused)
    }

    /// Whether a pod runs (or is being started) in this phase.
    pub fn has_pod(self) -> bool {
        matches!(self, Phase::Starting | Phase::Ready)
    }

    /// Its name on the wire: `queued`, `starting`, and so on.
    pub fn as_str(self) -> &'static str {
        match self {
            Phase::Queued => "queued",
            Phase::Starting => "starting",
            Phase::Ready => "ready",
            Phase::Paused => "paused",
            Phase::Released => "released",
            Phase::Failed => "failed",
            Phase::Deleted => "deleted",
        }
    }
}

impl std::fmt::Display for Phase {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// What has become of a sandbox's home volume.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum VolumeState {
    /// It hasn't had one yet (it's never started), or never will.
    None,
    /// It has one, in use or kept.
    Kept,
    /// It had one, and it's been deleted.
    Deleted,
}

/// Why a sandbox is in its phase: the `reason` field's known values. More may come.
pub mod reasons {
    /// `starting`: made, and admitted at once.
    pub const CREATED: &str = "created";
    /// `starting`: it was queued, and a place came free.
    pub const ADMITTED: &str = "admitted";
    /// `starting` or `queued`: a resume, or a connection that woke it.
    pub const RESUMED: &str = "resumed";
    /// `starting`: its pod died (its node went, it ran out of memory), and a new one is starting.
    pub const RESTARTED: &str = "restarted";
    /// `paused`, `released`, `deleted`: a client asked.
    pub const REQUESTED: &str = "requested";
    /// `paused`: idle longer than its `idle.after` (or `idle.waiting_after`).
    pub const IDLE: &str = "idle";
    /// `released`: paused longer than its `idle.release_after`.
    pub const RELEASE_AFTER: &str = "release_after";
    /// `deleted`: released or failed longer than its `ttl`.
    pub const TTL: &str = "ttl";
    /// `deleted`: removed outside the API (its objects were deleted in the cluster).
    pub const EXTERNAL: &str = "external";
    /// `failed`: its pod couldn't start. `message` says more.
    pub const START_FAILED: &str = "start_failed";
    /// `failed`: it wasn't ready within its template's `start_timeout`.
    pub const START_TIMEOUT: &str = "start_timeout";
}

/// Idle overrides in a sandbox's spec. Each one left out comes from the template.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct IdleOverrides {
    /// How long it may sit idle while `ready` before it's paused: a duration (90s, 15m, 2h, 7d),
    /// or `never`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<Limit>,
    /// The same, while an agent in it is waiting on a person: a duration, or `never`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting_after: Option<Limit>,
    /// How long it may stay `paused` before it's released: a duration, or `never`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_after: Option<Limit>,
}

impl IdleOverrides {
    /// Whether it overrides nothing.
    pub fn is_empty(&self) -> bool {
        *self == IdleOverrides::default()
    }

    /// The rules that apply: these overrides over the template's.
    pub fn resolve(&self, template: &TemplateIdle) -> TemplateIdle {
        TemplateIdle {
            after: self.after.unwrap_or(template.after),
            waiting_after: self.waiting_after.unwrap_or(template.waiting_after),
            release_after: self.release_after.unwrap_or(template.release_after),
            ignore_clients: template.ignore_clients.clone(),
            probes: template.probes.clone(),
        }
    }
}

/// `PUT /v1/sandboxes/{name}`: create a sandbox, or get the one there.
///
/// The spec a `PUT` compares is everything but `annotations`, with each file compared by its
/// contents. Left-out collections are empty; a left-out `ttl` or
/// idle override is different from one given with the default's value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SandboxSpec {
    /// The template it's made from: one its tenant is allowed.
    pub template: TemplateName,
    /// Fixed once it's made.
    #[serde(default, skip_serializing_if = "Labels::is_empty")]
    pub labels: Labels,
    /// Changed later with `PATCH`. Not compared.
    #[serde(default, skip_serializing_if = "Annotations::is_empty")]
    pub annotations: Annotations,
    /// Not for secrets: those are files.
    #[serde(default, skip_serializing_if = "Env::is_empty")]
    pub env: Env,
    /// Fill the template's file slots.
    #[serde(default, skip_serializing_if = "Files::is_empty")]
    pub files: Files,
    /// Its own idle times, over its template's.
    #[serde(default, skip_serializing_if = "IdleOverrides::is_empty")]
    pub idle: IdleOverrides,
    /// How long it's kept once released or failed (default 7d).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttl: Option<Limit>,
}

impl SandboxSpec {
    /// A spec with only a template: no labels, annotations, environment or files, and the
    /// template's idle times.
    pub fn new(template: TemplateName) -> Self {
        Self { template, labels: Labels::new(), annotations: Annotations::new(), env: Env::new(), files: Files::new(), idle: IdleOverrides::default(), ttl: None }
    }

    /// The checks that need no template: labels, annotations, environment, and the files' size.
    pub fn validate(&self) -> Result<(), ValidationError> {
        fields::validate_labels(&self.labels)?;
        fields::validate_annotations(&self.annotations)?;
        fields::validate_env(&self.env)?;
        fields::validate_files_size(fields::files_total_bytes(self.files.values()))
    }

    /// The checks against its template: every file fills one of its slots, and every required
    /// slot is filled.
    pub fn validate_for(&self, template: &Template) -> Result<(), ValidationError> {
        if let Some(k) = self.files.keys().find(|k| template.slot(k).is_none()) {
            return Err(ValidationError::new("files", format!("{k} isn't one of template {}'s file slots", template.name)));
        }
        if let Some(s) = template.files.iter().find(|s| s.required && !self.files.contains_key(&s.key)) {
            return Err(ValidationError::new("files", format!("{} is required by template {}", s.key, template.name)));
        }
        Ok(())
    }

    /// Whether `other` asks for the same sandbox: everything but the annotations is equal.
    pub fn same_spec(&self, other: &SandboxSpec) -> bool {
        self.template == other.template && self.labels == other.labels && self.env == other.env && self.files == other.files && self.idle == other.idle && self.ttl == other.ttl
    }

    /// Its `ttl`, or [`DEFAULT_TTL`] when it gives none.
    pub fn ttl(&self) -> Limit {
        self.ttl.unwrap_or(Limit::After(DEFAULT_TTL))
    }
}

/// One of a sandbox's files, as its status shows it: never its contents or its hash.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FileStatus {
    /// The slot it fills.
    pub key: FileKey,
    /// Moves when the file's contents change, and only then.
    pub revision: Revision,
}

/// A sandbox, as it is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Sandbox {
    /// Its name, unique in its tenant.
    pub name: SandboxName,
    /// New each time the name is made again after a delete.
    pub uid: String,
    /// The template it was made from.
    pub template: TemplateName,
    /// Moves when its annotations or a file change, and only then: a phase change never moves it.
    pub revision: Revision,
    /// Where it is in its life.
    pub phase: Phase,
    /// In `queued`: its place in its template's queue, from 1.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub position: Option<u32>,
    /// Why it's in this phase: `created`, `admitted`, `resumed`, `restarted`, `requested`, `idle`,
    /// `release_after`, `ttl`, `external`, `start_failed`, `start_timeout`. More may come.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// More about the reason, for people: in `failed`, what Kubernetes said about its pod.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// Raised each time a pod starts for it: 0 before the first.
    pub generation: u64,
    /// What has become of its home volume.
    pub volume: VolumeState,
    /// Its labels, as it was made with them.
    #[serde(default)]
    pub labels: Labels,
    /// Its annotations, as they are now.
    #[serde(default)]
    pub annotations: Annotations,
    /// The environment it was made with.
    #[serde(default)]
    pub env: Env,
    /// Its files, each with its revision: never their contents.
    #[serde(default)]
    pub files: Vec<FileStatus>,
    /// The repositories put in it through `PUT /v1/sandboxes/{name}/repos/{repo}`.
    #[serde(default)]
    pub repos: Vec<RepoName>,
    /// The idle rules that apply to it: its spec's over its template's.
    pub idle: TemplateIdle,
    /// How long it's kept once released or failed: its spec's, or 7d.
    pub ttl: Limit,
    /// When its name was made, this time.
    pub created_at: Time,
    /// When it entered its phase.
    pub phase_at: Time,
    /// When it last became ready.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ready_at: Option<Time>,
    /// In `paused`: when it will be released, unless something wakes it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub releases_at: Option<Time>,
    /// In `released` or `failed`: when it will be deleted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deletes_at: Option<Time>,
}

/// `GET /v1/sandboxes`: the sandboxes that aren't deleted, and the cursor to watch from, taken
/// at the same moment, so nothing falls between the list and the watch.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct SandboxList {
    /// The sandboxes that aren't deleted.
    pub sandboxes: Vec<Sandbox>,
    /// Where a watch from this list starts: give it to `GET /v1/events`.
    pub cursor: Cursor,
}

/// `PATCH /v1/sandboxes/{name}`: change annotations. A value sets one, `null` removes one, and
/// those left out stay as they are. Needs `If-Match: <revision>`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SandboxPatch {
    /// The annotations to set (a value) or remove (`null`).
    #[serde(default)]
    pub annotations: BTreeMap<AnnotationKey, Option<String>>,
}

impl SandboxPatch {
    /// The annotations after the patch, checked as a client's annotations are.
    pub fn apply(&self, current: &Annotations) -> Result<Annotations, ValidationError> {
        let mut next = current.clone();
        for (k, v) in &self.annotations {
            match v {
                Some(v) => next.insert(k.clone(), v.clone()),
                None => next.remove(k),
            };
        }
        fields::validate_annotations(&next)?;
        Ok(next)
    }
}

/// `DELETE /v1/sandboxes/{name}?volume=`: what happens to its volume. There's no default.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum VolumeChoice {
    /// Release it: no pod, the volume kept, its place under `max` given up.
    Keep,
    /// Delete it, volume and all.
    Delete,
}

impl std::str::FromStr for VolumeChoice {
    type Err = ValidationError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "keep" => Ok(VolumeChoice::Keep),
            "delete" => Ok(VolumeChoice::Delete),
            _ => Err(ValidationError::new("volume", "must be keep or delete")),
        }
    }
}

/// `PUT /v1/sandboxes/{name}/repos/{repo}`: a git bundle went in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RepoReceipt {
    /// The sandbox it went into.
    pub sandbox: SandboxName,
    /// Its name there: it's at `~/work/<repo>`.
    pub repo: RepoName,
    /// Whether this made the repository (`true`), or fetched into one already there.
    pub created: bool,
    /// The bundle's size, in bytes.
    pub bundle_bytes: u64,
    /// The refs the bundle carried.
    pub heads: Vec<BundleHead>,
}

/// One ref a git bundle carries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BundleHead {
    /// `refs/heads/main`, or `HEAD`.
    pub name: String,
    /// The commit it points at, in hex: 40 digits, or 64 in a SHA-256 repository.
    pub commit: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{FileContent, FileSlot};

    fn template() -> Template {
        serde_json::from_value(serde_json::json!({
            "name": "t", "capabilities": {"os": "linux", "arch": "arm64"}, "isolation": "runc", "max": 2, "start_timeout": "5m",
            "idle": {"after": "15m", "waiting_after": "15m", "release_after": "1d"}, "tasks": true,
            "files": [{"key": "seed", "required": true}, {"key": "token"}],
        }))
        .unwrap()
    }

    #[test]
    fn specs_compare_everything_but_annotations() {
        let mut a: SandboxSpec = serde_json::from_value(serde_json::json!({"template": "t", "labels": {"x": "1"}})).unwrap();
        let mut b = a.clone();
        b.annotations.insert("note".parse().unwrap(), "hi".into());
        assert!(a.same_spec(&b));
        b.ttl = Some(Limit::After(DEFAULT_TTL));
        assert!(!a.same_spec(&b), "a ttl given differs from one left out");
        a.ttl = b.ttl;
        assert!(a.same_spec(&b));
        b.files.insert("token".parse().unwrap(), FileContent(b"x".to_vec()));
        assert!(!a.same_spec(&b));
    }

    #[test]
    fn specs_are_checked_against_their_template() {
        let t = template();
        let mut s = SandboxSpec::new("t".parse().unwrap());
        assert!(s.validate_for(&t).unwrap_err().message.contains("required"));
        s.files.insert("seed".parse().unwrap(), FileContent(vec![1]));
        assert!(s.validate_for(&t).is_ok());
        s.files.insert("other".parse().unwrap(), FileContent(vec![1]));
        assert!(s.validate_for(&t).is_err());
        assert!(t.slot(&"token".parse().unwrap()).is_some_and(|s: &FileSlot| !s.required));
    }

    #[test]
    fn unknown_fields_are_refused() {
        let r = serde_json::from_value::<SandboxSpec>(serde_json::json!({"template": "t", "resources": {}}));
        assert!(r.is_err());
        assert!(serde_json::from_value::<SandboxSpec>(serde_json::json!({"template": "t", "idle": {"after": "never"}})).is_ok());
    }

    #[test]
    fn patches() {
        let mut current = Annotations::new();
        current.insert("a".parse().unwrap(), "1".into());
        let p: SandboxPatch = serde_json::from_value(serde_json::json!({"annotations": {"a": null, "b": "2"}})).unwrap();
        let next = p.apply(&current).unwrap();
        assert_eq!(next.len(), 1);
        assert_eq!(next[&"b".parse::<AnnotationKey>().unwrap()], "2");
        let p: SandboxPatch = serde_json::from_value(serde_json::json!({"annotations": {"yard.dev/x": "1"}})).unwrap();
        assert!(p.apply(&current).is_err());
    }

    #[test]
    fn idle_overrides_resolve() {
        let t = template();
        let o = IdleOverrides { after: Some(Limit::Never), ..Default::default() };
        let r = o.resolve(&t.idle);
        assert_eq!(r.after, Limit::Never);
        assert_eq!(r.release_after, t.idle.release_after);
    }
}
