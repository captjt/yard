//! The control surface over HTTP, on its own port and kept apart from the API: the clock, faults
//! and the scripted agent. It takes no token; bind it where only tests reach it.

use std::{sync::Arc, time::Duration};

use axum::{
    Json, Router,
    body::Bytes,
    extract::{Path, State},
    response::{IntoResponse, Response},
    routing::{get, post, put},
};
use serde::Deserialize;
use serde_json::json;
use yard_types::{EgressDecision, LogContainer, SandboxName, TaskId};

use crate::{Control, Shared, state::AgentStep};

type Answer = Result<Response, crate::ApiError>;

pub fn router(shared: Arc<Shared>) -> Router {
    Router::new()
        .route("/control/hooks", get(hooks))
        .route("/control/now", get(now))
        .route("/control/advance", post(advance))
        .route("/control/api", post(api))
        .route("/control/restart", post(restart))
        .route("/control/tenants/{tenant}/sandboxes/{name}/fail-next-start", post(fail_next_start))
        .route("/control/tenants/{tenant}/sandboxes/{name}/kill-pod", post(kill_pod))
        .route("/control/tenants/{tenant}/sandboxes/{name}/delete", post(delete_outside))
        .route("/control/tenants/{tenant}/sandboxes/{name}/touch", post(touch))
        .route("/control/tenants/{tenant}/sandboxes/{name}/logs/{container}", put(logs))
        .route("/control/tenants/{tenant}/sandboxes/{name}/egress", put(egress))
        .route("/control/tenants/{tenant}/tasks/{id}/agent", post(agent))
        .route("/control/tenants/{tenant}/tasks/{id}/survives-restart", post(survives_restart))
        .route("/control/tenants/{tenant}/tasks/{id}/commits", put(commits))
        .with_state(Control { shared })
}

fn done() -> Answer {
    Ok(Json(json!({"ok": true})).into_response())
}

fn names(name: &str) -> Result<SandboxName, crate::ApiError> {
    name.parse().map_err(crate::ApiError::from)
}

fn task(id: &str) -> Result<TaskId, crate::ApiError> {
    id.parse().map_err(crate::ApiError::from)
}

async fn now(State(c): State<Control>) -> Response {
    Json(json!({"now": c.now()})).into_response()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Advance {
    #[serde(default)]
    secs: u64,
    #[serde(default)]
    ms: u64,
}

async fn advance(State(c): State<Control>, Json(a): Json<Advance>) -> Response {
    c.advance(Duration::from_secs(a.secs) + Duration::from_millis(a.ms));
    Json(json!({"now": c.now()})).into_response()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Api {
    down: Option<bool>,
    delay_ms: Option<u64>,
}

async fn api(State(c): State<Control>, Json(a): Json<Api>) -> Answer {
    if let Some(down) = a.down {
        c.set_api_down(down);
    }
    if let Some(ms) = a.delay_ms {
        c.set_api_delay(Duration::from_millis(ms));
    }
    done()
}

async fn restart(State(c): State<Control>) -> Answer {
    c.restart();
    done()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FailNextStart {
    volume: bool,
}

async fn fail_next_start(State(c): State<Control>, Path((tenant, name)): Path<(String, String)>, Json(f): Json<FailNextStart>) -> Answer {
    c.fail_next_start(&tenant, &names(&name)?, f.volume)?;
    done()
}

async fn kill_pod(State(c): State<Control>, Path((tenant, name)): Path<(String, String)>) -> Answer {
    c.kill_pod(&tenant, &names(&name)?)?;
    done()
}

async fn delete_outside(State(c): State<Control>, Path((tenant, name)): Path<(String, String)>) -> Answer {
    c.delete_outside(&tenant, &names(&name)?)?;
    done()
}

async fn touch(State(c): State<Control>, Path((tenant, name)): Path<(String, String)>) -> Answer {
    c.touch(&tenant, &names(&name)?)?;
    done()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Lines {
    lines: Vec<String>,
}

async fn logs(State(c): State<Control>, Path((tenant, name, container)): Path<(String, String, String)>, Json(l): Json<Lines>) -> Answer {
    let container: LogContainer = container.parse().map_err(crate::ApiError::from)?;
    c.set_logs(&tenant, &names(&name)?, container, l.lines)?;
    done()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Decisions {
    decisions: Vec<EgressDecision>,
}

async fn egress(State(c): State<Control>, Path((tenant, name)): Path<(String, String)>, Json(d): Json<Decisions>) -> Answer {
    c.set_egress(&tenant, &names(&name)?, d.decisions)?;
    done()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Agent {
    step: AgentStep,
    /// With `error`: what the agent said (the task's message).
    #[serde(default)]
    message: Option<String>,
}

async fn agent(State(c): State<Control>, Path((tenant, id)): Path<(String, String)>, Json(a): Json<Agent>) -> Answer {
    let id = task(&id)?;
    let t = match (a.step, a.message) {
        (AgentStep::Error, Some(m)) => c.agent_error(&tenant, &id, &m)?,
        (_, Some(_)) => return Err(crate::ApiError::new(yard_types::ErrorCode::InvalidRequest, "a message goes with the step error alone")),
        (step, None) => c.agent(&tenant, &id, step)?,
    };
    Ok(Json(t).into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Survives {
    survives: bool,
}

async fn survives_restart(State(c): State<Control>, Path((tenant, id)): Path<(String, String)>, Json(s): Json<Survives>) -> Answer {
    c.agent_survives_restart(&tenant, &task(&id)?, s.survives)?;
    done()
}

async fn commits(State(c): State<Control>, Path((tenant, id)): Path<(String, String)>, body: Bytes) -> Answer {
    c.agent_commits(&tenant, &task(&id)?, body.to_vec())?;
    done()
}

/// Every hook the conformance suite knows: the fake offers them all.
async fn hooks() -> Json<serde_json::Value> {
    Json(serde_json::json!({"hooks": ["advance", "agent", "fail-next-start", "kill-pod", "delete", "api", "restart"]}))
}
