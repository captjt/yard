//! yard-kind-hooks: the conformance suite's control protocol for Yard on the local kind cluster.
//! Dev only. It runs on the host, beside the cluster, through `.kube/config`, and acts on the
//! cluster from outside as a fault would:
//!
//!   advance    waits that long (a real controller's clock can't be moved)
//!   kill-pod   force-deletes the sandbox's pod, and returns once it's gone and the controller
//!              has moved the sandbox to a new pod (a new generation in its record)
//!   delete     deletes the sandbox's YardSandbox, as `kubectl delete` would
//!   restart    deletes the controller's pod, and returns once a new one answers
//!   agent      moves a task's agent, the fixtures' `scripted` (images/fixture.Dockerfile), with
//!              `scripted ctl` in its sandbox's rex container: a step (`…/agent`), and the task's
//!              record showing it before it returns; whether it survives a restart
//!              (`…/survives-restart`); and a commit on its branch (`…/commits`: the agent makes
//!              an empty one in its worktree, whatever bundle the suite sends)
//!
//! Not offered, so the suite skips the cases that need them: `fail-next-start` (it would take a
//! way into the controller made only for tests) and `api` (a down API on kind is a refused
//! connection; a 503 would come from a proxy of this program's, which says nothing of Yard).
//!
//! `agent` runs `kubectl` (on PATH, with the same KUBECONFIG); names reach it only after they're
//! checked, and the step's arguments after `--`.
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
    routing::{get, post, put},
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
    Json(json!({"hooks": ["advance", "kill-pod", "delete", "restart", "agent"]}))
}

async fn advance(Json(body): Json<Value>) -> Answer {
    let ms = body["ms"].as_u64().ok_or_else(|| fail(StatusCode::BAD_REQUEST, "advance takes {\"ms\": N}"))?;
    tokio::time::sleep(Duration::from_millis(ms)).await;
    Ok(StatusCode::NO_CONTENT)
}

fn records(h: &Hooks, tenant: &str, kind: &str, plural: &str) -> Api<DynamicObject> {
    let resource = ApiResource::from_gvk_with_plural(&GroupVersionKind::gvk("yard.dev", "v1alpha1", kind), plural);
    Api::namespaced_with(h.client.clone(), tenant, &resource)
}

/// A tenant's, sandbox's or task's name, before it goes near `kubectl`.
fn checked(s: &str) -> Result<&str, (StatusCode, String)> {
    let ok = !s.is_empty() && s.len() <= 128 && !s.starts_with(['-', '.']) && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    if ok { Ok(s) } else { Err(fail(StatusCode::BAD_REQUEST, format!("{s:?} isn't a name"))) }
}

/// The sandbox's pod is named as its Sandbox is, which is the sandbox's own name. A real
/// controller hears of the death a moment later; this returns once it has (a new generation), so
/// a case reads what the controller made of it.
async fn kill_pod(State(h): State<Arc<Hooks>>, Path((tenant, sandbox)): Path<(String, String)>) -> Answer {
    let pods: Api<Pod> = Api::namespaced(h.client.clone(), &tenant);
    let sandboxes = records(&h, &tenant, "YardSandbox", "yardsandboxes");
    let generation = |o: &DynamicObject| o.data["status"]["generation"].as_u64().unwrap_or(0);
    let before = sandboxes.get_opt(&sandbox).await.map_err(kube_failed)?.map(|o| generation(&o));
    let pod = pods.get_opt(&sandbox).await.map_err(kube_failed)?.ok_or_else(|| fail(StatusCode::CONFLICT, format!("sandbox {sandbox} has no pod")))?;
    let uid = pod.metadata.uid.clone().unwrap_or_default();
    pods.delete(&sandbox, &DeleteParams { grace_period_seconds: Some(0), ..DeleteParams::default() }).await.map_err(kube_failed)?;
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let gone = !matches!(pods.get_opt(&sandbox).await.map_err(kube_failed)?, Some(p) if p.metadata.uid.as_deref() == Some(&uid));
        let moved = match before {
            Some(g) => sandboxes.get_opt(&sandbox).await.map_err(kube_failed)?.is_none_or(|o| generation(&o) > g),
            None => true,
        };
        if gone && moved {
            return Ok(StatusCode::NO_CONTENT);
        }
        if Instant::now() > deadline {
            let what = if gone { "the controller hasn't moved it to a new pod" } else { "it's still there" };
            return Err(fail(StatusCode::GATEWAY_TIMEOUT, format!("pod {sandbox} was deleted a minute ago, and {what}")));
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// `scripted ctl TASK STEP` in the task's sandbox's rex container.
async fn ctl(h: &Hooks, tenant: &str, task: &str, step: &str) -> Result<DynamicObject, (StatusCode, String)> {
    let (tenant, task) = (checked(tenant)?, checked(task)?);
    let record = records(h, tenant, "YardTask", "yardtasks")
        .get_opt(task)
        .await
        .map_err(kube_failed)?
        .ok_or_else(|| fail(StatusCode::NOT_FOUND, format!("no YardTask {task} in {tenant}")))?;
    let sandbox = checked(record.data["spec"]["sandbox"].as_str().unwrap_or_default())?.to_string();
    let out = tokio::process::Command::new("kubectl")
        .args(["exec", "--namespace", tenant, "--container", "rex", &format!("pod/{sandbox}"), "--", "scripted", "ctl", task, step])
        .stdin(std::process::Stdio::null())
        .output()
        .await
        .map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, format!("kubectl: {e}")))?;
    if !out.status.success() {
        return Err(fail(StatusCode::CONFLICT, format!("scripted ctl {task} {step}: {}", String::from_utf8_lossy(&out.stderr).trim())));
    }
    Ok(record)
}

