//! Pauses sandboxes that have been idle long enough.
//!
//! Every `YARD_IDLE_INTERVAL` it asks each running sandbox's deckhand for `/v1/activity`. A
//! sandbox is busy while an agent is working, a program other than a shell runs in a terminal,
//! or a client other than deckhand is connected (Rex.app, the CLI). Idle time counts from the
//! last of those. Past `yard.dev/idle-after` (default `YARD_IDLE_AFTER`), the controller sets
//! `operatingMode: Suspended`: the pod goes, the volume stays, and Rex restores on resume.
//!
//! What it can't see, it doesn't pause: no deckhand, or no answer, counts as busy.
//!
//! `GET /v1/sandboxes` on `YARD_IDLE_LISTEN` shows what it thinks of each one.

use std::collections::HashMap;
use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::{Request, Response};
use hyper_util::rt::TokioIo;
use jiff::Timestamp;
use serde_json::{Value, json};
use tokio::sync::Mutex;

use crate::sandbox::{DECKHAND_PORT, Sandboxes};
use crate::{env, log, parse_duration};

#[derive(Debug, Clone, serde::Serialize)]
struct View {
    name: String,
    last_active: Timestamp,
    idle_secs: i64,
    idle_after_secs: Option<u64>,
    busy: bool,
    reasons: Vec<String>,
    error: Option<String>,
}

type State = Arc<Mutex<HashMap<String, View>>>;

pub async fn run(sandboxes: Sandboxes) -> anyhow::Result<()> {
    let default_after = parse_duration(&env("YARD_IDLE_AFTER", "15m")).unwrap_or(Duration::from_secs(900));
    let interval = parse_duration(&env("YARD_IDLE_INTERVAL", "30s")).unwrap_or(Duration::from_secs(30));
    let state: State = Arc::default();
    tokio::spawn(serve_status(state.clone(), env("YARD_IDLE_LISTEN", "0.0.0.0:8081")));
    log("idle controller", json!({ "namespace": sandboxes.namespace, "idle_after_secs": default_after.as_secs(), "interval_secs": interval.as_secs() }));
    let mut tick = tokio::time::interval(interval);
    let stop = crate::shutdown_signal();
    tokio::pin!(stop);
    loop {
        tokio::select! {
            _ = tick.tick() => {
                if let Err(e) = pass(&sandboxes, &state, default_after).await {
                    log("idle pass failed", json!({ "error": format!("{e:#}") }));
                }
            }
            _ = &mut stop => return Ok(()),
        }
    }
}

