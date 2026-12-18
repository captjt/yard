//! Tasks: `run`, `tasks`, `task`, `cancel`.
//!
//! `run` is the three idempotent calls the API names: the sandbox, the repository as a bundle,
//! the task. Each is safe to repeat, so a `run` given the same `--id` again picks up where an
//! earlier one stopped rather than starting another.

use std::{
    io::{IsTerminal, Read},
    time::Instant,
};

use reqwest::Method;
use yard_types::{LabelSelector, Limit, Phase, Sandbox, SandboxName, SandboxSpec, Task, TaskId, TaskList, TaskSpec, Template};

use crate::{
    RunArgs,
    api::{Api, Got},
    deadline,
    fail::{Fail, R, exit},
    git,
    out::{Out, ago},
    sandbox::{labels, pick_template},
    watch::{self, Until},
};

/// A new task ID: `run-` and 8 random letters and digits.
fn new_id() -> TaskId {
    const ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyz234567";
    let bytes = uuid::Uuid::new_v4().into_bytes();
    let tail: String = bytes.iter().take(8).map(|b| ALPHABET[(*b as usize) % 32] as char).collect();
    format!("run-{tail}").parse().expect("a task ID")
}

fn prompt(given: Option<&str>) -> R<String> {
    let text = match given {
        Some(p) if p != "-" => p.to_string(),
        _ => {
            if given.is_none() && std::io::stdin().is_terminal() {
                return Err(Fail::new("no prompt: give it as an argument, or - to read it from standard input").exit(exit::USAGE));
            }
            let mut s = String::new();
            std::io::stdin().lock().take(yard_types::MAX_PROMPT_BYTES as u64 + 1).read_to_string(&mut s).map_err(|e| Fail::new(format!("can't read the prompt: {e}")))?;
            s
        }
    };
    if text.trim().is_empty() {
        return Err(Fail::new("the prompt is empty").exit(exit::USAGE));
    }
    Ok(text)
}

/// The sandbox by that name, unless there's none (or only a deleted one).
async fn existing(api: &Api, name: &SandboxName) -> R<Option<Sandbox>> {
    match api.json::<Sandbox>(api.get(&format!("/v1/sandboxes/{name}"))).await {
        Ok(g) if g.value.phase == Phase::Deleted => Ok(None),
        Ok(g) => Ok(Some(g.value)),
        Err(f) if f.is("not_found") => Ok(None),
        Err(f) => Err(f),
    }
}

/// What's left when yard stops before the task is made.
async fn no_task(api: &Api, name: &SandboxName, made: bool) -> String {
    let state = match existing(api, name).await {
        Ok(Some(s)) => match s.position {
            Some(p) => format!("{name} is still queued, position {p} in line for {}", s.template),
            None => format!("{name} is {}", s.phase),
        },
        _ => format!("{name} may still be there (yard get {name})"),
    };
    let rm =
        if made { format!("Remove it: yard rm {name} --delete") } else { format!("It was there before this run, so yard leaves it be (yard rm {name} --delete would remove it)") };
    format!("no task was made. {state}. {rm}")
}