/// Moves the agent, then waits until the task's record shows it.
async fn agent(State(h): State<Arc<Hooks>>, Path((tenant, task)): Path<(String, String)>, Json(body): Json<Value>) -> Answer {
    let step = body["step"].as_str().unwrap_or_default();
    let want = match step {
        "working" | "child" => "working",
        "waiting" => "waiting",
        "idle" => "done",
        "error" => "failed",
        _ => return Err(fail(StatusCode::BAD_REQUEST, "agent takes {\"step\": \"working\" | \"child\" | \"waiting\" | \"idle\" | \"error\"}")),
    };
    ctl(&h, &tenant, &task, step).await?;
    let tasks = records(&h, &tenant, "YardTask", "yardtasks");
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let t = tasks.get_opt(&task).await.map_err(kube_failed)?.ok_or_else(|| fail(StatusCode::NOT_FOUND, format!("YardTask {task} is gone")))?;
        let (phase, reason) = (t.data["status"]["phase"].as_str().unwrap_or_default(), t.data["status"]["reason"].as_str().unwrap_or_default());
        if phase == want {
            return Ok(StatusCode::NO_CONTENT);
        }
        if matches!(phase, "done" | "failed" | "canceled") || Instant::now() > deadline {
            return Err(fail(StatusCode::CONFLICT, format!("the agent took {step}, but task {task} is {phase} {reason}, not {want}")));
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

async fn survives_restart(State(h): State<Arc<Hooks>>, Path((tenant, task)): Path<(String, String)>, Json(body): Json<Value>) -> Answer {
    let survives = body["survives"].as_bool().ok_or_else(|| fail(StatusCode::BAD_REQUEST, "survives-restart takes {\"survives\": bool}"))?;
    ctl(&h, &tenant, &task, if survives { "survives" } else { "forgotten" }).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// The fake answers the bundle it's given; here the agent commits in its own worktree, so the
/// bundle the task's route answers is git's, from the sandbox.
async fn commits(State(h): State<Arc<Hooks>>, Path((tenant, task)): Path<(String, String)>) -> Answer {
    ctl(&h, &tenant, &task, "commit").await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn delete(State(h): State<Arc<Hooks>>, Path((tenant, sandbox)): Path<(String, String)>) -> Answer {
    let records = records(&h, &tenant, "YardSandbox", "yardsandboxes");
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
        .route("/control/tenants/{tenant}/tasks/{task}/agent", post(agent))
        .route("/control/tenants/{tenant}/tasks/{task}/survives-restart", post(survives_restart))
        .route("/control/tenants/{tenant}/tasks/{task}/commits", put(commits))
        .route("/control/restart", post(restart))
        .route("/control/{*rest}", post(not_offered))
        .with_state(hooks);
    let listener = tokio::net::TcpListener::bind(&listen).await.with_context(|| format!("listening on {listen}"))?;
    eprintln!("yard-kind-hooks: on {listen}");
    axum::serve(listener, app).await?;
    Ok(())
}
