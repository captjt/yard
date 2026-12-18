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
//! | `YARD_DECKHAND_IMAGE` | `yard-system:dev` | deckhand's image, added to every sandbox: the controller's own |
//! | `YARD_DECKHAND_PULL_POLICY` | (Kubernetes') | |
//! | `YARD_EGRESS_PROXY` | `http://yard-egress.<namespace>.svc.cluster.local:3128` | Every container's way out; empty for none |
//! | `YARD_GVISOR_RUNTIME_CLASS` | `gvisor` | The `RuntimeClass` for gVisor; empty when the cluster has none, and templates that need it are left out |
//! | `YARD_SANDBOX_NODE_SELECTOR` | `{}` | Node labels every sandbox's pod must match, as a JSON object, beside the CPU its template names |
//! | `YARD_SANDBOX_TOLERATIONS` | `[]` | Taints sandboxes tolerate, as a JSON list of Kubernetes tolerations |
//! | `YARD_SANDBOX_IMAGE_PULL_SECRETS` | (none) | Secrets, by name and comma separated, each tenant's namespace holds for pulling sandbox images |
//! | `POD_NAME` | the host name | Who holds the Lease |

mod api;
mod crd;
mod ctl;
mod deckhand;
mod gateway;
mod lease;
mod logs;
mod objects;
mod reconcile;
mod store;
mod tasks;
mod timers;
mod token;
mod watch;

use std::{path::PathBuf, sync::Arc, time::Duration};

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
            deckhand_image: env("YARD_DECKHAND_IMAGE", "yard-system:dev"),
            deckhand_pull_policy: std::env::var("YARD_DECKHAND_PULL_POLICY").ok().filter(|v| !v.is_empty()),
            egress_proxy: env("YARD_EGRESS_PROXY", &format!("http://yard-egress.{namespace}.svc.cluster.local:3128")),
            node_selector: serde_json::from_str(&env("YARD_SANDBOX_NODE_SELECTOR", "{}")).context("YARD_SANDBOX_NODE_SELECTOR: a JSON object of label values")?,
            tolerations: serde_json::from_str(&env("YARD_SANDBOX_TOLERATIONS", "[]")).context("YARD_SANDBOX_TOLERATIONS: a JSON list of tolerations")?,
            image_pull_secrets: env("YARD_SANDBOX_IMAGE_PULL_SECRETS", "").split(',').map(str::trim).filter(|n| !n.is_empty()).map(str::to_string).collect(),
        },
        holder: std::env::var("POD_NAME").ok().filter(|v| !v.is_empty()).unwrap_or_else(|| env("HOSTNAME", "yard-controller")),
        namespace,
    })
}

async fn stopped() {
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).expect("SIGTERM handler");
    tokio::select! { _ = term.recv() => {}, _ = tokio::signal::ctrl_c() => {} }
}

/// Waits until the CRDs installed are this controller's own. Until then it isn't ready: every
/// request, `/healthz` among them, answers 503 saying what's wrong and how to put it right. A
/// controller that can't read them says so, and goes on.
async fn crds_current(client: &kube::Client, listen: std::net::SocketAddr) -> anyhow::Result<()> {
    let version = env!("CARGO_PKG_VERSION");
    let stale = match crd::stale(client).await {
        Ok(s) if s.is_empty() => return Ok(()),
        Ok(s) => s,
        Err(e) => {
            log("crds not checked", json!({"error": e.to_string()}));
            return Ok(());
        }
    };
    let why = |stale: &[String]| {
        format!(
            "the CRDs installed aren't yard-controller {version}'s ({}): apply crds.yaml from Yard {version}'s release with kubectl apply --server-side -f crds.yaml",
            stale.join("; ")
        )
    };
    let said = Arc::new(std::sync::Mutex::new(why(&stale)));
    log("crds out of date", json!({"why": *said.lock().expect("why")}));
    let listener = tokio::net::TcpListener::bind(listen).await.with_context(|| format!("listening on {listen}"))?;
    let answer = said.clone();
    let not_ready = Router::new().fallback(move || {
        let why = answer.lock().expect("why").clone();
        async move { (axum::http::StatusCode::SERVICE_UNAVAILABLE, format!("{why}\n")) }
    });
    let (stop, stopping) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(async move { axum::serve(listener, not_ready).with_graceful_shutdown(async { _ = stopping.await }).await });
    loop {
        tokio::select! {
            _ = stopped() => std::process::exit(0),
            _ = tokio::time::sleep(Duration::from_secs(15)) => {}
        }
        match crd::stale(client).await {
            Ok(s) if s.is_empty() => break,
            Ok(s) => *said.lock().expect("why") = why(&s),
            Err(e) => log("crds not checked", json!({"error": e.to_string()})),
        }
    }
    _ = stop.send(());
    _ = server.await;
    log("crds current", json!({"version": version}));
    Ok(())
}

async fn serve() -> anyhow::Result<()> {
    let cfg = config()?;
    objects::offer_gvisor(Some(env("YARD_GVISOR_RUNTIME_CLASS", "gvisor")).filter(|c| !c.is_empty()));
    let client = kube::Client::try_default().await.context("reaching Kubernetes")?;
    crds_current(&client, cfg.listen).await?;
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
    bail!("usage: yard-controller serve | token create --tenant T --scopes read,manage,attach --out FILE [--namespace NS] | crds | --version")
}

/// A line to stdout. A reader that has gone (`crds | head`) is fine, where `println!` would panic.
fn out(text: &str) -> anyhow::Result<()> {
    use std::io::Write as _;
    let mut o = std::io::stdout().lock();
    match o.write_all(text.as_bytes()).and_then(|()| o.write_all(b"\n")) {
        Err(e) if e.kind() != std::io::ErrorKind::BrokenPipe => Err(e).context("writing the output"),
        _ => Ok(()),
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
        ["serve"] => serve().await,
        ["--version"] => out(&format!("yard-controller {}", env!("CARGO_PKG_VERSION"))),
        ["crds"] => out(&serde_json::to_string_pretty(&crd::crds())?),
        ["token", "create", rest @ ..] => {
            let mut opts = std::collections::BTreeMap::new();
            for pair in rest.chunks(2) {
                let [k, v] = pair else { return usage() };
                opts.insert(k.trim_start_matches("--").to_string(), v.to_string());
            }
            let (Some(tenant), Some(scopes), Some(out)) = (opts.get("tenant"), opts.get("scopes"), opts.get("out")) else { return usage() };
            let namespace = opts.get("namespace").cloned().unwrap_or_else(|| env("YARD_NAMESPACE", "yard-system"));
            let client = kube::Client::try_default().await.context("reaching Kubernetes")?;
            let r = token::create(client, &namespace, tenant, scopes, &PathBuf::from(out)).await?;
            eprintln!("token {} for tenant {} ({}) written to {out}", r.id, r.tenant, r.scopes_text());
            Ok(())
        }
        _ => usage(),
    }
}
