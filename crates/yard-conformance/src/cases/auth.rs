//! "Tenants and tokens": every route needs a token, each a scope, and a tenant sees only its own.
//! The scope cases walk `yard_types::api::routes()`, so a new route is checked without anyone
//! remembering to.

use serde_json::json;
use yard_types::{
    ErrorCode, Phase, Scope,
    api::{Method, routes},
};

use super::{R, case, passed};
use crate::{Api, Body, Case, Ctx, Group, ensure, ensure_eq};

const DOC: &str = "Tenants and tokens";

fn c<F: Fn(Ctx) -> Fut + Send + Sync + 'static, Fut: std::future::Future<Output = R> + Send + 'static>(id: &str, rule: &str, f: F) -> Case {
    case(id, Group::Core, format!("{DOC}: {rule}"), f)
}

pub(crate) fn cases() -> Vec<Case> {
    vec![
        c("auth.no-token", "every route, the gateway's included, answers 401 without a token, or with one Yard doesn't know", no_token),
        c("auth.scopes", "each route needs its scope (read, manage, attach), and no scope implies another: 403", scopes),
        c("auth.one-scope-is-enough", "a token with only the route's scope may use it", one_scope_is_enough),
        c("auth.tenant-wall-sandboxes", "names are the tenant's own, and every read, action and list is too", tenant_wall_sandboxes),
        c("auth.tenant-wall-tasks", "a tenant's tasks are its own", tenant_wall_tasks),
        case(
            "routes.method-not-allowed",
            Group::Core,
            "Yard API v0, Sandboxes: a method a route doesn't take is 405 method_not_allowed, with Allow listing the ones it takes",
            method_not_allowed,
        ),
        case("routes.no-route", Group::Core, "Yard API v0: a path that isn't a route is 404 not_found", no_route),
    ]
}

/// Every route's path, with a method it doesn't take: 405, and `Allow` is the route table's.
async fn method_not_allowed(cx: Ctx) -> R {
    let all = routes();
    let mut paths: Vec<&str> = all.iter().filter(|r| r.method != Method::Any).map(|r| r.path).collect();
    paths.sort();
    paths.dedup();
    for path in paths {
        let mut takes: Vec<&str> = all.iter().filter(|r| r.path == path).map(|r| r.method.as_str()).collect();
        takes.sort();
        let wrong = ["POST", "PUT", "GET", "DELETE", "PATCH"].into_iter().find(|m| !takes.contains(m)).ok_or("a route that takes every method")?;
        let r = cx.api().call(wrong, &fill(&cx, path, "c-nowhere", "t-nowhere"), Body::None, &[]).await?;
        r.expect_error(405, ErrorCode::MethodNotAllowed)?;
        let mut allow: Vec<&str> = r.allow.as_deref().unwrap_or("").split(',').map(str::trim).filter(|m| !m.is_empty()).collect();
        allow.sort();
        ensure_eq!(allow, takes, "Allow on {wrong} {path}");
    }
    Ok(())
}

async fn no_route(cx: Ctx) -> R {
    for path in ["/v1/nothing", "/v2/sandboxes", "/v1/sandboxes/c-nowhere/nothing", "/s/c-nowhere/other"] {
        cx.api().get(path).await?.expect_error(404, ErrorCode::NotFound)?;
    }
    Ok(())
}

/// Each route's path, with a real sandbox, task and so on in it.
fn fill(cx: &Ctx, path: &str, sandbox: &str, task: &str) -> String {
    path.replace("{name}", sandbox)
        .replace("{template}", &cx.fx().basic)
        .replace("{key}", &cx.fx().file)
        .replace("{repo}", "repo")
        .replace("{id}", task)
        .replace("{path}", &cx.target().rex_path)
}

async fn call(api: &Api, method: Method, path: &str) -> Result<crate::Resp, String> {
    let m = if method == Method::Any { "GET" } else { method.as_str() };
    let body = if matches!(method, Method::Put | Method::Patch) { Body::Json(json!({})) } else { Body::None };
    api.call(m, path, body, &[]).await
}

async fn no_token(cx: Ctx) -> R {
    let (sandbox, task) = (cx.name(), cx.name());
    let stranger = cx.as_token("not-a-token-yard-knows");
    for route in routes() {
        let path = fill(&cx, route.path, &sandbox, &task);
        call(&cx.anonymous(), route.method, &path).await?.expect_error(401, ErrorCode::Unauthenticated)?;
        call(&stranger, route.method, &path).await?.expect_error(401, ErrorCode::Unauthenticated)?;
    }
    Ok(())
}