async fn pass(sandboxes: &Sandboxes, state: &State, default_after: Duration) -> anyhow::Result<()> {
    let list = sandboxes.list().await?;
    let now = Timestamp::now();
    let mut seen = Vec::new();
    for sb in list {
        if !sb.running || sb.warm_spare {
            continue;
        }
        seen.push(sb.name.clone());
        let idle_after = match sb.annotation("yard.dev/idle-after") {
            Some("never") | Some("off") => None,
            Some(s) => Some(parse_duration(s).unwrap_or(default_after)),
            None => Some(default_after),
        };
        let mut views = state.lock().await;
        // First sight (a new sandbox, a resume, a controller restart) starts a full idle window.
        let v = views.entry(sb.name.clone()).or_insert_with(|| View {
            name: sb.name.clone(),
            last_active: now,
            idle_secs: 0,
            idle_after_secs: None,
            busy: false,
            reasons: vec![],
            error: None,
        });
        v.idle_after_secs = idle_after.map(|d| d.as_secs());
        if !sb.ready {
            v.last_active = now;
            (v.busy, v.reasons, v.error) = (true, vec!["starting".into()], None);
        } else {
            drop(views);
            let report = activity(&sandboxes.host(&sb.name)).await;
            views = state.lock().await;
            let v = views.get_mut(&sb.name).expect("inserted above");
            match report {
                Ok(a) => {
                    v.busy = a["busy"].as_bool().unwrap_or(true);
                    v.reasons = a["reasons"].as_array().into_iter().flatten().filter_map(|r| r.as_str().map(String::from)).collect();
                    v.error = None;
                    if v.busy {
                        v.last_active = now;
                    } else if let Some(t) = a["last_activity"].as_str().and_then(|s| s.parse::<Timestamp>().ok()) {
                        v.last_active = v.last_active.max(t.min(now));
                    }
                }
                Err(e) => {
                    // Unknown counts as busy: never pause what we can't see.
                    (v.busy, v.reasons, v.error) = (true, vec![], Some(format!("{e:#}")));
                    v.last_active = now;
                }
            }
        }
        let v = views.get_mut(&sb.name).expect("inserted above");
        v.idle_secs = now.duration_since(v.last_active).as_secs().max(0);
        let Some(after) = idle_after else { continue };
        if v.busy || (v.idle_secs as u64) < after.as_secs() {
            continue;
        }
        let idle_for = format!("{}s", v.idle_secs);
        views.remove(&sb.name);
        drop(views);
        let annotations = json!({
            "yard.dev/paused-by": "idle",
            "yard.dev/paused-at": now.to_string(),
            "yard.dev/idle-for": idle_for,
        });
        match sandboxes.set_mode(&sb.name, false, annotations).await {
            Ok(()) => log("paused idle sandbox", json!({ "sandbox": sb.name, "idle_for": idle_for, "idle_after_secs": after.as_secs() })),
            Err(e) => log("pausing failed", json!({ "sandbox": sb.name, "error": format!("{e:#}") })),
        }
    }
    state.lock().await.retain(|name, _| seen.contains(name));
    Ok(())
}

/// GET /v1/activity from the sandbox's deckhand.
async fn activity(host: &str) -> anyhow::Result<Value> {
    let fetch = async {
        let stream = tokio::net::TcpStream::connect((host, DECKHAND_PORT)).await?;
        let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream)).await?;
        tokio::spawn(conn);
        let req = Request::get("/v1/activity").header("host", host).body(http_body_util::Empty::<Bytes>::new())?;
        let resp = sender.send_request(req).await?;
        let status = resp.status();
        let body = resp.into_body().collect().await?.to_bytes();
        anyhow::ensure!(status.is_success(), "deckhand answered {status}");
        Ok::<Value, anyhow::Error>(serde_json::from_slice(&body)?)
    };
    tokio::time::timeout(Duration::from_secs(10), fetch).await.map_err(|_| anyhow::anyhow!("deckhand didn't answer in 10s"))?
}

async fn serve_status(state: State, listen: String) {
    let listener = match tokio::net::TcpListener::bind(&listen).await {
        Ok(l) => l,
        Err(e) => return log("status listener failed", json!({ "addr": listen, "error": e.to_string() })),
    };
    loop {
        let Ok((sock, _)) = listener.accept().await else { continue };
        let state = state.clone();
        tokio::spawn(async move {
            let svc = hyper::service::service_fn(move |req: Request<hyper::body::Incoming>| {
                let state = state.clone();
                async move {
                    let body = match req.uri().path() {
                        "/healthz" => "ok\n".to_string(),
                        "/v1/sandboxes" => {
                            let views = state.lock().await;
                            let mut list: Vec<&View> = views.values().collect();
                            list.sort_by(|a, b| a.name.cmp(&b.name));
                            serde_json::to_string_pretty(&json!({ "sandboxes": list })).unwrap_or_default()
                        }
                        _ => return Ok::<_, Infallible>(Response::builder().status(404).body(Full::new(Bytes::from("not found\n"))).unwrap()),
                    };
                    Ok(Response::new(Full::new(Bytes::from(body))))
                }
            });
            let _ = hyper::server::conn::http1::Builder::new().serve_connection(TokioIo::new(sock), svc).await;
        });
    }
}
