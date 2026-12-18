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

    /// The API answered `status` with `body`: its `{error: {code, message}}`, or whatever came,
    /// its strings cleaned for a terminal (deckhand's refusals pass through from the sandbox).
    pub fn api(status: u16, body: &[u8]) -> Self {
        let mut raw: Option<serde_json::Value> = serde_json::from_slice(body).ok();
        if let Some(v) = raw.as_mut() {
            crate::clean::value(v);
        }
        let code = raw.as_ref().and_then(|v| v["error"]["code"].as_str()).map(str::to_string);
        let message = raw.as_ref().and_then(|v| v["error"]["message"].as_str()).map(str::to_string);
        let typed: Option<ErrorBody> = raw.clone().and_then(|v| serde_json::from_value(v).ok());
        match (code, message) {
            (Some(code), Some(message)) => Fail { message, code: Some(code), exit: exit::ERROR, api: typed.map(|b| (status, Box::new(b))) },
            // deckhand's own answers pass through the gateway as they are.
            _ => match raw {
                Some(v) if v["delivered"] == false => Fail::new(format!("the agent didn't take it: it isn't at an empty prompt ({})", not_taking(&v["reason"]))),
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

/// Why deckhand didn't type, in words: its `reason` is `{"input": …}`, a dialog's with its title.
fn not_taking(reason: &serde_json::Value) -> String {
    match reason["input"].as_str().or(reason.as_str()) {
        Some("busy") => "it's at work".into(),
        Some("dialog") => match reason["title"].as_str().filter(|t| !t.is_empty()) {
            Some(title) => format!("a dialog is open: {title}"),
            None => "a dialog is open".into(),
        },
        Some("sign_in") => "it wants a sign-in".into(),
        Some("draft") => "something is typed in its input box".into(),
        Some("unknown") => "it's starting, or shows a screen deckhand doesn't know".into(),
        Some(other) => other.into(),
        None => reason.to_string(),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_error_body_from_the_api_or_a_sandbox_is_shown_not_acted_on() {
        let evil = "\u{1b}]0;pwned\u{7}\u{1b}[2Jno";
        let harmless = |f: &Fail| !f.to_string().chars().any(|c| c.is_control());
        // Yard's own error, quoting something a sandbox said.
        let f = Fail::api(409, serde_json::json!({"error": {"code": "wrong_phase", "message": evil}}).to_string().as_bytes());
        assert!(harmless(&f) && f.message == "␛]0;pwned␇␛[2Jno" && f.is("wrong_phase"), "{f}");
        assert_eq!(f.api.as_ref().map(|(_, b)| b.error.message.as_str()), Some("␛]0;pwned␇␛[2Jno"));
        // deckhand's own answers, passed through the gateway as they are.
        let f = Fail::api(502, serde_json::json!({"error": evil}).to_string().as_bytes());
        assert!(harmless(&f) && f.message.ends_with("␛]0;pwned␇␛[2Jno"), "{f}");
        let f = Fail::api(409, serde_json::json!({"delivered": false, "reason": evil}).to_string().as_bytes());
        assert!(harmless(&f), "{f}");
        let f = Fail::api(409, serde_json::json!({"delivered": false, "reason": {"input": "dialog", "title": evil, "dismissable": false}}).to_string().as_bytes());
        assert!(harmless(&f) && f.message.ends_with("(a dialog is open: ␛]0;pwned␇␛[2Jno)"), "{f}");
    }

    #[test]
    fn why_the_agent_didnt_take_it_is_in_words() {
        let refused =
            |reason: serde_json::Value| Fail::api(409, serde_json::json!({"delivered": false, "reason": reason, "screen": ["Not logged in"]}).to_string().as_bytes()).to_string();
        assert_eq!(refused(serde_json::json!({"input": "sign_in"})), "the agent didn't take it: it isn't at an empty prompt (it wants a sign-in)");
        assert_eq!(refused(serde_json::json!({"input": "busy"})), "the agent didn't take it: it isn't at an empty prompt (it's at work)");
        assert_eq!(
            refused(serde_json::json!({"input": "dialog", "title": "Do you trust the files in this folder?", "dismissable": false})),
            "the agent didn't take it: it isn't at an empty prompt (a dialog is open: Do you trust the files in this folder?)"
        );
        assert!(refused(serde_json::json!({"input": "unknown"})).ends_with("(it's starting, or shows a screen deckhand doesn't know)"));
        assert!(refused(serde_json::json!({"input": "something_new"})).ends_with("(something_new)"));
    }
}
