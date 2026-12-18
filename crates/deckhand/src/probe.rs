//! A template's idle probes: programs in the pod that say whether they're busy.
//!
//! A probe is a port and a path, asked at `127.0.0.1` with one plain HTTP/1.1 `GET`: no host, no
//! scheme, no redirect followed, a short time limit, and a small cap on the answer. A template
//! can't make deckhand call anything outside its pod. The answer is
//! `{"busy": bool, "reason"?: string, "last_activity"?: RFC 3339}`; anything else, or nothing
//! in time, counts as busy.

use std::time::Duration;

use serde::Deserialize;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// The longest a probe is waited for, connect to last byte.
const LIMIT: Duration = Duration::from_secs(2);
/// The most of an answer read, head and body.
const ANSWER_LIMIT: usize = 8 * 1024;

#[derive(Debug, Clone, PartialEq)]
pub struct Probe {
    pub port: u16,
    pub path: String,
}

#[derive(Debug, Deserialize)]
pub struct Said {
    pub busy: bool,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub last_activity: Option<jiff::Timestamp>,
}

impl Probe {
    /// `PORT/PATH`, as the controller sends a template's probe.
    pub fn parse(s: &str) -> Option<Probe> {
        let slash = s.find('/')?;
        let port: u16 = s[..slash].parse().ok().filter(|p| *p != 0)?;
        let path = &s[slash..];
        let ok = path.len() <= 256 && path.bytes().all(|b| b.is_ascii_graphic());
        ok.then(|| Probe { port, path: path.into() })
    }

    pub async fn ask(self) -> Result<Said, String> {
        tokio::time::timeout(LIMIT, self.ask_unbounded()).await.unwrap_or_else(|_| Err(format!("no answer within {}s", LIMIT.as_secs())))
    }

    async fn ask_unbounded(&self) -> Result<Said, String> {
        let mut s = tokio::net::TcpStream::connect(("127.0.0.1", self.port)).await.map_err(|e| e.to_string())?;
        let req = format!("GET {} HTTP/1.1\r\nHost: localhost\r\nAccept: application/json\r\nConnection: close\r\n\r\n", self.path);
        s.write_all(req.as_bytes()).await.map_err(|e| e.to_string())?;
        let mut buf = Vec::new();
        let mut chunk = [0u8; 2048];
        loop {
            let n = s.read(&mut chunk).await.map_err(|e| e.to_string())?;
            if n == 0 {
                break;
            }
            if buf.len() + n > ANSWER_LIMIT {
                return Err(format!("its answer is over {ANSWER_LIMIT} bytes"));
            }
            buf.extend_from_slice(&chunk[..n]);
        }
        parse(&buf)
    }
}

/// The answer's status and body. Only `200` is an answer; a redirect isn't followed.
fn parse(buf: &[u8]) -> Result<Said, String> {
    let end = buf.windows(4).position(|w| w == b"\r\n\r\n").ok_or("no HTTP answer")?;
    let head = String::from_utf8_lossy(&buf[..end]);
    let status = head.lines().next().and_then(|l| l.split_whitespace().nth(1)).ok_or("no status line")?;
    if status != "200" {
        return Err(format!("it answered {status}"));
    }
    let chunked = head.lines().any(|l| l.to_ascii_lowercase().starts_with("transfer-encoding:") && l.to_ascii_lowercase().contains("chunked"));
    let body = &buf[end + 4..];
    let body = if chunked { dechunk(body).ok_or("a broken chunked body")? } else { body.to_vec() };
    serde_json::from_slice(&body).map_err(|e| format!("its answer isn't one: {e}"))
}

fn dechunk(mut b: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let line_end = b.windows(2).position(|w| w == b"\r\n")?;
        let size = usize::from_str_radix(std::str::from_utf8(&b[..line_end]).ok()?.split(';').next()?.trim(), 16).ok()?;
        b = &b[line_end + 2..];
        if size == 0 {
            return Some(out);
        }
        out.extend_from_slice(b.get(..size)?);
        b = b.get(size + 2..)?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_probe_is_a_port_and_a_path_in_the_pod() {
        assert_eq!(Probe::parse("7400/idle"), Some(Probe { port: 7400, path: "/idle".into() }));
        for bad in ["", "7400", "0/x", "99999/x", "x/y", "7400/a b", "evil.example:80/x", "http://x/y"] {
            assert_eq!(Probe::parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn only_a_200_with_the_shape_is_an_answer() {
        let ok = parse(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\r\n{\"busy\": true, \"reason\": \"indexing\"}").unwrap();
        assert!(ok.busy && ok.reason.as_deref() == Some("indexing"));
        let chunked = parse(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nf\r\n{\"busy\": false}\r\n0\r\n\r\n").unwrap();
        assert!(!chunked.busy);
        assert!(parse(b"HTTP/1.1 302 Found\r\nLocation: http://elsewhere/\r\n\r\n").is_err());
        assert!(parse(b"HTTP/1.1 200 OK\r\n\r\nnot json").is_err());
        assert!(parse(b"garbage").is_err());
    }

    #[tokio::test]
    async fn one_that_doesnt_answer_in_time_is_an_error() {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        let _held = tokio::spawn(async move {
            let (_s, _) = l.accept().await.unwrap();
            tokio::time::sleep(Duration::from_secs(10)).await;
        });
        let started = std::time::Instant::now();
        assert!(Probe { port, path: "/".into() }.ask().await.is_err());
        assert!(started.elapsed() < Duration::from_secs(4));
    }
}
