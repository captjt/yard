//! The gateway: one address for every sandbox, by path, and it wakes paused ones.
//!
//!   /s/<name>/api/…        that sandbox's Rex (control and data, WebSocket upgrades included)
//!   /s/<name>/deckhand/…   that sandbox's deckhand
//!
//! The rex CLI keeps a path prefix in a server address (`rex -S http://gw/s/sb1`), so one port
//! reaches every sandbox. The prefix is dropped on the way in, as Rex serves `/api/…`.
//!
//! Waking: a connection to a paused sandbox's Rex, or a POST/PUT to its deckhand (a task), sets
//! `operatingMode: Running` and holds the request until Rex answers, then carries on as if it
//! had been running. Reads of a paused deckhand (agents, screen) don't wake it; they answer 503
//! with `{"paused": true}`, so a dashboard polling status doesn't keep sandboxes awake.
//! `yard.dev/wake-on-connect: "false"` on a sandbox turns waking off.
//!
//! In steady state it only resolves the sandbox's DNS name; the Kubernetes API is asked only
//! when that fails.

use std::net::SocketAddr;
use std::time::{Duration, Instant};

use bytes::Bytes;
use http::{HeaderValue, Method, StatusCode, header};
use http_body_util::{BodyExt, Full, combinators::BoxBody};
use hyper::body::Incoming;
use hyper::{Request, Response};
use hyper_util::rt::TokioIo;
use serde_json::json;
use tokio::net::TcpStream;

use crate::sandbox::{DECKHAND_PORT, REX_PORT, Sandboxes};
use crate::{env, log, parse_duration};

type Body = BoxBody<Bytes, hyper::Error>;

#[derive(Clone)]
struct Gw {
    sandboxes: Sandboxes,
    wake_timeout: Duration,
}

pub async fn run(sandboxes: Sandboxes) -> anyhow::Result<()> {
    let listen = env("YARD_GW_LISTEN", "0.0.0.0:8080");
    let wake_timeout = parse_duration(&env("YARD_WAKE_TIMEOUT", "120s")).unwrap_or(Duration::from_secs(120));
    let gw = Gw { sandboxes, wake_timeout };
    let listener = tokio::net::TcpListener::bind(&listen).await?;
    log("gateway listening", json!({ "addr": listen, "namespace": gw.sandboxes.namespace }));
    let stop = crate::shutdown_signal();
    tokio::pin!(stop);
    loop {
        let (sock, peer) = tokio::select! {
            a = listener.accept() => a?,
            _ = &mut stop => return Ok(()),
        };
        let gw = gw.clone();
        tokio::spawn(async move {
            let svc = hyper::service::service_fn(move |req| {
                let gw = gw.clone();
                async move { Ok::<_, std::convert::Infallible>(gw.handle(req, peer).await) }
            });
            let conn = hyper::server::conn::http1::Builder::new().serve_connection(TokioIo::new(sock), svc).with_upgrades();
            if let Err(e) = conn.await
                && !e.is_incomplete_message()
            {
                log("client connection error", json!({ "peer": peer, "error": e.to_string() }));
            }
        });
    }
}

/// Which sandbox, which of its services, and the path to send it.
#[derive(Debug, PartialEq)]
struct Route {
    sandbox: String,
    port: u16,
    path: String,
}

fn route(path_and_query: &str) -> Option<Route> {
    let rest = path_and_query.strip_prefix("/s/")?;
    let (name, rest) = rest.split_once('/')?;
    let valid = !name.is_empty()
        && name.len() <= 63
        && name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        && !name.starts_with('-')
        && !name.ends_with('-');
    if !valid {
        return None;
    }
    let rest = format!("/{rest}");
    if rest.starts_with("/api/") {
        return Some(Route { sandbox: name.into(), port: REX_PORT, path: rest });
    }
    let deck = rest.strip_prefix("/deckhand")?;
    if deck.starts_with('/') {
        return Some(Route { sandbox: name.into(), port: DECKHAND_PORT, path: deck.into() });
    }
    None
}

