//! API v0's routes, as data: each route's method, path, scope, parameters, body and answers. The
//! OpenAPI document is generated from this table and the types' schemas ([`openapi`]), and
//! servers and tests can walk it to check they cover every route.

use std::borrow::Cow;

use schemars::{JsonSchema, Schema, SchemaGenerator, generate::SchemaSettings};
use serde_json::{Map, Value, json};

use crate::{
    Cursor, EgressList, ErrorBody, EventPage, FileKey, LabelSelector, LogContainer, LogLines, RepoName, RepoReceipt, Revision, Sandbox, SandboxList, SandboxName, SandboxPatch,
    SandboxSpec, Scope, Task, TaskId, TaskList, TaskSpec, Template, TemplateList, TemplateName, VolumeChoice,
};

/// The version every route's path starts with.
pub const VERSION_PREFIX: &str = "/v1";
/// The content type of a git bundle.
pub const GIT_BUNDLE: &str = "application/x-git-bundle";

type SchemaFn = fn(&mut SchemaGenerator) -> Schema;

fn schema_of<T: JsonSchema>(g: &mut SchemaGenerator) -> Schema {
    g.subschema_for::<T>()
}

/// A route's HTTP method.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    /// `GET`.
    Get,
    /// `PUT`.
    Put,
    /// `POST`.
    Post,
    /// `PATCH`.
    Patch,
    /// `DELETE`.
    Delete,
    /// The gateway: whatever method the sandbox's Rex or deckhand takes.
    Any,
}

impl Method {
    /// Its name in upper case, as HTTP writes it; `ANY` for the gateway.
    pub fn as_str(self) -> &'static str {
        match self {
            Method::Get => "GET",
            Method::Put => "PUT",
            Method::Post => "POST",
            Method::Patch => "PATCH",
            Method::Delete => "DELETE",
            Method::Any => "ANY",
        }
    }
}

/// What a request or an answer carries.
#[derive(Clone, Copy)]
pub enum Body {
    /// Nothing.
    Empty,
    /// JSON, of the schema this function gives.
    Json(SchemaFn),
    /// Bytes, of this content type.
    Bytes(&'static str),
    /// Whatever the sandbox answers (the gateway).
    Passed,
}

/// Where a parameter is given.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum In {
    /// A part of the path, such as `{name}`.
    Path,
    /// The query string.
    Query,
    /// A header, such as `If-Match`.
    Header,
}

/// One of a route's parameters.
#[derive(Clone)]
pub struct Param {
    /// Its name, as written in the path, query or header.
    pub name: &'static str,
    /// Where it's given.
    pub location: In,
    /// Whether the route answers 400 without it.
    pub required: bool,
    /// May be given more than once.
    pub repeated: bool,
    /// What it means, for the OpenAPI document.
    pub description: &'static str,
    /// Its schema.
    pub schema: SchemaFn,
}

/// One answer a route can give: a status, what it means, and what it carries.
#[derive(Clone)]
pub struct Answer {
    /// The HTTP status.
    pub status: u16,
    /// When it's given, and for an error, its codes.
    pub description: Cow<'static, str>,
    /// What it carries.
    pub body: Body,
}

/// One route of API v0.
#[derive(Clone)]
pub struct Route {
    /// Its method; [`Method::Any`] for the gateway.
    pub method: Method,
    /// Its path, with parameters in braces: `/v1/sandboxes/{name}`.
    pub path: &'static str,
    /// Its OpenAPI `operationId`, unique among the routes.
    pub operation: &'static str,
    /// The scope a token needs for it.
    pub scope: Scope,
    /// One line on what it does.
    pub summary: &'static str,
    /// Its rules, or empty.
    pub description: &'static str,
    /// Its parameters.
    pub params: Vec<Param>,
    /// What its request carries.
    pub request: Body,
    /// Every answer it can give, one per status, in order of status.
    pub answers: Vec<Answer>,
}

fn path(name: &'static str, description: &'static str, schema: SchemaFn) -> Param {
    Param { name, location: In::Path, required: true, repeated: false, description, schema }
}

fn query(name: &'static str, required: bool, repeated: bool, description: &'static str, schema: SchemaFn) -> Param {
    Param { name, location: In::Query, required, repeated, description, schema }
}

