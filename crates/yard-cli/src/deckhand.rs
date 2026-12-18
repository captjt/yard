//! `screen` and `say`: an agent's screen in a sandbox, and typing to it, through the gateway's
//! deckhand routes (they need `attach`, and answer 409 unless the sandbox is ready: reading a
//! screen never wakes one).

use reqwest::Method;
use serde_json::{Value, json};
use yard_types::{SandboxName, Task, TaskId};

use crate::{
    api::{Api, Got},
    fail::{Fail, R, exit},
    out::Out,
    sandbox::read_input,
};

/// The agent's Rex session and pane: the task's, or the sandbox's only agent's.
async fn target(api: &Api, name: &SandboxName, task: Option<&TaskId>) -> R<(String, String)> {
    if let Some(id) = task {
        let t = api.json::<Task>(api.get(&format!("/v1/tasks/{id}"))).await?.value;
        if &t.sandbox != name {
            return Err(Fail::new(format!("task {id} is in sandbox {}, not {name}", t.sandbox)));
        }
        return match (t.session, t.pane) {
            (Some(s), Some(p)) => Ok((s, p)),
            _ => Err(Fail::new(format!("task {id} hasn't reached its agent yet ({}): it has no pane to show", t.phase))),
        };
    }
    let got: Got<Value> = api.json(api.get(&format!("/s/{name}/deckhand/v1/agents"))).await?;
    let agents = got.value["agents"].as_array().cloned().unwrap_or_default();
    let ids = |a: &Value| Some((a["session_id"].as_str()?.to_string(), a["block_id"].as_str()?.to_string()));
    match agents.as_slice() {
        [] => Err(Fail::new(format!("no agent is running in {name}"))),
        [one] => ids(one).ok_or_else(|| Fail::new("deckhand's answer names no pane")),
        many => {
            let names: Vec<String> = many.iter().map(|a| format!("{} ({})", a["session"].as_str().unwrap_or("?"), a["app"].as_str().unwrap_or("?"))).collect();
            Err(Fail::new(format!("{name} has {} agents ({}): choose one with --task", many.len(), names.join(", "))).exit(exit::USAGE))
        }
    }
}

pub async fn screen(api: &Api, out: &Out, name: &SandboxName, task: Option<&TaskId>, lines: usize) -> R<i32> {
    let (session, pane) = target(api, name, task).await?;
    let q = [("session_id", session), ("block_id", pane), ("lines", lines.to_string())];
    let got: Got<Value> = api.json(api.get(&format!("/s/{name}/deckhand/v1/screen")).query(&q)).await?;
    if out.json() {
        out.raw(&got.raw);
    } else {
        for l in got.value["lines"].as_array().into_iter().flatten() {
            out.line(l.as_str().unwrap_or_default());
        }
    }
    Ok(exit::OK)
}

pub async fn say(api: &Api, out: &Out, name: &SandboxName, task: Option<&TaskId>, text: &str) -> R<i32> {
    let text =
        if text == "-" { String::from_utf8(read_input("-", yard_types::MAX_PROMPT_BYTES)?).map_err(|_| Fail::new("what's to be said isn't text"))? } else { text.to_string() };
    if text.trim().is_empty() {
        return Err(Fail::new("there's nothing to say").exit(exit::USAGE));
    }
    let (session, pane) = target(api, name, task).await?;
    let body = json!({"session_id": session, "block_id": pane, "text": text});
    let got: Got<Value> = api.json(api.request(Method::POST, &format!("/s/{name}/deckhand/v1/prompt")).json(&body)).await?;
    if out.json() {
        out.raw(&got.raw);
    } else {
        out.line(format!("{name}: typed to its agent"));
    }
    Ok(exit::OK)
}