pub async fn run(api: &Api, out: &Out, a: RunArgs) -> R<i32> {
    let prompt = prompt(a.prompt.as_deref())?;
    let mut stop = watch::interrupts()?;
    let task_labels = labels(&a.labels)?;
    let id = a.id.clone().unwrap_or_else(new_id);
    let name: SandboxName = match &a.sandbox {
        Some(s) => s.clone(),
        None => id.as_str().parse().map_err(|e| Fail::new(format!("the task ID {id} can't name a sandbox ({e}): give --sandbox")).exit(exit::USAGE))?,
    };

    // 1. The sandbox: the one there, or one made from the template.
    let there = existing(api, &name).await?;
    let template: Template = match &there {
        Some(s) => {
            if let Some(t) = &a.template
                && t != &s.template
            {
                out.progress(format!("{name}: already there from template {}, so --template {t} isn't used", s.template));
            }
            api.json::<Template>(api.get(&format!("/v1/templates/{}", s.template))).await?.value
        }
        None => pick_template(api, out, a.template.as_ref(), true).await?,
    };
    let agent = match &a.agent {
        Some(x) => x.clone(),
        None => template.capabilities.agents.first().cloned().ok_or_else(|| Fail::new(format!("template {} names no agents", template.name)))?,
    };
    let mut create = SandboxSpec::new(template.name.clone());
    create.ttl = a.ttl;
    if let (Some(_), Some(t)) = (&there, a.ttl) {
        out.progress(format!("{name}: already there, so --ttl {t} isn't used"));
    }
    // A sandbox this run makes, or the task's own (named after it): the run says what's left of
    // it at the end. One that was there before, under another name, is never this run's.
    let own = a.sandbox.is_none() || there.is_none();

    // 2. The repository, as a bundle. The repos route takes one only once the sandbox has a
    // place (it answers 409 while it's queued), so yard waits for that first, and the task is
    // made only after it.
    let mut repo = None;
    if let Some(path) = &a.repo {
        let mut made = false;
        let now: Sandbox = match &there {
            None => match api.json::<Sandbox>(api.request(Method::PUT, &format!("/v1/sandboxes/{name}")).json(&create)).await {
                Ok(g) => {
                    if g.status == 201 {
                        made = true;
                        out.progress(format!("{name}: made from {}", template.name));
                    }
                    g.value
                }
                // Made meanwhile with another spec: a task only needs it to be there.
                Err(f) if f.is("spec_mismatch") => existing(api, &name).await?.ok_or(f)?,
                Err(f) => return Err(f),
            },
            Some(s) if matches!(s.phase, Phase::Released | Phase::Failed) => {
                out.progress(format!("{name}: resuming it ({})", s.phase));
                api.json::<Sandbox>(api.request(Method::POST, &format!("/v1/sandboxes/{name}/resume"))).await?.value
            }
            Some(s) => s.clone(),
        };
        if a.detach && now.phase == Phase::Queued {
            out.progress(format!(
                "{name} is queued, and the repository must go in before the task can be made: yard waits for its place, pushes, makes the task, and then detaches"
            ));
        }
        let mut branches = a.branches.clone();
        branches.extra.extend(a.git_ref.iter().map(|r| r.to_string()));
        let pushed = tokio::select! {
            r = async {
                watch::sandbox(api, out, &name, Until::Placed, deadline(a.timeout), Some("the repository goes in once it has a place, and then the task is made")).await?;
                git::push(api, out, &name, Some(path), a.repo_name.clone(), &branches).await
            } => r,
            _ = stop.recv() => {
                out.progress(format!("\nyard: stopped: {}", no_task(api, &name, made).await));
                return Ok(exit::INTERRUPTED);
            }
        };
        repo = match pushed {
            Ok(r) => Some(r),
            Err(mut f) if f.exit == exit::GAVE_UP => {
                f.message = format!("gave up waiting: {}", no_task(api, &name, made).await);
                return Err(f);
            }
            Err(f) => return Err(f),
        };
    } else if !a.branches.extra.is_empty() || a.branches.all_branches {
        return Err(Fail::new("--branch and --all-branches need --repo").exit(exit::USAGE));
    }

    // 3. The task.
    let spec = TaskSpec { sandbox: name.clone(), create: Some(create), agent, prompt, repo, git_ref: a.git_ref.clone(), labels: task_labels };
    spec.validate().map_err(|e| Fail::new(e.to_string()).exit(exit::USAGE))?;
    let put = tokio::select! {
        r = api.json::<Task>(api.request(Method::PUT, &format!("/v1/tasks/{id}")).json(&spec)) => r,
        _ = stop.recv() => {
            out.progress(format!("\nyard: stopped while task {id} was being made: it may be there (yard task {id}), and yard cancel {id} stops it"));
            return Ok(exit::INTERRUPTED);
        }
    };
    let made = match put {
        Ok(g) => g,
        Err(mut f) if f.is("spec_mismatch") => {
            f.message = format!("task {id} is there already with a different sandbox, agent, prompt, repository, ref or labels: give another --id");
            return Err(f);
        }
        Err(f) => return Err(f),
    };
    if made.status == 201 {
        out.progress(format!("{id}: made, for {} in {name}", spec.agent));
    } else {
        out.progress(format!("{id}: already there ({})", made.value.phase));
    }
    if a.detach {
        if made.value.phase == yard_types::TaskPhase::Queued {
            out.progress(watch::task_line(out, &made.value, Instant::now()));
        }
        print_task(out, &made);
        if own {
            what_stays(api, out, &name).await;
        }
        out.progress(format!("follow it: yard task {id} --follow"));
        return Ok(exit::OK);
    }

    let followed = tokio::select! {
        r = watch::task(api, out, &id, deadline(a.timeout)) => r,
        _ = stop.recv() => {
            out.progress(format!("\nyard: {id} carries on in {name}. Follow it: yard task {id} --follow. Cancel it: yard cancel {id}"));
            return Ok(exit::INTERRUPTED);
        }
    };
    let ended = followed?;
    let t = &ended.value;
    let code = watch::task_exit(t.phase);
    if code == exit::OK && t.branch.is_some() {
        match (&a.repo, a.fetch) {
            (Some(path), true) => tokio::select! {
                r = git::fetch(api, out, &id, Some(path)) => r?,
                _ = stop.recv() => {
                    out.progress(format!("\nyard: stopped: {id} is done; its commits: yard fetch {id} {}", path.display()));
                    return Ok(exit::INTERRUPTED);
                }
            },
            (Some(path), false) => out.progress(format!("its commits: yard fetch {id} {}", path.display())),
            _ => {}
        }
    }
    print_task(out, &ended);
    if own {
        what_stays(api, out, &name).await;
    }
    Ok(code)
}

