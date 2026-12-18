//! The types of Yard's public API (v0), shared by its server, the `yard` CLI and other clients:
//! every request, answer, phase, event and error, the checks a client and a server both make on
//! them, and the route table the OpenAPI document (`openapi.json`) is generated from.
//!
//! Values of the name and duration types are valid by construction: they check their rules when
//! they're parsed, deserialized or made. Rules that span fields (limits on labels, annotations,
//! environment and files) are `validate` functions, and the rules a template sets are
//! `validate_for`.
//!
//! The controller and `yard-fake` both answer with these types, through `yard-server`, so a
//! client that sends what they take is sending what either will accept. The words they use
//! (sandbox, template, tenant, phase, reason, generation, revision, cursor, task, bundle) are
//! explained in the repository's `docs/concepts.md`, and the API with examples in `docs/api.md`.
//!
//! `openapi.json`, beside this crate's `Cargo.toml`, is generated from [`api::routes`] and these
//! types' schemas by [`api::openapi`]. A test fails when the checked-in copy is out of date;
//! `UPDATE_OPENAPI=1 cargo test -p yard-types --test openapi` writes it again.

#![warn(missing_docs)]

pub mod api;
mod error;
mod event;
mod fields;
mod logs;
mod names;
mod sandbox;
mod task;
mod template;
pub mod time;

pub use error::{ErrorBody, ErrorCode, ErrorDetail, ValidationError};
pub use event::{Event, EventPage, MAX_WAIT_SECS, MIN_EVENT_RETENTION_SECS, SandboxEvent, SandboxEventType, Scope, TaskEvent, parse_if_match, parse_wait};
pub use fields::{
    Annotations, Env, FileContent, Files, LabelSelector, Labels, MAX_ANNOTATION_BYTES, MAX_ANNOTATIONS_TOTAL_BYTES, MAX_ENV, MAX_ENV_TOTAL_BYTES, MAX_ENV_VALUE_BYTES,
    MAX_FILES_TOTAL_BYTES, MAX_LABELS, MAX_PROMPT_BYTES, files_total_bytes, is_reserved_env, validate_annotations, validate_env, validate_files_size, validate_labels,
};
pub use logs::{DEFAULT_TAIL, EgressDecision, EgressList, EgressVerdict, LogContainer, LogLines, MAX_LOG_BYTES, MAX_TAIL, parse_tail};
pub use names::{AgentName, AnnotationKey, Cursor, EnvName, FileKey, GitRef, LabelKey, LabelValue, QualifiedName, RepoName, Revision, SandboxName, TaskId, TemplateName};
pub use sandbox::{BundleHead, DEFAULT_TTL, FileStatus, IdleOverrides, Phase, RepoReceipt, Sandbox, SandboxList, SandboxPatch, SandboxSpec, VolumeChoice, VolumeState, reasons};
pub use task::{TASK_RETENTION, Task, TaskList, TaskPhase, TaskSpec, task_reasons};
pub use template::{Capabilities, DEFAULT_START_TIMEOUT, FileSlot, IdleProbe, Isolation, MAX_IGNORED_CLIENTS, MAX_PROBES, Template, TemplateIdle, TemplateList};
pub use time::{Duration, Limit, Time};