fn text(status: StatusCode, body: String) -> Response<Body> {
    let mut r = Response::new(Full::new(Bytes::from(body)).map_err(|never| match never {}).boxed());
    *r.status_mut() = status;
    r
}

fn json_reply(status: StatusCode, v: serde_json::Value) -> Response<Body> {
    let mut r = text(status, format!("{v}\n"));
    r.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json"));
    r
}

fn is_upgrade(req: &Request<Incoming>) -> bool {
    req.headers().get(header::CONNECTION).and_then(|v| v.to_str().ok()).is_some_and(|v| v.to_ascii_lowercase().contains("upgrade"))
        && req.headers().contains_key(header::UPGRADE)
}

const HOP_BY_HOP: &[&str] = &["connection", "keep-alive", "proxy-connection", "te", "trailer", "transfer-encoding", "upgrade"];

impl Gw {
    async fn handle(&self, mut req: Request<Incoming>, peer: SocketAddr) -> Response<Body> {
        let pq = req.uri().path_and_query().map(|p| p.as_str().to_string()).unwrap_or_default();
        if pq == "/healthz" {
            return text(StatusCode::OK, "ok\n".into());
        }
        let Some(r) = route(&pq) else {
            return text(StatusCode::NOT_FOUND, "no such route\n".into());
        };
        // Reads of a paused deckhand answer "paused" instead of waking it.
        let wakes = r.port == REX_PORT || matches!(*req.method(), Method::POST | Method::PUT);
        let stream = match self.upstream(&r, wakes).await {
            Ok(s) => s,
            Err(resp) => return resp,
        };
        let upgrade = is_upgrade(&req);
        let client_upgrade = upgrade.then(|| hyper::upgrade::on(&mut req));
        let started = Instant::now();
        let (mut sender, conn) = match hyper::client::conn::http1::handshake::<_, Incoming>(TokioIo::new(stream)).await {
            Ok(x) => x,
            Err(e) => return text(StatusCode::BAD_GATEWAY, format!("{}: {e}\n", r.sandbox)),
        };
        tokio::spawn(async move {
            let _ = conn.with_upgrades().await;
        });

        let (mut parts, body) = req.into_parts();
        parts.uri = match r.path.parse() {
            Ok(u) => u,
            Err(_) => return text(StatusCode::BAD_REQUEST, "bad path\n".into()),
        };
        if !upgrade {
            for h in HOP_BY_HOP {
                parts.headers.remove(*h);
            }
        }
        parts.headers.insert("x-forwarded-for", HeaderValue::from_str(&peer.ip().to_string()).unwrap_or(HeaderValue::from_static("unknown")));
        let mut resp = match sender.send_request(Request::from_parts(parts, body)).await {
            Ok(r) => r,
            Err(e) => return text(StatusCode::BAD_GATEWAY, format!("{}: {e}\n", r.sandbox)),
        };

        if resp.status() == StatusCode::SWITCHING_PROTOCOLS {
            let upstream_upgrade = hyper::upgrade::on(&mut resp);
            let (sandbox, path) = (r.sandbox.clone(), r.path.clone());
            tokio::spawn(async move {
                let Some(client_upgrade) = client_upgrade else { return };
                let (c, u) = tokio::join!(client_upgrade, upstream_upgrade);
                let (Ok(c), Ok(u)) = (c, u) else { return };
                log("connection open", json!({ "sandbox": sandbox, "path": path, "peer": peer }));
                let (mut c, mut u) = (TokioIo::new(c), TokioIo::new(u));
                let (up, down) = tokio::io::copy_bidirectional(&mut c, &mut u).await.unwrap_or((0, 0));
                log("connection closed", json!({ "sandbox": sandbox, "path": path, "secs": started.elapsed().as_secs(), "bytes_in": up, "bytes_out": down }));
            });
            let (parts, _) = resp.into_parts();
            return Response::from_parts(parts, http_body_util::Empty::new().map_err(|never| match never {}).boxed());
        }
        let (mut parts, body) = resp.into_parts();
        for h in HOP_BY_HOP {
            parts.headers.remove(*h);
        }
        Response::from_parts(parts, body.boxed())
    }