async fn scopes(cx: Ctx) -> R {
    let m = cx.create(&cx.fx().basic.clone()).await?;
    let t = cx.target().tokens.clone();
    let tokens = [(Scope::Read, t.read), (Scope::Manage, t.manage), (Scope::Attach, t.attach)];
    for route in routes() {
        let path = fill(&cx, route.path, m.name(), "no-such-task");
        for (scope, token) in &tokens {
            if *scope != route.scope {
                let r = call(&cx.as_token(token), route.method, &path).await?;
                r.expect_error(403, ErrorCode::Forbidden).map_err(|e| format!("a {} token on {} {}: {e}", scope.as_str(), route.method.as_str(), route.path))?;
            }
        }
    }
    ensure_eq!(cx.get(m.name()).await?.uid, m.sandbox.uid, "none of the refused requests changed anything");
    Ok(())
}

async fn one_scope_is_enough(cx: Ctx) -> R {
    let t = cx.target().tokens.clone();
    let (manage, read, attach) = (cx.as_token(&t.manage), cx.as_token(&t.read), cx.as_token(&t.attach));
    let name = cx.name();
    cx.put_as(&manage, &name, cx.spec(&cx.fx().basic.clone())).await?.expect(201)?;
    read.get(&format!("/v1/sandboxes/{name}")).await?.expect(200)?;
    read.get("/v1/templates").await?.expect(200)?;
    cx.wait_phase(&name, Phase::Ready).await?;
    passed(&cx.gateway(&attach, &name, true).await?)?;
    manage.post(&format!("/v1/sandboxes/{name}/pause")).await?.expect(200)?;
    Ok(())
}

async fn tenant_wall_sandboxes(cx: Ctx) -> R {
    let m = cx.create(&cx.fx().basic.clone()).await?;
    let name = m.name().to_string();
    let other = cx.other();
    let not_found = |r: crate::Resp| r.expect_error(404, ErrorCode::NotFound).map(drop);
    not_found(other.get(&format!("/v1/sandboxes/{name}")).await?)?;
    not_found(other.post(&format!("/v1/sandboxes/{name}/pause")).await?)?;
    not_found(other.post(&format!("/v1/sandboxes/{name}/resume")).await?)?;
    not_found(other.delete(&format!("/v1/sandboxes/{name}?volume=delete")).await?)?;
    not_found(other.call("PATCH", &format!("/v1/sandboxes/{name}"), Body::Json(json!({"annotations": {}})), &[("if-match", m.sandbox.revision.as_str())]).await?)?;
    not_found(other.call("PUT", &format!("/v1/sandboxes/{name}/files/{}", cx.fx().file), Body::Bytes(b"x".to_vec()), &[]).await?)?;
    not_found(
        other.call("PUT", &format!("/v1/sandboxes/{name}/repos/repo"), Body::Bytes(crate::ctx::TINY_BUNDLE.to_vec()), &[("content-type", yard_types::api::GIT_BUNDLE)]).await?,
    )?;
    not_found(cx.gateway(&other, &name, true).await?)?;
    not_found(cx.gateway(&other, &name, false).await?)?;
    let list = other.get(&format!("/v1/sandboxes?{}", cx.label_query())).await?.expect(200)?.json()?;
    ensure!(list["sandboxes"].as_array().is_some_and(|a| a.is_empty()), "another tenant's list doesn't have it: {list}");
    let theirs = cx.put_as(&other, &name, cx.spec(&cx.fx().basic.clone())).await?.expect(201)?.sandbox()?;
    ensure!(theirs.uid != m.sandbox.uid, "the same name in another tenant is another sandbox");
    ensure_eq!(cx.get(&name).await?.uid, m.sandbox.uid, "this tenant's is untouched");
    Ok(())
}

async fn tenant_wall_tasks(cx: Ctx) -> R {
    let m = cx.create(&cx.fx().basic.clone()).await?;
    let id = cx.name();
    cx.put_task(&id, cx.task_spec(m.name())).await?.expect(201)?;
    let other = cx.other();
    other.get(&format!("/v1/tasks/{id}")).await?.expect_error(404, ErrorCode::NotFound)?;
    other.delete(&format!("/v1/tasks/{id}")).await?.expect_error(404, ErrorCode::NotFound)?;
    other.get(&format!("/v1/tasks/{id}/bundle")).await?.expect_error(404, ErrorCode::NotFound)?;
    let list = other.get(&format!("/v1/tasks?{}", cx.label_query())).await?.expect(200)?.json()?;
    ensure!(list["tasks"].as_array().is_some_and(|a| a.is_empty()), "another tenant's list doesn't have it: {list}");
    let spec = json!({"sandbox": m.name(), "agent": cx.fx().agent, "prompt": "hi"});
    other.put(&format!("/v1/tasks/{}", cx.name()), spec).await?.expect_error(404, ErrorCode::NotFound)?;
    ensure!(!cx.task(&id).await?.phase.is_finished(), "this tenant's task is untouched");
    Ok(())
}