/// What a run leaves behind: a sandbox of its own stays, and goes by its idle rules and ttl.
async fn what_stays(api: &Api, out: &Out, name: &SandboxName) {
    let Ok(Some(s)) = existing(api, name).await else { return };
    let life = match (s.phase, s.deletes_at, s.idle.after, s.idle.release_after, s.ttl) {
        (Phase::Released | Phase::Failed, Some(at), ..) => format!("it's {}, and is deleted with its volume at {at}", s.phase),
        (Phase::Released | Phase::Failed, None, ..) => format!("it's {}, and keeps its volume until it's removed", s.phase),
        (_, _, Limit::Never, ..) => "it doesn't pause by itself, so it stays until it's removed".to_string(),
        (_, _, Limit::After(idle), Limit::Never, _) => format!("it pauses after {idle} idle, and keeps its volume until it's removed"),
        (_, _, Limit::After(idle), Limit::After(release), Limit::Never) => {
            format!("it pauses after {idle} idle, gives up its place {release} later, and keeps its volume until it's removed")
        }
        (_, _, Limit::After(idle), Limit::After(release), Limit::After(ttl)) => {
            format!("it pauses after {idle} idle, gives up its place {release} later, and is deleted with its volume {ttl} after that")
        }
    };
    out.progress(format!("sandbox {name} stays: {life}. Remove it now: yard rm {name} --delete"));
}

fn print_task(out: &Out, got: &Got<Task>) {
    if out.json() {
        out.raw(&got.raw);
    } else {
        out.table(HEADER, &[row(out, &got.value)]);
    }
}

const HEADER: &[&str] = &["ID", "SANDBOX", "PHASE", "REASON", "AGENT", "REPO", "SINCE"];

