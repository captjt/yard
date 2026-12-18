//! The API client: every request carries the token in its `Authorization` header and nowhere
//! else, redirects aren't followed (a token mustn't go where it wasn't sent), and an error answer
//! becomes a [`Fail`] with the API's own code and message. `--verbose` shows each request's
//! method, address and answer, never a header. Every string in an answer is cleaned for a
//! terminal as it arrives ([`crate::clean`]); its bytes are kept as they came, for `-o json`.

use std::time::{Duration, Instant};

use bytes::Bytes;
use reqwest::{Method, RequestBuilder, Response, header};
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::{
    clean,
    conn::{Target, Token},
    fail::{Fail, R},
};

pub struct Api {
    base: String,
    token: Token,
    token_from: String,
    http: reqwest::Client,
    verbose: bool,
}

/// A JSON answer: its status, its value (its strings cleaned for a terminal), and its bytes as
/// they came (for `-o json`).
pub struct Got<T> {
    pub status: u16,
    pub value: T,
    pub raw: Bytes,
}

impl Api {
    pub fn new(target: Target, verbose: bool) -> R<Api> {
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(concat!("yard/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(Duration::from_secs(10))
            .build()
            .map_err(|e| Fail::new(format!("can't make an HTTP client: {e}")))?;
        Ok(Api { base: target.api, token: target.token, token_from: target.from, http, verbose })
    }

    pub fn base(&self) -> &str {
        &self.base
    }

    /// The token's header, for a request built elsewhere (the proxy's).
    pub fn authorization(&self) -> R<header::HeaderValue> {
        self.token.header()
    }

    pub fn client(&self) -> &reqwest::Client {
        &self.http
    }

    /// A request to `path` (starting with `/`), with the token.
    pub fn request(&self, method: Method, path: &str) -> RequestBuilder {
        let rb = self.http.request(method, format!("{}{path}", self.base));
        match self.token.header() {
            Ok(h) => rb.header(header::AUTHORIZATION, h),
            Err(_) => rb,
        }
    }

    pub fn get(&self, path: &str) -> RequestBuilder {
        self.request(Method::GET, path)
    }

    /// Sends it. An answer of 400 or more is a [`Fail`] carrying the API's error.
    pub async fn send(&self, rb: RequestBuilder) -> R<Response> {
        let req = rb.build().map_err(|e| Fail::new(format!("can't make the request: {}", root(&e))))?;
        let (method, url) = (req.method().clone(), req.url().clone());
        let t0 = Instant::now();
        if self.verbose {
            eprintln!("> {method} {url}");
        }
        let resp = self.http.execute(req).await.map_err(|e| unreachable(&self.base, &e))?;
        let status = resp.status().as_u16();
        if self.verbose {
            eprintln!("< {status} {} {} ({} ms)", method, url.path(), t0.elapsed().as_millis());
        }
        if status >= 400 {
            let body = resp.bytes().await.unwrap_or_default();
            let mut f = Fail::api(status, &body);
            if f.is("unauthenticated") {
                f.message = format!("{}. The token sent came from {}", f.message.trim_end_matches('.'), self.token_from);
            }
            return Err(f);
        }
        if (300..400).contains(&status) {
            return Err(Fail::new(format!("the API answered {status}, a redirect: yard doesn't follow one with a token. Give the address it means")));
        }
        Ok(resp)
    }

    /// Sends it and reads a JSON answer.
    pub async fn json<T: DeserializeOwned>(&self, rb: RequestBuilder) -> R<Got<T>> {
        let resp = self.send(rb).await?;
        let status = resp.status().as_u16();
        let raw = resp.bytes().await.map_err(|e| unreachable(&self.base, &e))?;
        let mut v: Value = serde_json::from_slice(&raw).map_err(unexpected)?;
        clean::value(&mut v);
        let value = serde_json::from_value(v).map_err(unexpected)?;
        Ok(Got { status, value, raw })
    }
}

/// An answer's value with its strings as they came, control characters and all: only for what
/// asked for that (`yard logs --raw`).
pub fn as_sent<T: DeserializeOwned>(raw: &[u8]) -> R<T> {
    serde_json::from_slice(raw).map_err(unexpected)
}

fn unexpected(e: serde_json::Error) -> Fail {
    // serde quotes what it didn't expect, and that came from the answer.
    Fail::new(format!("the API's answer isn't what this yard expects ({}): is yard older than the API?", clean::line(&e.to_string())))
}

/// The innermost cause, which says what actually happened (`Connection refused`).
pub fn root(e: &(dyn std::error::Error + 'static)) -> String {
    let mut cur = e;
    while let Some(next) = cur.source() {
        cur = next;
    }
    cur.to_string()
}

fn unreachable(base: &str, e: &reqwest::Error) -> Fail {
    let what = if e.is_timeout() { "it timed out".to_string() } else { root(e) };
    Fail::new(format!("can't reach the API at {base}: {what}"))
}