fn ok(status: u16, description: &'static str, schema: SchemaFn) -> Answer {
    Answer { status, description: description.into(), body: Body::Json(schema) }
}

fn err(status: u16, description: &'static str) -> Answer {
    Answer { status, description: description.into(), body: Body::Json(schema_of::<ErrorBody>) }
}

fn sandbox_param() -> Param {
    path("name", "The sandbox's name.", schema_of::<SandboxName>)
}

fn task_param() -> Param {
    path("id", "The task's ID.", schema_of::<TaskId>)
}

fn label_param() -> Param {
    query("label", false, true, "`key=value`: only those with that label. Give it more than once, and all must match.", schema_of::<LabelSelector>)
}

/// The route's own answers and those every route can give, one per status: two answers with the
/// same status (403 `forbidden` and 403 `template_not_allowed`) become one, described as either.
fn common(own: Vec<Answer>) -> Vec<Answer> {
    let every = [
        err(401, "`unauthenticated`: no token, or not one Yard knows."),
        err(403, "`forbidden`: the token lacks the route's scope."),
        err(503, "`unavailable`: Yard can't answer now."),
    ];
    let mut answers: Vec<Answer> = Vec::new();
    for a in own.into_iter().chain(every) {
        match answers.iter_mut().find(|b| b.status == a.status) {
            Some(b) => b.description = format!("{} Or {}", b.description, a.description).into(),
            None => answers.push(a),
        }
    }
    answers.sort_by_key(|a| a.status);
    answers
}