fn row(out: &Out, t: &Task) -> Vec<String> {
    let phase = match t.position {
        Some(p) => format!("{} ({p})", out.task_phase(t.phase)),
        None => out.task_phase(t.phase),
    };
    vec![
        t.id.to_string(),
        t.sandbox.to_string(),
        phase,
        t.reason.clone().unwrap_or_else(|| "-".into()),
        t.agent.to_string(),
        t.repo.as_ref().map_or_else(|| "-".into(), |r| r.to_string()),
        ago(t.phase_at),
    ]
}

pub async fn list(api: &Api, out: &Out, sandbox: Option<&SandboxName>, labels: &[LabelSelector]) -> R<i32> {
    let mut q: Vec<(&str, String)> = labels.iter().map(|l| ("label", l.to_string())).collect();
    if let Some(s) = sandbox {
        q.push(("sandbox", s.to_string()));
    }
    let got: Got<TaskList> = api.json(api.get("/v1/tasks").query(&q)).await?;
    if out.json() {
        out.raw(&got.raw);
    } else {
        let rows: Vec<Vec<String>> = got.value.tasks.iter().map(|t| row(out, t)).collect();
        out.table(HEADER, &rows);
    }
    Ok(exit::OK)
}

pub async fn show(api: &Api, out: &Out, id: &TaskId, follow: bool, deadline: Option<Instant>) -> R<i32> {
    let got = if follow {
        let followed = tokio::select! {
            r = watch::task(api, out, id, deadline) => r,
            _ = tokio::signal::ctrl_c() => {
                out.progress(format!("\nyard: {id} carries on. Cancel it: yard cancel {id}"));
                return Ok(exit::INTERRUPTED);
            }
        };
        followed?
    } else {
        api.json::<Task>(api.get(&format!("/v1/tasks/{id}"))).await?
    };
    let code = if follow { watch::task_exit(got.value.phase) } else { exit::OK };
    if out.json() {
        out.raw(&got.raw);
        return Ok(code);
    }
    let t = &got.value;
    let when = |t: Option<yard_types::Time>| t.map(|t| format!("{t} ({} ago)", ago(t))).unwrap_or_default();
    let first_line: String = t.prompt.lines().next().unwrap_or_default().chars().take(120).collect();
    let more = if t.prompt.lines().count() > 1 || first_line.len() < t.prompt.lines().next().unwrap_or_default().len() { " …" } else { "" };
    out.fields(&[
        ("id", t.id.to_string()),
        ("phase", out.task_phase(t.phase) + &t.position.map(|p| format!(" (position {p})")).unwrap_or_default()),
        ("reason", t.reason.clone().unwrap_or_default()),
        ("message", t.message.clone().unwrap_or_default()),
        ("sandbox", format!("{}{}", t.sandbox, t.sandbox_phase.map(|p| format!(" ({p})")).unwrap_or_default())),
        ("agent", t.agent.to_string()),
        ("prompt", format!("{first_line}{more}")),
        ("repo", t.repo.as_ref().map(|r| r.to_string()).unwrap_or_default()),
        ("ref", t.git_ref.as_ref().map(|r| r.to_string()).unwrap_or_default()),
        ("branch", t.branch.clone().unwrap_or_default()),
        ("labels", t.labels.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join(", ")),
        ("session", t.session.clone().unwrap_or_default()),
        ("pane", t.pane.clone().unwrap_or_default()),
        ("created", when(Some(t.created_at))),
        ("delivered", when(t.delivered_at)),
        ("finished", when(t.finished_at)),
    ]);
    Ok(code)
}

pub async fn cancel(api: &Api, out: &Out, id: &TaskId) -> R<i32> {
    let got: Got<Task> = api.json(api.request(Method::DELETE, &format!("/v1/tasks/{id}"))).await?;
    print_task(out, &got);
    Ok(exit::OK)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_ids_are_task_ids_and_sandbox_names() {
        for _ in 0..100 {
            let id = new_id();
            assert!(id.as_str().parse::<SandboxName>().is_ok(), "{id}");
            assert_eq!(id.as_str().len(), 12);
        }
    }
}
