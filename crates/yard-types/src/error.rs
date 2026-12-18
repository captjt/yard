//! Errors: what a check finds wrong, and the one shape every error answer has on the wire.

use std::fmt;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{Sandbox, Task};

/// What a check found wrong with a value, naming the field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidationError {
    /// The field, as a path from the body's top: `labels`, `create.env`, `files.token`.
    pub field: String,
    /// What's wrong with it, for people.
    pub message: String,
    /// Too big rather than malformed: answered 413, not 400.
    pub too_large: bool,
}

impl ValidationError {
    /// A malformed value, or one that breaks a rule: answered 400.
    pub fn new(field: impl Into<String>, message: impl Into<String>) -> Self {
        Self { field: field.into(), message: message.into(), too_large: false }
    }

    /// A value over a size limit: answered 413.
    pub fn too_large(field: impl Into<String>, message: impl Into<String>) -> Self {
        Self { too_large: true, ..Self::new(field, message) }
    }

    /// The same problem, found inside `outer` (`labels` becomes `create.labels`).
    pub fn within(mut self, outer: &str) -> Self {
        self.field = format!("{outer}.{}", self.field);
        self
    }

    /// The error code a server answers it with.
    pub fn code(&self) -> ErrorCode {
        if self.too_large { ErrorCode::TooLarge } else { ErrorCode::InvalidRequest }
    }
}

impl fmt::Display for ValidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}", self.field, self.message)
    }
}

impl std::error::Error for ValidationError {}

/// What went wrong, in a word a client can rely on. Each has one HTTP status.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ErrorCode {
    /// 400: the request is malformed, or a value breaks a rule. The message says which.
    InvalidRequest,
    /// 400: no template by that name.
    UnknownTemplate,
    /// 401: no token, or not one Yard knows.
    Unauthenticated,
    /// 403: the token lacks the scope the route needs.
    Forbidden,
    /// 403: the tenant isn't allowed that template.
    TemplateNotAllowed,
    /// 404: no such sandbox, task, template or route (for this token's tenant).
    NotFound,
    /// 405: the route doesn't take that method. `Allow` lists the ones it takes.
    MethodNotAllowed,
    /// 409: something by that name is there with a different spec. The answer carries it as it is.
    SpecMismatch,
    /// 409: the action can't be taken in the sandbox's (or task's) phase. The answer carries it.
    WrongPhase,
    /// 409: the sandbox's template has `tasks: false`.
    TasksDisabled,
    /// 409: the task names a repository that hasn't been put in its sandbox.
    UnknownRepo,
    /// 409: the task has no repository, so it has no branch to bundle.
    NoBranch,
    /// 410: the cursor is from before the oldest event kept, or from before a restart. List again.
    CursorExpired,
    /// 412: `If-Match` names a revision the sandbox has moved on from. The answer carries it.
    RevisionMismatch,
    /// 413: the body, or the sandbox's files together, are too big.
    TooLarge,
    /// 428: the change needs `If-Match` with the revision it was based on.
    RevisionRequired,
    /// 500: Yard's own fault.
    Internal,
    /// 503: Yard can't answer now. Try again.
    Unavailable,
    /// 504: the gateway held a connection for a sandbox that didn't become ready in time.
    WakeTimeout,
    /// A code this version of the types doesn't know.
    #[serde(other)]
    Unknown,
}

impl ErrorCode {
    /// The HTTP status it's answered with. A code this version doesn't know counts as 500.
    pub fn status(self) -> u16 {
        use ErrorCode::*;
        match self {
            InvalidRequest | UnknownTemplate => 400,
            Unauthenticated => 401,
            Forbidden | TemplateNotAllowed => 403,
            NotFound => 404,
            MethodNotAllowed => 405,
            SpecMismatch | WrongPhase | TasksDisabled | UnknownRepo | NoBranch => 409,
            CursorExpired => 410,
            RevisionMismatch => 412,
            TooLarge => 413,
            RevisionRequired => 428,
            Internal | Unknown => 500,
            Unavailable => 503,
            WakeTimeout => 504,
        }
    }

    /// Its name on the wire, in snake case: `wrong_phase`.
    pub fn as_str(self) -> &'static str {
        use ErrorCode::*;
        match self {
            InvalidRequest => "invalid_request",
            UnknownTemplate => "unknown_template",
            Unauthenticated => "unauthenticated",
            Forbidden => "forbidden",
            TemplateNotAllowed => "template_not_allowed",
            NotFound => "not_found",
            MethodNotAllowed => "method_not_allowed",
            SpecMismatch => "spec_mismatch",
            WrongPhase => "wrong_phase",
            TasksDisabled => "tasks_disabled",
            UnknownRepo => "unknown_repo",
            NoBranch => "no_branch",
            CursorExpired => "cursor_expired",
            RevisionMismatch => "revision_mismatch",
            TooLarge => "too_large",
            RevisionRequired => "revision_required",
            Internal => "internal",
            Unavailable => "unavailable",
            WakeTimeout => "wake_timeout",
            Unknown => "unknown",
        }
    }
}

impl fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Every error answer: `{error: {code, message}}`. A 409 or 412 about a sandbox or a task also
/// carries it as it is now, so a client needn't read it again.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ErrorBody {
    /// What went wrong.
    pub error: ErrorDetail,
    /// The sandbox as it is now, with most 409s and 412s about one (`spec_mismatch`,
    /// `wrong_phase`, `revision_mismatch`, `tasks_disabled`, `unknown_repo`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<Box<Sandbox>>,
    /// The task as it is now, with a 409 about one (`spec_mismatch`, `wrong_phase`,
    /// `no_branch`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<Box<Task>>,
}

/// An error's code and message.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ErrorDetail {
    /// What went wrong, in a word a client can rely on.
    pub code: ErrorCode,
    /// For people: what went wrong, and what to do about it.
    pub message: String,
}

impl ErrorBody {
    /// An error answer with a code and a message, carrying nothing else.
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self { error: ErrorDetail { code, message: message.into() }, sandbox: None, task: None }
    }

    /// The same, carrying the sandbox as it is now.
    pub fn with_sandbox(mut self, s: Sandbox) -> Self {
        self.sandbox = Some(Box::new(s));
        self
    }

    /// The same, carrying the task as it is now.
    pub fn with_task(mut self, t: Task) -> Self {
        self.task = Some(Box::new(t));
        self
    }
}

impl From<ValidationError> for ErrorBody {
    fn from(e: ValidationError) -> Self {
        ErrorBody::new(e.code(), e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_round_trip_and_unknown_ones_are_kept_apart() {
        let b = ErrorBody::new(ErrorCode::SpecMismatch, "differs");
        let v = serde_json::to_value(&b).unwrap();
        assert_eq!(v, serde_json::json!({"error": {"code": "spec_mismatch", "message": "differs"}}));
        let back: ErrorBody = serde_json::from_value(serde_json::json!({"error": {"code": "something_new", "message": "?"}})).unwrap();
        assert_eq!(back.error.code, ErrorCode::Unknown);
        assert_eq!(ErrorCode::RevisionRequired.status(), 428);
        assert_eq!(serde_json::to_value(ErrorCode::WakeTimeout).unwrap(), ErrorCode::WakeTimeout.as_str());
    }
}