/// Every route of API v0.
pub fn routes() -> Vec<Route> {
    let sandbox_answer = ok(200, "The sandbox as it is.", schema_of::<Sandbox>);
    let not_found = err(404, "`not_found`: no such sandbox in this tenant (or none this token can see).");
    let wrong_phase = err(409, "`wrong_phase`: not in this phase. The answer carries the sandbox.");
    let invalid = err(400, "`invalid_request`: a value breaks a rule; the message says which.");
    vec![
        Route {
            method: Method::Get,
            path: "/v1/templates",
            operation: "listTemplates",
            scope: Scope::Read,
            summary: "The templates the tenant is allowed",
            description: "Templates are cluster configuration: the API only reads them.",
            params: vec![],
            request: Body::Empty,
            answers: common(vec![ok(200, "The templates.", schema_of::<TemplateList>)]),
        },
        Route {
            method: Method::Get,
            path: "/v1/templates/{template}",
            operation: "getTemplate",
            scope: Scope::Read,
            summary: "One template",
            description: "",
            params: vec![path("template", "The template's name.", schema_of::<TemplateName>)],
            request: Body::Empty,
            answers: common(vec![ok(200, "The template.", schema_of::<Template>), err(404, "`not_found`: no such template, or not one the tenant is allowed.")]),
        },
        Route {
            method: Method::Put,
            path: "/v1/sandboxes/{name}",
            operation: "putSandbox",
            scope: Scope::Manage,
            summary: "Make a sandbox, or get the one there",
            description: "201 when it made one; 200 when one is there with the same spec; 409 `spec_mismatch` when its spec differs. Each answers the sandbox as it is. The spec is everything but annotations, with each file compared by its contents. It never resumes or changes one that exists. A deleted one's name makes a new one, with a new `uid` and an empty volume.",
            params: vec![sandbox_param()],
            request: Body::Json(schema_of::<SandboxSpec>),
            answers: common(vec![
                ok(200, "One was there with the same spec.", schema_of::<Sandbox>),
                ok(201, "It made one.", schema_of::<Sandbox>),
                err(400, "`invalid_request`, or `unknown_template`."),
                err(403, "`template_not_allowed`: the tenant isn't allowed that template."),
                err(409, "`spec_mismatch`: one is there with a different spec. The answer carries it."),
                err(413, "`too_large`: its files together are over 512 KiB."),
            ]),
        },
        Route {
            method: Method::Get,
            path: "/v1/sandboxes",
            operation: "listSandboxes",
            scope: Scope::Read,
            summary: "The sandboxes, and a cursor to watch from",
            description: "Deleted sandboxes are left out. The cursor is taken with the list: watching from it misses nothing.",
            params: vec![label_param()],
            request: Body::Empty,
            answers: common(vec![ok(200, "The sandboxes.", schema_of::<SandboxList>), invalid.clone()]),
        },
        Route {
            method: Method::Get,
            path: "/v1/sandboxes/{name}",
            operation: "getSandbox",
            scope: Scope::Read,
            summary: "One sandbox",
            description: "A deleted one is answered while its record is kept.",
            params: vec![sandbox_param()],
            request: Body::Empty,
            answers: common(vec![sandbox_answer.clone(), not_found.clone()]),
        },
        Route {
            method: Method::Patch,
            path: "/v1/sandboxes/{name}",
            operation: "patchSandbox",
            scope: Scope::Manage,
            summary: "Change a sandbox's annotations",
            description: "Needs `If-Match` with the revision the change is based on. Only annotation and file changes move the revision; a phase change never does.",
            params: vec![
                sandbox_param(),
                Param { name: "If-Match", location: In::Header, required: true, repeated: false, description: "The revision read.", schema: schema_of::<Revision> },
            ],
            request: Body::Json(schema_of::<SandboxPatch>),
            answers: common(vec![
                sandbox_answer.clone(),
                invalid.clone(),
                not_found.clone(),
                err(409, "`wrong_phase`: it's deleted."),
                err(412, "`revision_mismatch`: it has moved on. The answer carries it."),
                err(413, "`too_large`."),
                err(428, "`revision_required`: no `If-Match`."),
            ]),
        },
        Route {
            method: Method::Delete,
            path: "/v1/sandboxes/{name}",
            operation: "deleteSandbox",
            scope: Scope::Manage,
            summary: "Release a sandbox (keep its volume) or delete it",
            description: "`volume` must be given. `keep` releases it: no pod, the volume kept, its place given up. `delete` deletes it.",
            params: vec![sandbox_param(), query("volume", true, false, "`keep` or `delete`.", schema_of::<VolumeChoice>)],
            request: Body::Empty,
            answers: common(vec![sandbox_answer.clone(), err(400, "`invalid_request`: no `volume`, or not `keep` or `delete`."), not_found.clone()]),
        },
        Route {
            method: Method::Post,
            path: "/v1/sandboxes/{name}/pause",
            operation: "pauseSandbox",
            scope: Scope::Manage,
            summary: "Pause a sandbox",
            description: "Its pod goes; its volume and its place stay. Idempotent.",
            params: vec![sandbox_param()],
            request: Body::Empty,
            answers: common(vec![sandbox_answer.clone(), not_found.clone(), wrong_phase.clone()]),
        },
        Route {
            method: Method::Post,
            path: "/v1/sandboxes/{name}/resume",
            operation: "resumeSandbox",
            scope: Scope::Manage,
            summary: "Bring back a paused, released or failed sandbox",
            description: "From `paused`, it's `starting` at once. From `released` or `failed`, it goes through admission and can be `queued`. Idempotent.",
            params: vec![sandbox_param()],
            request: Body::Empty,
            answers: common(vec![sandbox_answer.clone(), not_found.clone(), wrong_phase.clone()]),
        },
        Route {
            method: Method::Put,
            path: "/v1/sandboxes/{name}/files/{key}",
            operation: "putSandboxFile",
            scope: Scope::Manage,
            summary: "Replace one of a sandbox's files",
            description: "A running pod sees it within about a minute. `If-Match` is optional: given, it must name the current revision. The revision moves only if the contents change.",
            params: vec![
                sandbox_param(),
                path("key", "The file's slot.", schema_of::<FileKey>),
                Param { name: "If-Match", location: In::Header, required: false, repeated: false, description: "The revision read.", schema: schema_of::<Revision> },
            ],
            request: Body::Bytes("application/octet-stream"),
            answers: common(vec![
                sandbox_answer.clone(),
                err(400, "`invalid_request`: not one of its template's slots."),
                not_found.clone(),
                err(409, "`wrong_phase`: it's deleted."),
                err(412, "`revision_mismatch`."),
                err(413, "`too_large`: its files together would be over 512 KiB."),
            ]),
        },
        Route {
            method: Method::Put,
            path: "/v1/sandboxes/{name}/repos/{repo}",
            operation: "putSandboxRepo",
            scope: Scope::Manage,
            summary: "Put a repository in a sandbox, as a git bundle",
            description: "Clones it at `~/work/<repo>`, or fetches into the one there. Wakes a paused sandbox and waits for one that's starting.",
            params: vec![sandbox_param(), path("repo", "The repository's name in the sandbox.", schema_of::<RepoName>)],
            request: Body::Bytes(GIT_BUNDLE),
            answers: common(vec![
                ok(200, "It went in.", schema_of::<RepoReceipt>),
                err(400, "`invalid_request`: not a git bundle."),
                not_found.clone(),
                err(409, "`wrong_phase`: it's queued, released, failed or deleted."),
                err(504, "`wake_timeout`: it didn't become ready in time."),
            ]),
        },
        Route {
            method: Method::Get,
            path: "/v1/sandboxes/{name}/logs",
            operation: "getSandboxLogs",
            scope: Scope::Attach,
            summary: "The last lines of one of a sandbox's containers",
            description: "From its pod as it is now, oldest first, at most `tail` lines (200 by default, 5000 at most) and 1 MiB. It needs `attach`: a container's log can hold what's on a screen. Outside the conformance suite.",
            params: vec![
                sandbox_param(),
                query("container", false, false, "`rex` (the default) or `deckhand`.", schema_of::<LogContainer>),
                query("tail", false, false, "How many lines, at most 5000.", schema_of::<u32>),
            ],
            request: Body::Empty,
            answers: common(vec![
                ok(200, "The lines.", schema_of::<LogLines>),
                invalid.clone(),
                not_found.clone(),
                err(409, "`wrong_phase`: it has no pod (queued, paused, released or failed), or the container hasn't started. The answer carries the sandbox."),
            ]),
        },
        Route {
            method: Method::Get,
            path: "/v1/sandboxes/{name}/egress",
            operation: "getSandboxEgress",
            scope: Scope::Read,
            summary: "What a sandbox reached, and what it was refused",
            description: "yard-egress's last decisions about it, oldest first, at most `tail` (200 by default, 5000 at most). Each names a host and a port, never a path. Outside the conformance suite.",
            params: vec![sandbox_param(), query("tail", false, false, "How many decisions, at most 5000.", schema_of::<u32>)],
            request: Body::Empty,
            answers: common(vec![ok(200, "The decisions.", schema_of::<EgressList>), invalid.clone(), not_found.clone()]),
        },
        Route {
            method: Method::Get,
            path: "/v1/events",
            operation: "pollEvents",
            scope: Scope::Read,
            summary: "Events after a cursor, waiting for some",
            description: "Oldest first. With no cursor, it starts from now. It waits up to `wait` seconds (at most 30) for an event; one that finds none answers the cursor it was given. Events are kept at least 10 minutes; a cursor older than that, or from before Yard restarted, answers 410: list again.",
            params: vec![
                query("cursor", false, false, "From a list, or the last poll.", schema_of::<Cursor>),
                query("wait", false, false, "Seconds to wait for an event, at most 30.", schema_of::<u64>),
                label_param(),
            ],
            request: Body::Empty,
            answers: common(vec![
                ok(200, "The events, and the cursor to give next.", schema_of::<EventPage>),
                err(400, "`invalid_request`: a cursor that isn't one of Yard's."),
                err(410, "`cursor_expired`: list again."),
            ]),
        },
        Route {
            method: Method::Put,
            path: "/v1/tasks/{id}",
            operation: "putTask",
            scope: Scope::Manage,
            summary: "Give an agent a prompt in a sandbox, or get the task there",
            description: "201, 200 or 409 `spec_mismatch`, as for sandboxes; the spec is everything but `create`. The sandbox is made from `create` when there's none by that name (or only a deleted one); resumed if it's paused, released or failed; and the prompt is delivered once it's ready. A finished task stays as it is: a `PUT` with its ID answers it, and a client that wants another go uses a new ID.",
            params: vec![task_param()],
            request: Body::Json(schema_of::<TaskSpec>),
            answers: common(vec![
                ok(200, "One was there with the same spec.", schema_of::<Task>),
                ok(201, "It made one.", schema_of::<Task>),
                err(400, "`invalid_request`, or `unknown_template`."),
                err(403, "`template_not_allowed`, for `create`."),
                err(404, "`not_found`: no sandbox by that name (or only a deleted one), and no `create`."),
                err(409, "`spec_mismatch` (carries the task), `tasks_disabled`, `unknown_repo`, or for `create`, as for `PUT /v1/sandboxes`."),
                err(413, "`too_large`."),
            ]),
        },
        Route {
            method: Method::Get,
            path: "/v1/tasks",
            operation: "listTasks",
            scope: Scope::Read,
            summary: "The tasks, and a cursor to watch from",
            description: "",
            params: vec![label_param(), query("sandbox", false, false, "Only this sandbox's.", schema_of::<SandboxName>)],
            request: Body::Empty,
            answers: common(vec![ok(200, "The tasks.", schema_of::<TaskList>), invalid.clone()]),
        },
        Route {
            method: Method::Get,
            path: "/v1/tasks/{id}",
            operation: "getTask",
            scope: Scope::Read,
            summary: "One task",
            description: "",
            params: vec![task_param()],
            request: Body::Empty,
            answers: common(vec![ok(200, "The task.", schema_of::<Task>), err(404, "`not_found`.")]),
        },
        Route {
            method: Method::Delete,
            path: "/v1/tasks/{id}",
            operation: "cancelTask",
            scope: Scope::Manage,
            summary: "Cancel a task",
            description: "Never delivered if it hadn't been; else its agent is interrupted. A finished task stays as it is.",
            params: vec![task_param()],
            request: Body::Empty,
            answers: common(vec![ok(200, "The task as it is.", schema_of::<Task>), err(404, "`not_found`.")]),
        },
        Route {
            method: Method::Get,
            path: "/v1/tasks/{id}/bundle",
            operation: "getTaskBundle",
            scope: Scope::Manage,
            summary: "A task's commits, as a git bundle",
            description: "Its branch's commits that weren't in what came in. Wakes a paused sandbox and waits for one that's starting.",
            params: vec![task_param()],
            request: Body::Empty,
            answers: common(vec![
                Answer { status: 200, description: "The bundle.".into(), body: Body::Bytes(GIT_BUNDLE) },
                Answer { status: 204, description: "Its branch has nothing new.".into(), body: Body::Empty },
                err(404, "`not_found`."),
                err(409, "`wrong_phase` (not delivered yet, or its sandbox is queued, released, failed or deleted), or `no_branch` (it has no repository)."),
                err(413, "`too_large`: its bundle is over 256 MiB. Refused before its first byte; one under the cap comes with its `Content-Length`."),
                err(504, "`wake_timeout`."),
            ]),
        },
        gateway("/s/{name}/api/{path}", "gatewayRex", "A sandbox's Rex", "Passed to the sandbox's Rex. A connection to a paused sandbox wakes it and is held until it's ready."),
        gateway(
            "/s/{name}/deckhand/{path}",
            "gatewayDeckhand",
            "A sandbox's deckhand",
            "Passed to the sandbox's deckhand (screens, `say`). It never wakes or waits for a sandbox: 409 unless it's ready.",
        ),
    ]
}

