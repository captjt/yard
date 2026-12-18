//! yard-controller: API v0, the gateway, and the sandboxes behind them, in one process.
//!
//! ```text
//! yard-controller serve
//! yard-controller token create --tenant T --scopes read,manage,attach --out FILE [--namespace NS]
//! yard-controller crds
//! ```
//!
//! `serve` takes its settings from the environment:
//!
//! | Variable | Default | |
//! | --- | --- | --- |
//! | `YARD_NAMESPACE` | `yard-system` | Yard's own namespace: tokens, the Lease, yard-egress |
//! | `YARD_LISTEN` | `0.0.0.0:8080` | The API and the gateway |
//! | `YARD_EVENT_RETENTION` | `10m` | How long events, and deleted records, are kept |
//! | `YARD_TASK_RETENTION` | `7d` | How long a finished task's record is kept; shorter only for tests |
//! | `YARD_WAKE_TIMEOUT` | `120s` | How long the gateway holds a connection for a sandbox to wake |
//! | `YARD_DECKHAND_IMAGE` | `yard-base:dev` | deckhand's image, added to every sandbox |
//! | `YARD_DECKHAND_PULL_POLICY` | (Kubernetes') | |
//! | `YARD_EGRESS_PROXY` | `http://yard-egress.<namespace>.svc.cluster.local:3128` | Every container's way out; empty for none |
//! | `POD_NAME` | the host name | Who holds the Lease |

mod api;
mod crd;
mod ctl;
mod deckhand;
mod gateway;
mod lease;
mod objects;
mod reconcile;
mod store;
mod tasks;
mod timers;
mod token;
mod watch;

use std::{path::PathBuf, time::Duration};

use anyhow::{Context as _, bail};
use axum::{Router, routing::get};
use serde_json::json;

use crate::{
    ctl::{Config, log},
    objects::PodConfig,
};

fn env(name: &str, default: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| default.to_string())
}

fn duration(name: &str, default: &str) -> anyhow::Result<Duration> {
    let v = env(name, default);
    let d: yard_types::Duration = v.parse().map_err(|_| anyhow::anyhow!("{name}: {v:?} isn't a duration (90s, 15m, 2h)"))?;
    Ok(d.std())
}

fn config() -> anyhow::Result<Config> {
    let namespace = env("YARD_NAMESPACE", "yard-system");
    let retention = duration("YARD_EVENT_RETENTION", "10m")?;
    if retention.as_secs() < yard_types::MIN_EVENT_RETENTION_SECS {
        bail!("YARD_EVENT_RETENTION: events are kept at least {}s", yard_types::MIN_EVENT_RETENTION_SECS);
    }
    let task_retention = duration("YARD_TASK_RETENTION", "7d")?;
    if task_retention < retention {
        bail!("YARD_TASK_RETENTION: a finished task is kept at least as long as events are");
    }
    Ok(Config {
        listen: env("YARD_LISTEN", "0.0.0.0:8080").parse().context("YARD_LISTEN")?,
        event_retention: retention,
        task_retention,
        wake_timeout: duration("YARD_WAKE_TIMEOUT", "120s")?,
        pods: PodConfig {
            deckhand_image: env("YARD_DECKHAND_IMAGE", "yard-base:dev"),
            deckhand_pull_policy: std::env::var("YARD_DECKHAND_PULL_POLICY").ok().filter(|v| !v.is_empty()),
            egress_proxy: env("YARD_EGRESS_PROXY", &format!("http://yard-egress.{namespace}.svc.cluster.local:3128")),
        },
        holder: std::env::var("POD_NAME").ok().filter(|v| !v.is_empty()).unwrap_or_else(|| env("HOSTNAME", "yard-controller")),
        namespace,
    })
}

async fn stopped() {
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).expect("SIGTERM handler");
    tokio::select! { _ = term.recv() => {}, _ = tokio::signal::ctrl_c() => {} }
}

async fn serve() -> anyhow::Result<()> {
    let cfg = config()?;
    let client = kube::Client::try_default().await.context("reaching Kubernetes")?;
    lease::hold(client.clone(), &cfg.namespace, &cfg.holder).await?;
    let listen = cfg.listen;
    let ctl = watch::load(client, cfg).await?;
    watch::start(&ctl);
    let app = Router::new().route("/healthz", get(|| async { "ok\n" })).merge(yard_server::router(ctl.clone()));
    let listener = tokio::net::TcpListener::bind(listen).await.with_context(|| format!("listening on {listen}"))?;
    log("serving", json!({"addr": listen.to_string(), "epoch": ctl.epoch}));
    // On SIGTERM: no new connections, a moment for requests under way, then the Lease goes back
    // and the process ends. Held gateway connections and long polls drop: clients reconnect.
    let (stop, stopping) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(async move { axum::serve(listener, app).with_graceful_shutdown(async { _ = stopping.await }).await });
    stopped().await;
    log("stopping", json!({}));
    _ = stop.send(());
    _ = tokio::time::timeout(Duration::from_secs(2), server).await;
    lease::release(ctl.client.clone(), &ctl.cfg.namespace, &ctl.cfg.holder).await;
    std::process::exit(0)
}

fn usage() -> anyhow::Result<()> {
    bail!("usage: yard-controller serve | token create --tenant T --scopes read,manage,attach --out FILE [--namespace NS] | crds")
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
        ["serve"] => serve().await,
        ["crds"] => {
            println!("{}", serde_json::to_string_pretty(&crd::crds())?);
            Ok(())
        }
        ["token", "create", rest @ ..] => {
            let mut opts = std::collections::BTreeMap::new();
            for pair in rest.chunks(2) {
                let [k, v] = pair else { return usage() };
                opts.insert(k.trim_start_matches("--").to_string(), v.to_string());
            }
            let (Some(tenant), Some(scopes), Some(out)) = (opts.get("tenant"), opts.get("scopes"), opts.get("out")) else { return usage() };
            let namespace = opts.get("namespace").cloned().unwrap_or_else(|| env("YARD_NAMESPACE", "yard-system"));
            let client = kube::Client::try_default().await.context("reaching Kubernetes")?;
            let id = token::create(client, &namespace, tenant, scopes, &PathBuf::from(out)).await?;
            eprintln!("token {id} for tenant {tenant} ({scopes}) written to {out}");
            Ok(())
        }
        _ => usage(),
    }
}
