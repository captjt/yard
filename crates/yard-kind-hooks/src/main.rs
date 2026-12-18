//! yard-kind-hooks: the conformance suite's control protocol for Yard on the local kind cluster.
//! Dev only. It runs on the host, beside the cluster, through `.kube/config`, and acts on the
//! cluster from outside as a fault would:
//!
//!   advance    waits that long (a real controller's clock can't be moved)
//!   kill-pod   force-deletes the sandbox's pod, and returns once it's gone
//!   delete     deletes the sandbox's YardSandbox, as `kubectl delete` would
//!   restart    deletes the controller's pod, and returns once a new one answers
//!
//! Not offered, so the suite skips the cases that need them: `fail-next-start` (it would take a
//! way into the controller made only for tests), `api` (a down API on kind is a refused
//! connection; a 503 would come from a proxy of this program's, which says nothing of Yard), and
//! `agent` (tasks are M4's).
//!
//!   yard-kind-hooks [--listen 127.0.0.1:7399] [--api http://127.0.0.1:7300] [--namespace yard-system]
//!
//! A tenant's name is its namespace's, so `/control/tenants/{tenant}/…` acts in that namespace.

use std::{sync::Arc, time::Duration};

use anyhow::Context as _;
use axum::{
    Json, Router,
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use k8s_openapi::api::core::v1::Pod;
use kube::{
    Api,
    api::{ApiResource, DeleteParams, DynamicObject, GroupVersionKind, ListParams},
};
use serde_json::{Value, json};
use tokio::time::Instant;

struct Hooks {
    client: kube::Client,
    namespace: String,
    api: String,
    http: reqwest::Client,
}

type Answer = Result<StatusCode, (StatusCode, String)>;

fn fail(status: StatusCode, msg: impl Into<String>) -> (StatusCode, String) {
    (status, msg.into())
}

fn kube_failed(e: kube::Error) -> (StatusCode, String) {
    fail(StatusCode::BAD_GATEWAY, format!("Kubernetes: {e}"))
}

async fn offered() -> Json<Value> {
    Json(json!({"hooks": ["advance", "kill-pod", "delete", "restart"]}))
}

async fn advance(Json(body): Json<Value>) -> Answer {
    let ms = body["ms"].as_u64().ok_or_else(|| fail(StatusCode::BAD_REQUEST, "advance takes {\"ms\": N}"))?;
    tokio::time::sleep(Duration::from_millis(ms)).await;
    Ok(StatusCode::NO_CONTENT)
}

/// The sandbox's pod is named as its Sandbox is, which is the sandbox's own name.
async fn kill_pod(State(h): State<Arc<Hooks>>, Path((tenant, sandbox)): Path<(String, String)>) -> Answer {
    let pods: Api<Pod> = Api::namespaced(h.client.clone(), &tenant);
    let pod = pods.get_opt(&sandbox).await.map_err(kube_failed)?.ok_or_else(|| fail(StatusCode::CONFLICT, format!("sandbox {sandbox} has no pod")))?;
    let uid = pod.metadata.uid.clone().unwrap_or_default();
    pods.delete(&sandbox, &DeleteParams { grace_period_seconds: Some(0), ..DeleteParams::default() }).await.map_err(kube_failed)?;
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        match pods.get_opt(&sandbox).await.map_err(kube_failed)? {
            Some(p) if p.metadata.uid.as_deref() == Some(&uid) => {}
            _ => return Ok(StatusCode::NO_CONTENT),
        }
        if Instant::now() > deadline {
            return Err(fail(StatusCode::GATEWAY_TIMEOUT, format!("pod {sandbox} is still there a minute after it was deleted")));
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

async fn delete(State(h): State<Arc<Hooks>>, Path((tenant, sandbox)): Path<(String, String)>) -> Answer {
    let resource = ApiResource::from_gvk_with_plural(&GroupVersionKind::gvk("yard.dev", "v1alpha1", "YardSandbox"), "yardsandboxes");
    let records: Api<DynamicObject> = Api::namespaced_with(h.client.clone(), &tenant, &resource);
    match records.delete(&sandbox, &DeleteParams::default()).await {
        Ok(_) => Ok(StatusCode::NO_CONTENT),
        Err(kube::Error::Api(s)) if s.is_not_found() => Err(fail(StatusCode::NOT_FOUND, format!("no YardSandbox {sandbox} in {tenant}"))),
        Err(e) => Err(kube_failed(e)),
    }
}

/// Deletes the controller's pod, then waits for the old one to be gone and the API to answer
/// from a new one.
async fn restart(State(h): State<Arc<Hooks>>) -> Answer {
    let pods: Api<Pod> = Api::namespaced(h.client.clone(), &h.namespace);
    let select = ListParams::default().labels("app=yard-controller");
    let old: Vec<String> = pods.list(&select).await.map_err(kube_failed)?.items.into_iter().filter_map(|p| p.metadata.name).collect();
    if old.is_empty() {
        return Err(fail(StatusCode::CONFLICT, "no controller pod"));
    }
    for name in &old {
        match pods.delete(name, &DeleteParams::default()).await {
            Ok(_) => {}
            Err(kube::Error::Api(s)) if s.is_not_found() => {}
            Err(e) => return Err(kube_failed(e)),
        }
    }
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        let now = pods.list(&select).await.map_err(kube_failed)?.items;
        let old_gone = now.iter().all(|p| p.metadata.name.as_ref().is_none_or(|n| !old.contains(n)));
        let new_ready = now.iter().any(|p| p.status.as_ref().and_then(|s| s.conditions.as_ref()).is_some_and(|c| c.iter().any(|c| c.type_ == "Ready" && c.status == "True")));
        if old_gone && new_ready {
            let answered = h.http.get(format!("{}/healthz", h.api)).timeout(Duration::from_secs(2)).send().await;
            if answered.is_ok_and(|r| r.status().is_success()) {
                return Ok(StatusCode::NO_CONTENT);
            }
        }
        if Instant::now() > deadline {
            return Err(fail(StatusCode::GATEWAY_TIMEOUT, "the controller didn't answer again within 2 minutes"));
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

async fn not_offered(Path(rest): Path<String>) -> Response {
    (StatusCode::NOT_IMPLEMENTED, format!("yard-kind-hooks doesn't offer /control/{rest}: see GET /control/hooks\n")).into_response()
}

fn flag(args: &[String], name: &str, default: &str) -> String {
    args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned().unwrap_or_else(|| default.into())
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "-h" || a == "--help") {
        println!("usage: yard-kind-hooks [--listen 127.0.0.1:7399] [--api http://127.0.0.1:7300] [--namespace yard-system]");
        return Ok(());
    }
    let listen = flag(&args, "--listen", "127.0.0.1:7399");
    let hooks = Arc::new(Hooks {
        client: kube::Client::try_default().await.context("reaching Kubernetes (KUBECONFIG)")?,
        namespace: flag(&args, "--namespace", "yard-system"),
        api: flag(&args, "--api", "http://127.0.0.1:7300").trim_end_matches('/').into(),
        http: reqwest::Client::new(),
    });
    let app = Router::new()
        .route("/control/hooks", get(offered))
        .route("/control/advance", post(advance))
        .route("/control/tenants/{tenant}/sandboxes/{sandbox}/kill-pod", post(kill_pod))
        .route("/control/tenants/{tenant}/sandboxes/{sandbox}/delete", post(delete))
        .route("/control/restart", post(restart))
        .route("/control/{*rest}", post(not_offered))
        .with_state(hooks);
    let listener = tokio::net::TcpListener::bind(&listen).await.with_context(|| format!("listening on {listen}"))?;
    eprintln!("yard-kind-hooks: on {listen}");
    axum::serve(listener, app).await?;
    Ok(())
}