fn gateway(path_: &'static str, operation: &'static str, summary: &'static str, description: &'static str) -> Route {
    Route {
        method: Method::Any,
        path: path_,
        operation,
        scope: Scope::Attach,
        summary,
        description,
        params: vec![sandbox_param(), path("path", "The rest of the path, passed on.", schema_of::<String>)],
        request: Body::Passed,
        answers: common(vec![
            Answer { status: 200, description: "Whatever the sandbox answers.".into(), body: Body::Passed },
            err(404, "`not_found`: no such sandbox, or it's deleted."),
            err(409, "`wrong_phase`: it's queued, released or failed (for deckhand: anything but ready). The answer carries it."),
            err(504, "`wake_timeout`: it didn't become ready in time."),
        ]),
    }
}

/// The OpenAPI 3.1 document for API v0.
pub fn openapi() -> Value {
    let mut generator = SchemaSettings::draft2020_12()
        .with(|s| {
            s.definitions_path = "/components/schemas".into();
            s.meta_schema = None;
        })
        .into_generator();
    let mut paths = Map::new();
    for route in routes() {
        let op = operation(&route, &mut generator);
        let entry = paths.entry(route.path.to_string()).or_insert_with(|| json!({}));
        // OpenAPI has no "any method": the gateway's routes are listed under GET, and marked.
        let method = if route.method == Method::Any { "get".to_string() } else { route.method.as_str().to_ascii_lowercase() };
        entry.as_object_mut().expect("a path item is an object").insert(method, op);
    }
    let schemas = generator.take_definitions(true);
    json!({
        "openapi": "3.1.0",
        "info": {
            "title": "Yard API",
            "version": "v0",
            "description": "Rex servers as Kubernetes sandboxes. Every route takes `Authorization: Bearer <token>`; a token belongs to one tenant and holds scopes (`read`, `manage`, `attach`). Errors answer `{error: {code, message}}`. Durations are written 90s, 15m, 2h, 7d.",
        },
        "security": [{"bearer": []}],
        "paths": paths,
        "components": {
            "securitySchemes": {"bearer": {"type": "http", "scheme": "bearer"}},
            "schemas": schemas,
        },
    })
}

