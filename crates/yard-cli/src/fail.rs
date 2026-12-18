//! What can go wrong, and the exit code each ends with.

use std::fmt;

use yard_types::ErrorBody;

/// The exit codes, as `yard --help` lists them.
pub mod exit {
    /// It did what was asked; a task or a sandbox waited for ended well.
    pub const OK: i32 = 0;
    /// An error: the API refused, it couldn't be reached, or a local step (git, a file) failed.
    pub const ERROR: i32 = 1;
    /// The command line itself was wrong.
    pub const USAGE: i32 = 2;
    /// What was waited for failed: a task `failed`, or a sandbox `failed` while `up` waited.
    pub const FAILED: i32 = 3;
    /// The task was canceled.
    pub const CANCELED: i32 = 4;
    /// It gave up waiting: `--timeout` passed, or the API stopped answering for too long. What
    /// it waited for carries on.
    pub const GAVE_UP: i32 = 5;
    /// Ctrl-C. What it waited for carries on.
    pub const INTERRUPTED: i32 = 130;
}

/// An error to show as `yard: <message> (<code>)`, and the code to exit with.
#[derive(Debug)]
pub struct Fail {
    pub message: String,
    /// The API's error code, when the API answered with one.
    pub code: Option<String>,
    pub exit: i32,
    /// The API's HTTP status and error body, when it answered with an error.
    pub api: Option<(u16, Box<ErrorBody>)>,
}

pub type R<T> = Result<T, Fail>;

impl Fail {
    pub fn new(message: impl Into<String>) -> Self {
        Fail { message: message.into(), code: None, exit: exit::ERROR, api: None }
    }

    pub fn exit(mut self, code: i32) -> Self {
        self.exit = code;
        self
    }

    /// The API answered `status` with `body`: its `{error: {code, message}}`, or whatever came.
    pub fn api(status: u16, body: &[u8]) -> Self {
        let raw: Option<serde_json::Value> = serde_json::from_slice(body).ok();
        let code = raw.as_ref().and_then(|v| v["error"]["code"].as_str()).map(str::to_string);
        let message = raw.as_ref().and_then(|v| v["error"]["message"].as_str()).map(str::to_string);
        let typed: Option<ErrorBody> = serde_json::from_slice(body).ok();
        match (code, message) {
            (Some(code), Some(message)) => Fail { message, code: Some(code), exit: exit::ERROR, api: typed.map(|b| (status, Box::new(b))) },
            // deckhand's own answers pass through the gateway as they are.
            _ => match raw {
                Some(v) if v["delivered"] == false => Fail::new(format!("the agent didn't take it: it isn't at an empty prompt ({})", v["reason"])),
                Some(v) if v["error"].is_string() => Fail::new(format!("the sandbox answered {status}: {}", v["error"].as_str().unwrap_or_default())),
                _ => Fail::new(format!("the API answered {status} without an error Yard would give: is the address right?")),
            },
        }
    }

    /// The API's error code, if it gave this one.
    pub fn is(&self, code: &str) -> bool {
        self.code.as_deref() == Some(code)
    }

    pub fn status(&self) -> Option<u16> {
        self.api.as_ref().map(|(s, _)| *s)
    }
}

impl fmt::Display for Fail {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.code {
            Some(code) => write!(f, "{} ({code})", self.message),
            None => f.write_str(&self.message),
        }
    }
}

impl From<std::io::Error> for Fail {
    fn from(e: std::io::Error) -> Self {
        Fail::new(e.to_string())
    }
}