    /// Where to send the request: the sandbox's DNS name when it answers, otherwise ask the
    /// Kubernetes API why not, and wake the sandbox if that's allowed.
    async fn upstream(&self, r: &Route, wakes: bool) -> Result<TcpStream, Response<Body>> {
        let host = self.sandboxes.host(&r.sandbox);
        if let Ok(Ok(s)) = tokio::time::timeout(Duration::from_secs(3), TcpStream::connect((host.as_str(), r.port))).await {
            return Ok(s);
        }
        let addr = self.why_not(r, wakes).await?;
        TcpStream::connect(addr).await.map_err(|e| text(StatusCode::BAD_GATEWAY, format!("{}: {e}\n", r.sandbox)))
    }

    /// The sandbox didn't answer at its DNS name: not found, paused (wake it if allowed), or
    /// still starting (wait for it).
    async fn why_not(&self, r: &Route, wakes: bool) -> Result<SocketAddr, Response<Body>> {
        let sb = match self.sandboxes.get(&r.sandbox).await {
            Ok(Some(sb)) => sb,
            Ok(None) => return Err(text(StatusCode::NOT_FOUND, format!("no sandbox {}\n", r.sandbox))),
            Err(e) => return Err(text(StatusCode::BAD_GATEWAY, format!("{e:#}\n"))),
        };
        if !sb.running {
            if !wakes || sb.annotation("yard.dev/wake-on-connect") == Some("false") {
                return Err(json_reply(StatusCode::SERVICE_UNAVAILABLE, json!({ "paused": true, "sandbox": r.sandbox })));
            }
            let start = Instant::now();
            let annotations = json!({ "yard.dev/woken-at": jiff::Timestamp::now().to_string(), "yard.dev/paused-by": null, "yard.dev/paused-at": null, "yard.dev/idle-for": null });
            if let Err(e) = self.sandboxes.set_mode(&r.sandbox, true, annotations).await {
                return Err(text(StatusCode::BAD_GATEWAY, format!("waking {}: {e:#}\n", r.sandbox)));
            }
            log("waking", json!({ "sandbox": r.sandbox, "port": r.port }));
            return match self.sandboxes.wait_port(&r.sandbox, r.port, self.wake_timeout).await {
                Ok(addr) => {
                    log("woke", json!({ "sandbox": r.sandbox, "secs": start.elapsed().as_secs_f32() }));
                    Ok(addr)
                }
                Err(e) => Err(text(StatusCode::GATEWAY_TIMEOUT, format!("{e:#}\n"))),
            };
        }
        // Running but not answering yet: starting up, or just resumed by someone else.
        self.sandboxes
            .wait_port(&r.sandbox, r.port, self.wake_timeout)
            .await
            .map_err(|e| text(StatusCode::GATEWAY_TIMEOUT, format!("{e:#}\n")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn routes() {
        assert_eq!(route("/s/sb1/api/control"), Some(Route { sandbox: "sb1".into(), port: REX_PORT, path: "/api/control".into() }));
        assert_eq!(route("/s/sb1/api/data?x=1"), Some(Route { sandbox: "sb1".into(), port: REX_PORT, path: "/api/data?x=1".into() }));
        assert_eq!(route("/s/rex-claude-l6g86/deckhand/v1/agents"), Some(Route { sandbox: "rex-claude-l6g86".into(), port: DECKHAND_PORT, path: "/v1/agents".into() }));
        assert_eq!(route("/s/sb1/deckhandx/v1"), None);
        assert_eq!(route("/s/sb1/other"), None);
        assert_eq!(route("/s/SB1/api/control"), None);
        assert_eq!(route("/s/-x/api/control"), None);
        assert_eq!(route("/s/a.b/api/control"), None);
        assert_eq!(route("/healthz"), None);
    }
}