fn operation(route: &Route, generator: &mut SchemaGenerator) -> Value {
    let mut op = Map::new();
    op.insert("operationId".into(), route.operation.into());
    op.insert("summary".into(), route.summary.into());
    if !route.description.is_empty() {
        op.insert("description".into(), route.description.into());
    }
    op.insert("x-yard-scope".into(), route.scope.as_str().into());
    if route.method == Method::Any {
        op.insert("x-yard-any-method".into(), true.into());
    }
    let params: Vec<Value> = route
        .params
        .iter()
        .map(|p| {
            let mut schema = serde_json::to_value((p.schema)(generator)).expect("a schema is JSON");
            if p.repeated {
                schema = json!({"type": "array", "items": schema});
            }
            let location = match p.location {
                In::Path => "path",
                In::Query => "query",
                In::Header => "header",
            };
            let mut v = json!({"name": p.name, "in": location, "required": p.required, "description": p.description, "schema": schema});
            if p.repeated {
                v["explode"] = true.into();
                v["style"] = "form".into();
            }
            v
        })
        .collect();
    if !params.is_empty() {
        op.insert("parameters".into(), params.into());
    }
    if let Some(content) = content(&route.request, generator) {
        op.insert("requestBody".into(), json!({"required": true, "content": content}));
    }
    let mut responses = Map::new();
    for a in &route.answers {
        let mut r = json!({"description": a.description.as_ref()});
        if let Some(content) = content(&a.body, generator) {
            r["content"] = content;
        }
        responses.insert(a.status.to_string(), r);
    }
    op.insert("responses".into(), responses.into());
    op.into()
}

