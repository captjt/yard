//! `screen` and `say`: an agent's screen in a sandbox, and typing to it, through the gateway's
//! deckhand routes (they need `attach`, and answer 409 unless the sandbox is ready: reading a
//! screen never wakes one).

use reqwest::Method;
use serde_json::{Value, json};
use yard_types::{SandboxName, Task, TaskId, TaskPhase};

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
        if let (Some(s), Some(p)) = (t.session, t.pane) {
            return Ok((s, p));
        }
        if t.phase.is_finished() {
            return Err(Fail::new(format!("task {id} ended ({}) without reaching its agent: it has no pane to show", t.phase)));
        }
        // The record names the pane once the prompt is typed. An agent that isn't taking input
        // (a sign-in, a dialog) holds that back, and it's then that a person needs the screen:
        // deckhand made the pane, and its answer for the task names it.
        let asked = api.json::<Value>(api.get(&format!("/s/{name}/deckhand/v1/tasks/{}", t.uid))).await.map(|got| got.value);
        return held(id, t.phase, asked);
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

/// A task not delivered yet: the session and pane deckhand made for it, from its answer for the
/// task. With none (it hasn't been asked to deliver, or couldn't make one), the task has no pane;
/// a sandbox that isn't ready can't be asked, and asking never wakes it.
fn held(id: &TaskId, phase: TaskPhase, asked: R<Value>) -> R<(String, String)> {
    match asked {
        Ok(v) => match (v["session"].as_str(), v["pane"].as_str()) {
            (Some(s), Some(p)) => Ok((s.to_string(), p.to_string())),
            _ => Err(Fail::new(format!("task {id} hasn't reached its agent yet ({phase}): it has no pane to show"))),
        },
        Err(mut f) if f.is("wrong_phase") => {
            f.message = format!("task {id} hasn't reached its agent yet ({phase}), and its pane can't be reached until its sandbox is ready (this never wakes it): {}", f.message);
            Err(f)
        }
        Err(f) => Err(f),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_task_held_before_delivery_is_reached_through_the_pane_deckhand_made() {
        let id = TaskId::new("t1").unwrap();
        // An agent at a sign-in: deckhand made its session and pane, and hasn't typed.
        let asked = Ok(json!({"uid": "u1", "state": "undelivered", "session": "session:01", "pane": "block:02"}));
        assert_eq!(held(&id, TaskPhase::Starting, asked).unwrap(), ("session:01".to_string(), "block:02".to_string()));

        // Not asked to deliver yet, so no pane: as before.
        let f = held(&id, TaskPhase::Starting, Ok(json!({"uid": "u1", "state": "undelivered"}))).unwrap_err();
        assert_eq!(f.to_string(), "task t1 hasn't reached its agent yet (starting): it has no pane to show");

        // Its sandbox isn't ready: deckhand can't be asked, and asking doesn't wake it.
        let paused = Fail::api(409, json!({"error": {"code": "wrong_phase", "message": "can't reach deckhand in sandbox sb1: it's paused"}}).to_string().as_bytes());
        let f = held(&id, TaskPhase::Starting, Err(paused)).unwrap_err();
        assert!(f.is("wrong_phase"), "{f}");
        assert_eq!(
            f.to_string(),
            "task t1 hasn't reached its agent yet (starting), and its pane can't be reached until its sandbox is ready (this never wakes it): \
             can't reach deckhand in sandbox sb1: it's paused (wrong_phase)"
        );

        // Anything else deckhand or the gateway says stands as it is.
        let f = held(&id, TaskPhase::Starting, Err(Fail::api(502, br#"{"error": "rex isn't answering"}"#))).unwrap_err();
        assert_eq!(f.to_string(), "the sandbox answered 502: rex isn't answering");
    }
}
