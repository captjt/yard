//! A thin HTTP client for the API. Every answer the suite reads as a sandbox, task or error is
//! parsed by `yard-types`, so an answer that doesn't fit the types fails the case.

use serde_json::Value;
use yard_types::{ErrorBody, ErrorCode, Sandbox, Task};

/// The API, as one token.
#[derive(Clone)]
pub struct Api {
    pub(crate) http: reqwest::Client,
    pub(crate) base: String,
    pub(crate) token: Option<String>,
}

pub enum Body {
    None,
    Json(Value),
    Bytes(Vec<u8>),
}

/// An answer.
#[derive(Debug, Clone)]
pub struct Resp {
    pub status: u16,
    pub bytes: Vec<u8>,
    pub what: String,
    /// `Allow`, when the answer has one.
    pub allow: Option<String>,
}

impl Api {
    pub async fn call(&self, method: &str, path: &str, body: Body, headers: &[(&str, &str)]) -> Result<Resp, String> {
        let method = reqwest::Method::from_bytes(method.as_bytes()).map_err(|e| e.to_string())?;
        let mut req = self.http.request(method.clone(), format!("{}{path}", self.base));
        if let Some(t) = &self.token {
            req = req.header("authorization", format!("Bearer {t}"));
        }
        for (k, v) in headers {
            req = req.header(*k, *v);
        }
        req = match body {
            Body::None => req,
            Body::Json(v) => req.header("content-type", "application/json").body(v.to_string()),
            Body::Bytes(b) => req.header("content-type", "application/octet-stream").body(b),
        };
        let what = format!("{method} {path}");
        let r = req.send().await.map_err(|e| format!("{what}: {e}"))?;
        let status = r.status().as_u16();
        let allow = r.headers().get("allow").and_then(|v| v.to_str().ok()).map(String::from);
        let bytes = r.bytes().await.map_err(|e| format!("{what}: {e}"))?.to_vec();
        Ok(Resp { status, bytes, what, allow })
    }

    pub async fn get(&self, path: &str) -> Result<Resp, String> {
        self.call("GET", path, Body::None, &[]).await
    }

    pub async fn put(&self, path: &str, body: Value) -> Result<Resp, String> {
        self.call("PUT", path, Body::Json(body), &[]).await
    }

    pub async fn post(&self, path: &str) -> Result<Resp, String> {
        self.call("POST", path, Body::None, &[]).await
    }

    pub async fn delete(&self, path: &str) -> Result<Resp, String> {
        self.call("DELETE", path, Body::None, &[]).await
    }
}

impl Resp {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.bytes[..self.bytes.len().min(600)]).into_owned()
    }

    pub fn json(&self) -> Result<Value, String> {
        serde_json::from_slice(&self.bytes).map_err(|e| format!("{}: the answer isn't JSON ({e}): {}", self.what, self.text()))
    }

    /// The answer, if its status is `status`.
    pub fn expect(self, status: u16) -> Result<Self, String> {
        if self.status == status { Ok(self) } else { Err(format!("{}: got {}, want {status}: {}", self.what, self.status, self.text())) }
    }

    pub fn sandbox(&self) -> Result<Sandbox, String> {
        serde_json::from_slice(&self.bytes).map_err(|e| format!("{}: not a sandbox ({e}): {}", self.what, self.text()))
    }

    pub fn task(&self) -> Result<Task, String> {
        serde_json::from_slice(&self.bytes).map_err(|e| format!("{}: not a task ({e}): {}", self.what, self.text()))
    }

    pub fn error(&self) -> Result<ErrorBody, String> {
        serde_json::from_slice(&self.bytes).map_err(|e| format!("{}: not an error ({e}): {}", self.what, self.text()))
    }

    /// Whether the answer is one of Yard's errors (rather than something a sandbox said).
    pub fn is_yard_error(&self) -> bool {
        self.error().is_ok_and(|e| e.error.code != ErrorCode::Unknown)
    }

    /// The error, if its status is `status` and its code `code`, and the status is the code's.
    pub fn expect_error(&self, status: u16, code: ErrorCode) -> Result<ErrorBody, String> {
        if self.status != status {
            return Err(format!("{}: got {}, want {status} {code}: {}", self.what, self.status, self.text()));
        }
        let e = self.error()?;
        if e.error.code != code {
            return Err(format!("{}: got code {}, want {code}: {}", self.what, e.error.code, e.error.message));
        }
        if code.status() != status {
            return Err(format!("{}: {code} is answered with {}, not {status}", self.what, code.status()));
        }
        if e.error.message.is_empty() {
            return Err(format!("{}: the error has no message", self.what));
        }
        Ok(e)
    }
}