fn content(body: &Body, generator: &mut SchemaGenerator) -> Option<Value> {
    match body {
        Body::Empty => None,
        Body::Json(schema) => Some(json!({"application/json": {"schema": schema(generator)}})),
        Body::Bytes(ct) => Some(json!({*ct: {"schema": {"type": "string", "contentMediaType": *ct}}})),
        Body::Passed => Some(json!({"*/*": {}})),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_route_is_versioned_or_the_gateway_and_operations_are_unique() {
        let routes = routes();
        let mut ops: Vec<_> = routes.iter().map(|r| r.operation).collect();
        ops.sort();
        ops.dedup();
        assert_eq!(ops.len(), routes.len());
        for r in &routes {
            assert!(r.path.starts_with(VERSION_PREFIX) || r.path.starts_with("/s/"), "{}", r.path);
            assert!(r.answers.iter().any(|a| a.status == 401), "{} {}", r.method.as_str(), r.path);
            assert!(r.answers.windows(2).all(|w| w[0].status < w[1].status), "{} {}", r.method.as_str(), r.path);
        }
    }

    #[test]
    fn the_document_names_every_schema_it_refers_to() {
        let doc = openapi();
        let text = doc.to_string();
        let schemas = doc["components"]["schemas"].as_object().unwrap();
        for (i, _) in text.match_indices("#/components/schemas/") {
            let rest = &text[i + "#/components/schemas/".len()..];
            let name: String = rest.chars().take_while(|c| *c != '"').collect();
            assert!(schemas.contains_key(&name), "{name}");
        }
        assert!(schemas.contains_key("Sandbox"));
        assert!(schemas.contains_key("ErrorCode"));
    }
}
